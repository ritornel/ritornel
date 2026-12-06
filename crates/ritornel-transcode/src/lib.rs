//! File decoding, encoder backends, content-addressed derivative cache, and
//! ephemeral transfer packaging. See "Transcoding" in docs/internals/playback.md
//! and docs/internals/transcoding.md.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

mod cache;
mod cli;
mod package;
pub use cache::{CacheEntry, Derivative, Pin, PinOwner, TranscodeCache};
pub use package::{
    Artwork, COVER_SIZES, Changed, Codec, Package, PackageSource, ProjectionKey, RitornelId, Sent,
    TAGGING_VERSION, Tags, encode_cover_jpeg, out_of_band_projection_key, projection_key,
};
mod platform;
mod pool;
pub use pool::{
    Cover, EncodeItem, Encoded, Encoding, Master, Packaging, PreparedTransfer, SYNC_WINDOW,
    TranscodePool, Transfer, TransferAudio, TransferError, TransferItem, TransferReader,
};
mod quantise;

mod profile;
mod selection;
#[cfg(test)]
mod testing;

use ritornel_audio::FileFacts;
use ritornel_audio::decode::{self, DecodeError, Opened, Source};
use ritornel_contract::transcode::TranscodeBlocked;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub use cli::{FlacEncoder, LameEncoder, OpusEncoder};
pub use profile::{Dsp, Mp3, Profile, ReplayGain, Target, Vbr};
pub use ritornel_audio::decode::PcmSpec;
pub use ritornel_audio::gain::{GainTag, GainTags};
pub use selection::{SourceChoice, SourceCopy, choose_source};

/// The most bits a sample a FLAC encode holds: what the decoder's samples do.
pub(crate) const DEEPEST_FLAC: u16 = 24;

/// Whether audio, by its codec and the bits a sample where those are known,
/// holds more than a FLAC encode does. Floating point always does.
pub fn deeper_than_flac(codec: &str, bits: Option<i64>) -> bool {
    codec.starts_with("pcm_f") || bits.is_some_and(|bits| bits > i64::from(DEEPEST_FLAC))
}

/// One master held open read-only, ready to stream once. Sample blocks are
/// interleaved in source channel order.
#[derive(Debug)]
pub struct Pcm {
    source: Source,
    opened: Opened,
    seed: blake3::Hash,
}

impl Pcm {
    pub fn open(path: &Path, facts: Option<FileFacts>) -> io::Result<Self> {
        let opened = Opened::open(path, facts).map_err(decode_error)?;
        let mut source = Source::of(&opened, 0).map_err(decode_error)?;
        source.discover_channels().map_err(decode_error)?;
        Ok(Self {
            source,
            opened,
            seed: blake3::Hash::from_bytes([0; 32]),
        })
    }

    /// What the library holds of this master: the audio, which dither is
    /// seeded from, and the gain its tags give, which a key was made with
    /// and so is the gain applied.
    pub fn known_as(mut self, asset: AudioAsset, gain: GainTags) -> Self {
        self.seed = asset.hash;
        self.source.tags = gain;
        self
    }

    /// The bits a sample an encode of FLAC is written with: the master's,
    /// or the ceiling where that is lower.
    pub(crate) fn width(&self, dsp: Dsp) -> u16 {
        let master = match self.source.info.bits {
            Some(bits) if bits <= 16 => 16,
            _ => DEEPEST_FLAC,
        };
        dsp.max_bits.map_or(master, |max| max.min(master))
    }

    /// Whether the master holds more than a FLAC encode does, and no ceiling
    /// says it may be written with less.
    pub(crate) fn too_deep(&self, dsp: Dsp) -> bool {
        let info = &self.source.info;
        dsp.max_bits.is_none() && deeper_than_flac(&info.codec, info.bits.map(i64::from))
    }

    /// Whether writing `width` bits a sample loses what the samples hold,
    /// so that dither stands in for it.
    pub(crate) fn loses(&self, dsp: Dsp, width: u16) -> bool {
        let (rate, _) = self.source.spec();
        self.source
            .info
            .bits
            .is_none_or(|bits| bits > u32::from(width))
            || dsp.max_rate_hz.is_some_and(|max| max < rate)
    }

    pub fn spec(&self, dsp: Dsp) -> io::Result<PcmSpec> {
        dsp.validate()?;
        let (rate, channels) = self.source.spec();
        if channels == 0 {
            return Err(master_error("unknown source channel count"));
        }
        Ok(PcmSpec {
            rate: rate.min(dsp.max_rate_hz.unwrap_or(rate)),
            channels,
        })
    }

    /// Gain metadata as read from this master, before applying the profile.
    pub fn gain_tags(&self) -> GainTags {
        self.source.tags
    }

    pub fn stream(
        mut self,
        dsp: Dsp,
        cancel: &AtomicBool,
        sink: &mut dyn FnMut(&[f32]) -> io::Result<()>,
    ) -> io::Result<()> {
        let spec = self.spec(dsp)?;
        self.source.set_replay_gain(dsp.replay_gain);
        let mut written = Ok(());
        let decoded = decode::run(self.source, spec, cancel, &mut |samples| {
            if written.is_ok() {
                written = sink(samples);
            }
            written.is_ok()
        });
        check_cancel(cancel)?;
        written?;
        decoded.map_err(decode_error)?;
        self.opened.unchanged().map_err(decode_error)
    }
}

