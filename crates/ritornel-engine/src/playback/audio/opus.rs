//! Decodes Opus packets from Symphonia's Ogg reader into the player's interleaved buffer.

use opus1::SampleRate;
use opus1::multistream::{ChannelMappingTable, MultistreamDecoder};
use symphonia::core::errors::Error;
use symphonia::core::meta::{RawTag, RawValue};
use symphonia::core::packet::Packet;

use super::decode::GainTags;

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
        let (head, tail) = header
            .and_then(|head| head.strip_prefix(b"OpusHead"))
            .and_then(<[u8]>::split_first_chunk::<11>)
            .ok_or_else(|| RenderError::new("unreadable", "incomplete OpusHead"))?;
        let [
            _,
            count,
            skip_lo,
            skip_hi,
            _,
            _,
            _,
            _,
            gain_lo,
            gain_hi,
            family,
        ] = *head;
        if channels != usize::from(count) {
            return Err(RenderError::new(
                "unreadable",
                "inconsistent Opus channel count",
            ));
        }
        let rate = SampleRate::Hz48000;
        let mut inner = match family {
            0 if matches!(channels, 1 | 2) => {
                MultistreamDecoder::new(rate, channels, 1, channels - 1, &[0, 1])
            }
            1 => {
                let mut table =
                    ChannelMappingTable::parse(family, count, tail).ok_or_else(|| {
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
        inner.set_gain(i16::from_le_bytes([gain_lo, gain_hi]));
        Ok(Self {
            inner,
            channels,
            decode_from: 0,
            pre_skip: u16::from_le_bytes([skip_lo, skip_hi]),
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

/// Opus R128 gains are signed Q7.8 dB relative to the header gain. Translate
/// their -23 LUFS reference to ReplayGain's -18 LUFS before the usual limiter.
pub(super) fn read_r128(tag: &RawTag, tags: &mut GainTags) {
    let slot = if tag.key.eq_ignore_ascii_case("R128_TRACK_GAIN") {
        &mut tags.track.gain_db
    } else if tag.key.eq_ignore_ascii_case("R128_ALBUM_GAIN") {
        &mut tags.album.gain_db
    } else {
        return;
    };
    if let RawValue::String(value) = &tag.value
        && value.len() <= 6
        && let Ok(q8) = value.parse::<i16>()
    {
        slot.get_or_insert(f32::from(q8) / 256.0 + 5.0);
    }
}
