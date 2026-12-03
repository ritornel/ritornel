//! Decodes Opus packets from Symphonia's Ogg reader into the player's interleaved buffer.

use opus1::SampleRate;
use opus1::multistream::{ChannelMappingTable, MultistreamDecoder};
use ritornel_audio::gain::OpusHead;
use symphonia::core::errors::Error;
use symphonia::core::packet::Packet;

use crate::playback::renderer::RenderError;

/// Warm the predictor for a second. The RFC 7845 minimum (80 ms) leaves an
/// audible difference on low-bitrate SILK streams with long pitch history.
pub(super) const PREROLL: u64 = 48_000;

pub(super) struct Decoder {
    inner: MultistreamDecoder,
    channels: usize,
    /// Earliest packet needed to warm the decoder after seeking.
    pub(super) decode_from: u64,
    pub(super) pre_skip: u16,
}

impl Decoder {
    pub(super) fn new(header: Option<&[u8]>, channels: usize) -> Result<Self, RenderError> {
        // The Ogg reader has already identified the header and its channel positions.
        let head = header
            .and_then(OpusHead::parse)
            .ok_or_else(|| RenderError::new("unreadable", "incomplete OpusHead"))?;
        if channels != usize::from(head.channels) {
            return Err(RenderError::new(
                "unreadable",
                "inconsistent Opus channel count",
            ));
        }
        let rate = SampleRate::Hz48000;
        let mut inner = match head.mapping_family {
            0 if matches!(channels, 1 | 2) => {
                MultistreamDecoder::new(rate, channels, 1, channels - 1, &[0, 1])
            }
            1 => {
                let mut table =
                    ChannelMappingTable::parse(head.mapping_family, head.channels, head.mapping)
                        .ok_or_else(|| {
                            RenderError::new("unreadable", "missing Opus channel mapping")
                        })?;
                // Family 1 names speakers in Vorbis order. The player's buffers
                // use Symphonia's order (front left/right first, then center/LFE).
                table.mapping = match table.mapping.as_slice() {
                    [l, c, r] => vec![*l, *r, *c],
                    [l, c, r, rl, rr] => vec![*l, *r, *c, *rl, *rr],
                    [l, c, r, rl, rr, sub] => vec![*l, *r, *c, *sub, *rl, *rr],
                    [l, c, r, sl, sr, rc, sub] => vec![*l, *r, *c, *sub, *rc, *sl, *sr],
                    [l, c, r, sl, sr, rl, rr, sub] => vec![*l, *r, *c, *sub, *rl, *rr, *sl, *sr],
                    _ => table.mapping,
                };
                MultistreamDecoder::from_mapping_table(rate, &table)
            }
            _ => {
                return Err(RenderError::new(
                    "unsupported_format",
                    "unsupported Opus channel mapping",
                ));
            }
        }
        .map_err(|error| RenderError::new("unreadable", error.to_string()))?;
        inner.set_gain(head.output_gain_q8);
        Ok(Self {
            inner,
            channels,
            decode_from: 0,
            pre_skip: head.pre_skip,
        })
    }

    pub(super) fn decode(
        &mut self,
        packet: &Packet,
        samples: &mut Vec<f32>,
    ) -> Result<usize, Error> {
        let frames = usize::try_from(packet.block_dur().get()).unwrap_or(0);
        if !(1..=5760).contains(&frames) || packet.data.is_empty() {
            return Err(Error::DecodeError("invalid Opus packet duration"));
        }
        samples.resize(frames * self.channels, 0.0);
        let decoded = self
            .inner
            .decode(&packet.data, frames, samples)
            .map_err(|_| Error::DecodeError("invalid Opus packet"))?;
        // The demuxer gets the final packet's padding from the EOS granule.
        samples.truncate(decoded.saturating_sub(packet.trim_end.get() as usize) * self.channels);
        Ok(self.channels)
    }
}
