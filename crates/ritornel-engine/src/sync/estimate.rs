//! How large a file will be and how long a sync takes, before the file is
//! made.

use ritornel_device::mounted::on_disk;

use crate::transcode::{Mp3, Profile, Target};

/// The bytes of a file on a device, and whether they are known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileSize {
    /// Its length.
    pub bytes: u64,
    /// Whether its audio's length is known, and is not an estimate.
    pub exact: bool,
}

/// What the tags of a file come to, near enough.
const TAG_BYTES: u64 = 4 * 1024;

/// What a tagged copy has around its audio: its tags, and a picture no
/// longer on its side than `cover_px`.
pub(super) fn around(cover_px: Option<u32>) -> u64 {
    // A baseline JPEG at the quality covers are written at comes to about a
    // quarter of a byte a pixel.
    TAG_BYTES + cover_px.map_or(0, |side| u64::from(side) * u64::from(side) / 4)
}

/// A master's length and how its audio is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MasterFacts {
    /// Its length in bytes.
    pub bytes: u64,
    /// How long it plays.
    pub duration_ms: u64,
    /// Its sample rate.
    pub rate_hz: i64,
    /// Its bits a sample.
    pub bits: Option<i64>,
}

/// What an encode of a master comes to by the bitrate its settings name. For
/// FLAC, which names none, it is the master's own length, less what is
/// brought down.
pub fn nominal_bytes(master: MasterFacts, profile: Profile) -> u64 {
    let kbps = match profile.target {
        Target::Mp3 { mode: Mp3::V0 } => 245,
        Target::Mp3 { mode: Mp3::V2 } => 190,
        Target::Mp3 {
            mode: Mp3::Cbr(kbps),
        } => u64::from(kbps),
        Target::Opus { bitrate_kbps, .. } => u64::from(bitrate_kbps),
        Target::Flac {} => {
            let scaled = |bytes: u64, to: Option<i64>, from: i64| match to {
                Some(to) if from > to && to > 0 => {
                    let scaled = u128::from(bytes) * u128::from(to.unsigned_abs())
                        / u128::from(from.unsigned_abs());
                    u64::try_from(scaled).unwrap_or(bytes)
                }
                _ => bytes,
            };
            let dsp = profile.dsp;
            let bytes = scaled(master.bytes, dsp.max_rate_hz.map(i64::from), master.rate_hz);
            return scaled(bytes, dsp.max_bits.map(i64::from), master.bits.unwrap_or(0));
        }
    };
    master.duration_ms.saturating_mul(kbps) / 8
}

/// How what encodes really came to compares with their nominal bytes, over
/// every encode in one format whose length is known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NominalRatio {
    real: u128,
    nominal: u128,
}

impl NominalRatio {
    /// Takes one encode into account.
    pub fn learn(&mut self, real: u64, nominal: u64) {
        if nominal > 0 {
            self.real += u128::from(real);
            self.nominal += u128::from(nominal);
        }
    }

    /// Nominal bytes as this library's encodes have really come to.
    pub fn correct(&self, nominal: u64) -> u64 {
        if self.nominal == 0 {
            return nominal;
        }
        u64::try_from(u128::from(nominal) * self.real / self.nominal).unwrap_or(nominal)
    }
}

/// How fast a device is written and the hub encodes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Speed {
    /// The device's write speed: as it was last measured, or its family's.
    pub write_bps: u64,
    /// How many times faster than it plays the hub encodes, over all its
    /// workers.
    pub encode_rate: f64,
}

/// What each file takes besides its bytes: naming it, checking it and
/// writing down what became of it.
const FILE_MS: u64 = 100;

impl Speed {
    /// How long the device takes to write the bytes and finish each file.
    pub fn copy_ms(&self, bytes: u64, files: u64) -> u64 {
        let transfer = u128::from(bytes) * 1000 / u128::from(self.write_bps.max(1));
        u64::try_from(transfer)
            .unwrap_or(u64::MAX)
            .saturating_add(files.saturating_mul(FILE_MS))
    }

    /// How long `bytes` in `files` files take to write, with `encode_ms` of
    /// audio to encode first. Encoding goes on while files are written, so
    /// it is the longer of the two.
    pub(super) fn estimate_ms(&self, bytes: u64, files: u64, encode_ms: u64) -> u64 {
        let encode = encode_ms as f64 / self.encode_rate.max(f64::MIN_POSITIVE);
        self.copy_ms(bytes, files).max(encode as u64)
    }
}

/// What a file takes on a device whose cluster is `cluster`.
pub(super) fn takes(bytes: u64, cluster: u64) -> u64 {
    on_disk(bytes, cluster)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcode::{Dsp, Vbr};

    fn profile(target: Target, dsp: Dsp) -> Profile {
        Profile { target, dsp }
    }

    const FOUR_MINUTES: MasterFacts = MasterFacts {
        bytes: 100_000_000,
        duration_ms: 240_000,
        rate_hz: 96_000,
        bits: Some(24),
    };

    #[test]
    fn a_size_is_the_length_at_the_bitrate_a_setting_names() {
        let mp3 = |mode| profile(Target::Mp3 { mode }, Dsp::default());
        let opus = Target::Opus {
            bitrate_kbps: 160,
            complexity: 10,
            vbr: Vbr::Variable,
        };
        for (profile, bytes) in [
            (mp3(Mp3::V0), 7_350_000),
            (mp3(Mp3::V2), 5_700_000),
            (mp3(Mp3::Cbr(320)), 9_600_000),
            (profile(opus, Dsp::default()), 4_800_000),
            (profile(Target::Flac {}, Dsp::default()), 100_000_000),
            // 44.1 of 96 kHz, and 16 of 24 bits.
            (
                profile(
                    Target::Flac {},
                    Dsp {
                        max_rate_hz: Some(44_100),
                        max_bits: Some(16),
                        ..Dsp::default()
                    },
                ),
                30_625_000,
            ),
        ] {
            assert_eq!(nominal_bytes(FOUR_MINUTES, profile), bytes, "{profile:?}");
        }
        assert_eq!(
            around(Some(500)) - around(None),
            62_500,
            "a picture is counted"
        );
    }

    #[test]
    fn what_encodes_really_came_to_corrects_what_is_not_made_yet() {
        let mut ratio = NominalRatio::default();
        assert_eq!(ratio.correct(1_000), 1_000);
        ratio.learn(90, 100);
        ratio.learn(150, 200);
        assert_eq!(ratio.correct(1_000), 800);
        ratio.learn(5, 0);
        assert_eq!(ratio.correct(1_000), 800);
    }

    #[test]
    fn a_sync_takes_its_bytes_and_its_files_and_never_less_than_its_encodes() {
        let speed = Speed {
            write_bps: 5_000_000,
            encode_rate: 100.0,
        };
        assert_eq!(speed.estimate_ms(50_000_000, 10, 0), 11_000);
        assert_eq!(speed.estimate_ms(50_000_000, 10, 3_000_000), 30_000);
        assert_eq!(speed.estimate_ms(0, 0, 0), 0);
        let stopped = Speed {
            write_bps: 0,
            encode_rate: 0.0,
        };
        assert!(stopped.estimate_ms(1, 1, 1) > 0);
        assert_eq!(takes(1, 16_384), 16_384);
        assert_eq!(takes(16_385, 16_384), 32_768);
        assert_eq!(takes(0, 16_384), 0);
        assert_eq!(takes(5, 0), 5);
    }
}
