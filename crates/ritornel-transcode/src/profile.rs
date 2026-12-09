//! The settings that determine the encoded audio bytes.

use serde::{Deserialize, Serialize};
use std::io;

pub use ritornel_audio::gain::ReplayGain;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Dsp {
    pub replay_gain: ReplayGain,
    pub max_rate_hz: Option<u32>,
    /// FLAC only: a lossy format has no bits a sample. It is left out of
    /// the canonical form where there is none, so that the keys of the
    /// encodes made before it are still theirs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bits: Option<u16>,
}

impl Dsp {
    /// Whether a master of this rate and depth is above a ceiling. A depth
    /// that is not known is not.
    pub fn lowers(self, rate_hz: i64, bits: Option<i64>) -> bool {
        self.max_rate_hz.is_some_and(|max| rate_hz > i64::from(max))
            || self
                .max_bits
                .zip(bits)
                .is_some_and(|(max, bits)| bits > i64::from(max))
    }

    pub(super) fn validate(self) -> io::Result<()> {
        if self.max_rate_hz.is_some_and(|hz| {
            !matches!(
                hz,
                8000 | 11025
                    | 12000
                    | 16000
                    | 22050
                    | 24000
                    | 32000
                    | 44100
                    | 48000
                    | 88200
                    | 96000
                    | 176400
                    | 192000
            )
        }) {
            return Err(io::Error::other("unsupported sample-rate ceiling"));
        }
        if self.max_bits.is_some_and(|bits| !matches!(bits, 16 | 24)) {
            return Err(io::Error::other("a bit-depth ceiling is 16 or 24"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Vbr {
    Variable,
    Constrained,
    HardCbr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mp3 {
    V0,
    V2,
    Cbr(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "codec", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Mp3 {
        mode: Mp3,
    },
    Opus {
        bitrate_kbps: u16,
        complexity: u8,
        vbr: Vbr,
    },
    Flac {},
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub target: Target,
    #[serde(default)]
    pub dsp: Dsp,
}

impl Profile {
    pub fn validate(self) -> io::Result<()> {
        self.dsp.validate()?;
        match self.target {
            Target::Mp3 {
                mode: Mp3::Cbr(kbps),
            } if !matches!(
                kbps,
                32 | 40 | 48 | 56 | 64 | 80 | 96 | 112 | 128 | 160 | 192 | 224 | 256 | 320
            ) =>
            {
                Err(io::Error::other("unsupported MP3 CBR bitrate"))
            }
            Target::Opus {
                bitrate_kbps,
                complexity,
                ..
            } if !(6..=256).contains(&bitrate_kbps) || complexity > 10 => Err(io::Error::other(
                "Opus requires 6–256 kbps and complexity 0–10",
            )),
            Target::Flac {} if self.dsp.replay_gain != ReplayGain::Off => {
                Err(io::Error::other("FLAC keeps its gain in tags"))
            }
            Target::Mp3 { .. } | Target::Opus { .. } if self.dsp.max_bits.is_some() => {
                Err(io::Error::other("a bit-depth ceiling requires FLAC"))
            }
            _ => Ok(()),
        }
    }

    /// A normalized representation with defaults present and stable field order.
    pub fn canonical_json(self) -> io::Result<String> {
        self.validate()?;
        Ok(serde_json::to_string(&self)?)
    }
}

// The contract describes a running profile to clients. The transcode crate
// serializes its own profile for configuration and cache keys, independently
// of that wire format.
impl From<Profile> for ritornel_contract::transcode::Profile {
    fn from(profile: Profile) -> Self {
        use ritornel_contract::transcode as wire;
        let target = match profile.target {
            Target::Flac {} => wire::Target::Flac {},
            Target::Mp3 { mode } => wire::Target::Mp3 {
                mode: match mode {
                    Mp3::V0 => wire::Mp3::V0,
                    Mp3::V2 => wire::Mp3::V2,
                    Mp3::Cbr(kbps) => wire::Mp3::Cbr { bitrate_kbps: kbps },
                },
            },
            Target::Opus {
                bitrate_kbps,
                complexity,
                vbr,
            } => wire::Target::Opus {
                bitrate_kbps,
                complexity,
                vbr: match vbr {
                    Vbr::Variable => wire::Vbr::Variable,
                    Vbr::Constrained => wire::Vbr::Constrained,
                    Vbr::HardCbr => wire::Vbr::HardCbr,
                },
            },
        };
        Self {
            target: target.into(),
            dsp: wire::Dsp {
                max_rate_hz: profile.dsp.max_rate_hz,
                max_bits: profile.dsp.max_bits,
                replay_gain: match profile.dsp.replay_gain {
                    ReplayGain::Off => wire::ReplayGain::Off,
                    ReplayGain::Album => wire::ReplayGain::Album,
                    ReplayGain::Track => wire::ReplayGain::Track,
                },
            },
        }
    }
}
