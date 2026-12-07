//! A device's format: which master is sent as it is and which is encoded, and
//! with what settings.

use std::fmt;

use ritornel_contract::transcode as wire;
use ritornel_contract::{DeviceFormat, DeviceHiRes, DeviceHow, DeviceLossyTarget, DevicePurpose};

use crate::transcode::{Codec, Dsp, Mp3, Profile, Sent, Target, Vbr, deeper_than_flac};

/// Why a format cannot be a device's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BadFormat {
    /// The encoder takes no such settings.
    Settings(String),
    /// The device does not play it.
    NotPlayed(&'static str),
}

impl fmt::Display for BadFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Settings(why) => f.write_str(why),
            Self::NotPlayed(codec) => write!(f, "the device does not play {codec}"),
        }
    }
}

impl std::error::Error for BadFormat {}

/// A format that was checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    profile: Profile,
}

/// The most a CD's audio has.
const CD: Dsp = Dsp {
    replay_gain: crate::transcode::ReplayGain::Off,
    max_rate_hz: Some(44_100),
    max_bits: Some(16),
};

fn target(target: DeviceLossyTarget) -> Target {
    match target {
        DeviceLossyTarget::Mp3 { mode } => Target::Mp3 {
            mode: match mode {
                wire::Mp3::V0 => Mp3::V0,
                wire::Mp3::V2 => Mp3::V2,
                wire::Mp3::Cbr { bitrate_kbps } => Mp3::Cbr(bitrate_kbps),
            },
        },
        DeviceLossyTarget::Opus {
            bitrate_kbps,
            complexity,
            vbr,
        } => Target::Opus {
            bitrate_kbps,
            complexity,
            vbr: match vbr {
                wire::Vbr::Variable => Vbr::Variable,
                wire::Vbr::Constrained => Vbr::Constrained,
                wire::Vbr::HardCbr => Vbr::HardCbr,
            },
        },
    }
}

/// The codec a target is of.
pub(super) fn codec(target: Target) -> Codec {
    match target {
        Target::Mp3 { .. } => Codec::Mp3,
        Target::Opus { .. } => Codec::Opus,
        Target::Flac {} => Codec::Flac,
    }
}

impl Policy {
    /// The policy a format sets, for a device that plays the codecs `plays`.
    pub fn of(format: &DeviceFormat, plays: &[&str]) -> Result<Self, BadFormat> {
        let profile = match *format {
            DeviceFormat::Lossless { hi_res } => Profile {
                target: Target::Flac {},
                dsp: match hi_res {
                    DeviceHiRes::AsIs => Dsp::default(),
                    DeviceHiRes::Cd => CD,
                },
            },
            DeviceFormat::Encode { target: to } => Profile {
                target: target(to),
                dsp: Dsp::default(),
            },
        };
        profile
            .validate()
            .map_err(|error| BadFormat::Settings(error.to_string()))?;
        let codec = codec(profile.target).extension();
        if !plays.contains(&codec) {
            return Err(BadFormat::NotPlayed(codec));
        }
        Ok(Self { profile })
    }

    /// What a master is chosen and encoded by.
    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// How a lossless master of this codec, rate and depth is written once it
    /// is to be encoded. A ceiling it is known to be within is none, so that
    /// a setting that does nothing to a file does not send it again.
    pub fn encoded(&self, codec: &str, rate_hz: i64, bits: Option<i64>) -> (Sent, DeviceHow) {
        let mut profile = self.profile;
        // Floating point, or a depth that is not known, is within none.
        let lowers = profile.dsp.lowers(rate_hz, bits)
            || (profile.dsp.max_bits.is_some()
                && (bits.is_none() || deeper_than_flac(codec, bits)));
        if !lowers {
            profile.dsp.max_rate_hz = None;
            profile.dsp.max_bits = None;
        }
        (
            Sent::Encoded(profile),
            if lowers {
                DeviceHow::Resample
            } else {
                DeviceHow::Encode
            },
        )
    }
}

/// What a folder starts with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurposeDefaults {
    /// The codecs it is taken to play.
    pub plays: Vec<&'static str>,
    /// Its format.
    pub format: DeviceFormat,
    /// The longest side of its pictures.
    pub cover_px: u32,
}