/// This master cannot be used for this transfer. Sync records the failure on
/// the track and leaves the consecutive systemic failure count alone.
fn master_error(reason: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn decode_error(error: DecodeError) -> io::Error {
    master_error(error.to_string())
}

fn copy(
    reader: &mut impl io::Read,
    writer: &mut impl Write,
    cancel: &AtomicBool,
    read_error: impl FnOnce(io::Error) -> io::Error,
) -> io::Result<()> {
    use io::BufRead;
    let mut input = io::BufReader::with_capacity(64 * 1024, reader);
    loop {
        check_cancel(cancel)?;
        let block = match input.fill_buf() {
            Ok([]) => return Ok(()),
            Ok(block) => block,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(read_error(error)),
        };
        writer.write_all(block)?;
        let count = block.len();
        input.consume(count);
    }
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "encoding cancelled",
        ))
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderId {
    pub family: &'static str,
    pub version: String,
}

/// Scheme and digest recorded for the audio packets by the scanner.
#[derive(Debug, Clone, Copy)]
pub struct AudioAsset {
    pub scheme: u32,
    pub hash: blake3::Hash,
}

impl EncoderId {
    /// Inputs are length-delimited by JSON. Bump the epoch when changing DSP,
    /// sample packing or adapter defaults in ways that alter encoded audio.
    pub fn derivative_key(
        &self,
        asset: AudioAsset,
        profile: Profile,
        tags: GainTags,
    ) -> io::Result<blake3::Hash> {
        profile.validate()?;
        const EPOCH: u32 = 1;
        let gain = profile.dsp.replay_gain.select(tags);
        let bytes = serde_json::to_vec(&(
            "ritornel-derivative-v1",
            asset.scheme,
            asset.hash.to_hex().as_str(),
            self.family,
            &self.version,
            EPOCH,
            profile,
            gain.gain_db.map(f32::to_bits),
            gain.peak.map(f32::to_bits),
        ))?;
        Ok(blake3::hash(&bytes))
    }
}

/// An encoder consumes one PCM stream, publishing only a complete new file.
/// Missing optional programs return Ok(None) at probe time.
pub trait Encoder: Send + Sync {
    fn probe(&self) -> io::Result<Option<EncoderId>>;
    fn supports(&self, profile: Profile) -> bool;
    /// Encode one file using its derivative key for reproducible container framing.
    fn encode(
        &self,
        pcm: Pcm,
        profile: Profile,
        key: blake3::Hash,
        output: &Path,
        cancel: &AtomicBool,
    ) -> io::Result<()>;
}

/// A deterministic backend for callers exercising the pipeline without codecs.
#[derive(Debug)]
pub struct FakeEncoder;

impl Encoder for FakeEncoder {
    fn probe(&self) -> io::Result<Option<EncoderId>> {
        Ok(Some(EncoderId {
            family: "fake",
            version: "1".into(),
        }))
    }

    fn supports(&self, profile: Profile) -> bool {
        profile.validate().is_ok()
    }

    fn encode(
        &self,
        pcm: Pcm,
        profile: Profile,
        _key: blake3::Hash,
        output: &Path,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        if !self.supports(profile) {
            return Err(io::Error::other("unsupported fake encoder profile"));
        }
        let spec = pcm.spec(profile.dsp)?;
        let mut hash = blake3::Hasher::new();
        hash.update(profile.canonical_json()?.as_bytes());
        hash.update(&spec.rate.to_le_bytes());
        hash.update(&(spec.channels as u64).to_le_bytes());
        pcm.stream(profile.dsp, cancel, &mut |samples| {
            for s in samples {
                hash.update(&s.to_le_bytes());
            }
            Ok(())
        })?;
        let mut stage = staged(output)?;
        stage.write_all(hash.finalize().as_bytes())?;
        publish(stage, output, cancel)
    }
}

fn output_dir(output: &Path) -> &Path {
    output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn staged(output: &Path) -> io::Result<tempfile::NamedTempFile> {
    tempfile::NamedTempFile::new_in(output_dir(output))
}

fn publish(stage: tempfile::NamedTempFile, output: &Path, cancel: &AtomicBool) -> io::Result<()> {
    check_cancel(cancel)?;
    stage.persist_noclobber(output)?;
    Ok(())
}

/// The master chosen for one appearance, and how it is sent.
#[derive(Debug, Clone)]
pub enum MasterChoice {
    PassThrough(Master, Codec),
    Encode(Master),
    Blocked(TranscodeBlocked),
}

/// Gives [`TranscodePool`] read/write access to [`ritornel_store::ServerStore`],
/// allowing wrapper newtypes in downstream crates to share ownership cleanly.
pub trait StoreAccess: Send + Sync + 'static {
    fn store(&self) -> &ritornel_store::ServerStore;
}

impl StoreAccess for ritornel_store::ServerStore {
    fn store(&self) -> &ritornel_store::ServerStore {
        self
    }
}

impl<T: StoreAccess + ?Sized> StoreAccess for std::sync::Arc<T> {
    fn store(&self) -> &ritornel_store::ServerStore {
        (**self).store()
    }
}

#[cfg(test)]
mod tests;
