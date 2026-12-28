//! Detect HDCD commands in untouched 16-bit CD audio. This does not decode audio.

use super::deemphasis::Stereo;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HdcdInfo {
    pub detected: bool,
    pub peak_extend: bool,
    pub transient_filter: bool,
    pub min_gain_db: f32,
    /// Number of matching stereo pairs, including a lone unconfirmed pair.
    pub packet_count: u32,
}

impl HdcdInfo {
    /// Combine track results. Isolated coincidences on separate tracks
    /// cannot establish detection for a disc.
    pub fn merge(&mut self, other: HdcdInfo) {
        self.detected |= other.detected;
        self.peak_extend |= other.peak_extend;
        self.transient_filter |= other.transient_filter;
        self.min_gain_db = self.min_gain_db.min(other.min_gain_db);
        self.packet_count = self.packet_count.saturating_add(other.packet_count);
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Channel {
    raw: u32,
    decoded: u64,
    pending: Option<(u64, u8)>,
}

impl Channel {
    fn push(&mut self, sample: i16, frame: u64) {
        // The sync words are visible only after undoing the self-synchronizing
        // scrambler. Each bit depends on the raw bits 5 and 23 frames earlier.
        self.raw = (self.raw << 1) | (sample as u32 & 1);
        let bit = (self.raw ^ (self.raw >> 5) ^ (self.raw >> 23)) & 1;
        self.decoded = (self.decoded << 1) | u64::from(bit);

        // Look back from the end of each possible command. Normalize type A's
        // three whole-dB bits to type B's four half-dB bits.
        let low = self.decoded as u8;
        let high = (self.decoded >> 8) as u8;
        let control = if (self.decoded >> 8) as u32 == 0x7e0f_a005 && low & 0xc8 == 0 {
            (low & 0x30) | ((low & 7) << 1)
        } else if (self.decoded >> 16) as u32 == 0x7e0f_a006 && high & 0xc0 == 0 && low == !high {
            high
        } else {
            return;
        };
        self.pending = Some((frame, control));
    }
}

/// Look for repeated commands in both channels. The encoder may send
/// the two copies at different times, and filter selection is per channel.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct HdcdDetector {
    stereo: Stereo,
    frame: u64,
    left: Channel,
    right: Channel,
    info: HdcdInfo,
}

impl HdcdDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed the original interleaved little-endian stereo before any processing.
    pub fn feed_pcm(&mut self, pcm: &[u8]) {
        for [l, r] in self.stereo.frames(pcm) {
            self.frame = self.frame.saturating_add(1);
            self.left.push(l, self.frame);
            self.right.push(r, self.frame);
            let (Some((lt, left)), Some((rt, right))) = (self.left.pending, self.right.pending)
            else {
                continue;
            };
            if lt.abs_diff(rt) > 2 * 44100 || (left ^ right) & 0x1f != 0 {
                continue;
            }
            self.left.pending = None;
            self.right.pending = None;
            self.info.packet_count = self.info.packet_count.saturating_add(1);
            self.info.peak_extend |= left & 0x10 != 0;
            self.info.transient_filter |= (left | right) & 0x20 != 0;
            let gain = left & 15;
            if gain != 0 {
                self.info.min_gain_db = self.info.min_gain_db.min(-0.5 * f32::from(gain));
            }
        }
    }

    pub fn finish(self) -> HdcdInfo {
        if self.info.packet_count >= 2 {
            HdcdInfo {
                detected: true,
                ..self.info
            }
        } else {
            HdcdInfo {
                packet_count: self.info.packet_count,
                ..HdcdInfo::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // On-disc bit streams, MSB first, preceded by at least 23 zero LSBs.
    // Decoded commands are 34 (A) and 38 C7 (B), both PE, TF, -4 dB.
    const A: u64 = 0x007d_e0a5_d076;
    const B: u64 = 0x7de0_a5d3_6298;

    fn packets(left: u64, right: u64, repeats: usize) -> HdcdInfo {
        let mut pcm = Vec::new();
        for _ in 0..repeats {
            pcm.extend([0; 4 * 24]);
            for shift in (0..64).rev() {
                pcm.extend([(left >> shift) as u8 & 1, 4, (right >> shift) as u8 & 1, 9]);
            }
        }
        let mut detector = HdcdDetector::new();
        for chunk in pcm.chunks(7) {
            detector.feed_pcm(chunk);
        }
        detector.finish()
    }

    #[test]
    fn recognizes_both_formats_across_chunks() {
        for packet in [A, B] {
            let info = packets(packet, packet, 2);
            assert!(info.detected && info.peak_extend && info.transient_filter);
            assert_eq!(info.packet_count, 2);
            assert_eq!(info.min_gain_db, -4.0);
        }
    }

    #[test]
    fn peak_extend_alone_keeps_positive_zero_gain() {
        let peak_only = 0x007d_e0a5_d053;
        let info = packets(peak_only, peak_only, 2);
        assert!(info.detected && info.peak_extend && !info.transient_filter);
        assert!(info.min_gain_db.is_sign_positive());
        assert_eq!(info.min_gain_db.to_bits(), 0);
    }

    #[test]
    fn pairs_offset_channels_by_level() {
        let info = packets(A << 6, B, 2);
        assert!(info.detected);
        assert_eq!(info.packet_count, 2);
        assert_eq!(info.min_gain_db, -4.0);
    }

    #[test]
    fn rejects_weak_or_invalid_signals() {
        assert!(!packets(B, B, 1).detected);
        assert!(!packets(A, 0, 4).detected);
        assert!(!packets(A ^ 8, A ^ 8, 4).detected);
        assert!(!packets(B ^ 1, B ^ 1, 4).detected);
        let zero_gain = 0x7de0_a5d3_5b6f;
        assert!(!packets(B, zero_gain, 4).detected);
    }

    #[test]
    fn merges_only_confirmed_features() {
        let mut disc = packets(A, A, 1);
        disc.merge(packets(B, B, 1));
        assert!(!disc.detected && !disc.peak_extend);
        let max_gain = 0x7de0_a5d3_541b;
        disc.merge(packets(max_gain, max_gain, 2));
        assert!(disc.detected && !disc.peak_extend);
        assert_eq!(disc.min_gain_db, -7.5);
        disc.merge(packets(B, B, 3));
        assert!(disc.peak_extend && disc.transient_filter);
        assert_eq!(disc.min_gain_db, -7.5);
        assert_eq!(disc.packet_count, 7);
    }

    #[test]
    fn silence_and_noise_are_negative() {
        let mut silence = HdcdDetector::new();
        let mut noise = HdcdDetector::new();
        let mut random = 0xb834c751_u32;
        for _ in 0..44100 * 10 {
            silence.feed_pcm(&[0; 4]);
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            noise.feed_pcm(&random.to_le_bytes());
        }
        assert_eq!(silence.finish(), HdcdInfo::default());
        assert_eq!(noise.finish(), HdcdInfo::default());
    }
}