/// What a folder for `purpose` starts with, each of it changed as any other
/// setting is.
pub fn purpose_defaults(purpose: DevicePurpose) -> PurposeDefaults {
    match purpose {
        DevicePurpose::CarStereo => PurposeDefaults {
            plays: vec!["mp3"],
            format: DeviceFormat::Encode {
                target: DeviceLossyTarget::Mp3 {
                    mode: wire::Mp3::V0,
                },
            },
            cover_px: 300,
        },
        DevicePurpose::Phone => PurposeDefaults {
            plays: vec!["flac", "mp3", "opus"],
            format: DeviceFormat::Encode {
                target: DeviceLossyTarget::Opus {
                    bitrate_kbps: 160,
                    complexity: 10,
                    vbr: wire::Vbr::Variable,
                },
            },
            cover_px: 500,
        },
        DevicePurpose::OtherPlayer => PurposeDefaults {
            plays: vec!["flac", "mp3"],
            format: DeviceFormat::Lossless {
                hi_res: DeviceHiRes::Cd,
            },
            cover_px: 300,
        },
        DevicePurpose::PlainCopy => PurposeDefaults {
            plays: vec!["flac", "mp3", "opus"],
            format: DeviceFormat::Lossless {
                hi_res: DeviceHiRes::AsIs,
            },
            cover_px: 500,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: &[&str] = &["flac", "mp3", "opus"];

    #[test]
    fn a_format_no_device_can_have_is_refused() {
        let odd = DeviceFormat::Encode {
            target: DeviceLossyTarget::Mp3 {
                mode: wire::Mp3::Cbr { bitrate_kbps: 123 },
            },
        };
        assert!(matches!(Policy::of(&odd, ALL), Err(BadFormat::Settings(_))));
        let v0 = DeviceFormat::Encode {
            target: DeviceLossyTarget::Mp3 {
                mode: wire::Mp3::V0,
            },
        };
        assert!(Policy::of(&v0, ALL).is_ok());
        assert_eq!(Policy::of(&v0, &["flac"]), Err(BadFormat::NotPlayed("mp3")));
        let as_is = DeviceFormat::Lossless {
            hi_res: DeviceHiRes::AsIs,
        };
        assert_eq!(
            Policy::of(&as_is, &["mp3"]),
            Err(BadFormat::NotPlayed("flac"))
        );
        for purpose in [
            DevicePurpose::CarStereo,
            DevicePurpose::Phone,
            DevicePurpose::OtherPlayer,
            DevicePurpose::PlainCopy,
        ] {
            let defaults = purpose_defaults(purpose);
            assert!(Policy::of(&defaults.format, &defaults.plays).is_ok());
        }
    }

    #[test]
    fn only_a_master_above_a_ceiling_is_written_by_it() {
        let cd = Policy::of(
            &DeviceFormat::Lossless {
                hi_res: DeviceHiRes::Cd,
            },
            ALL,
        )
        .unwrap();
        let as_is = Policy::of(
            &DeviceFormat::Lossless {
                hi_res: DeviceHiRes::AsIs,
            },
            ALL,
        )
        .unwrap();
        let profile = |(sent, how): (Sent, DeviceHow)| match sent {
            Sent::Encoded(profile) => (profile.dsp.max_rate_hz, profile.dsp.max_bits, how),
            Sent::AsIs(_) => panic!("it is encoded"),
        };
        for high in [(96_000, Some(24)), (48_000, Some(16)), (44_100, Some(24))] {
            assert_eq!(
                profile(cd.encoded("flac", high.0, high.1)),
                (Some(44_100), Some(16), DeviceHow::Resample)
            );
        }
        // One whose bits are not known, or are no whole number's.
        for (codec, bits) in [("alac", None), ("pcm_f32le", Some(16))] {
            assert_eq!(
                profile(cd.encoded(codec, 44_100, bits)),
                (Some(44_100), Some(16), DeviceHow::Resample)
            );
        }
        // A setting that does nothing to a file leaves its key as it was.
        for policy in [cd, as_is] {
            assert_eq!(
                profile(policy.encoded("alac", 44_100, Some(16))),
                (None, None, DeviceHow::Encode)
            );
        }
    }
}
