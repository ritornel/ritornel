//! The decode side of the pipeline: a file through Symphonia, then into the
//! output's channels, then through rubato to the output's rate. See "Audio
//! pipeline" in docs/internals/playback.md.
//!
//! Each step is one the pipeline can leave out: a track with no ReplayGain
//! to apply is not scaled, one whose channels are the output's is copied,
//! and one at the output's rate is not resampled, so the samples come out
//! as the decoder made them. Samples are 32-bit float, which holds 16 and
//! 24-bit samples exactly.
//!
//! One decode thread plays a track and every track joined after it, into
//! one stream: tracks at one rate in the same channels share a resampler,
//! so a join is as smooth as the music across it.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::{Error as Symphonia, SeekErrorKind};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{MetadataOptions, StandardTag};
use symphonia::core::packet::Packet;
use symphonia::core::units::{Time, TimeBase, Timestamp};

use crate::media::audio_end;
use crate::playback::arriving::{Arriving, Wait};
use crate::playback::renderer::{FileFacts, Format, RenderError, ReplayGain};

/// What the output takes: its rate and its channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputSpec {
    pub rate: u32,
    pub channels: usize,
}

/// The input frames the resampler takes at a time.
const RESAMPLER_CHUNK: usize = 1024;

/// How far past full scale a sample may go: 96 dB, far past what any
/// real file holds, and far short of what would overflow the resampler's
/// sums.
const LOUDEST: f32 = 65_536.0;

/// The rates a track may be at, from below the lowest any audio is
/// recorded at to the highest. A file that says it is at another is
/// broken, and resampling it could take an age or more memory than there
/// is.
const RATES: std::ops::RangeInclusive<u32> = 1_000..=768_000;

enum Decoder {
    Symphonia(Box<dyn AudioDecoder>),
    Opus(Box<super::opus::Decoder>),
}

impl Decoder {
    /// Write interleaved samples into the reusable buffer and return the channel count.
    fn decode(&mut self, packet: &Packet, samples: &mut Vec<f32>) -> Result<usize, Symphonia> {
        match self {
            Self::Symphonia(decoder) => {
                let audio = decoder.decode(packet)?;
                samples.clear();
                audio.copy_to_vec_interleaved(samples);
                Ok(audio.spec().channels().count())
            }
            Self::Opus(decoder) => decoder.decode(packet, samples),
        }
    }
}

/// One file, open and decoding, from a position.
pub(crate) struct Source {
    format: Box<dyn FormatReader>,
    decoder: Decoder,
    track_id: u32,
    time_base: Option<TimeBase>,
    rate: u32,
    channels: usize,
    /// The first frame to hand on, in source frames from the start: the
    /// position asked for, after a seek lands before it.
    from_frame: u64,
    /// Reading from the beginning must yield audio, even with encoder pre-skip.
    from_start: bool,
    /// Whether a seek went to the end, or past it: nothing is left.
    at_end: bool,
    pub(crate) info: Format,
    /// Packets that would not decode and were passed over.
    pub(crate) bad_packets: u64,
    /// Whether any packet decoded to frames.
    decoded: bool,
    /// The first packet was read to discover the channel count.
    buffered: bool,
    samples: Vec<f32>,
    /// Where in `samples` the frames to hand on begin.
    skip: usize,
    /// The file's ReplayGain tags.
    pub(crate) tags: GainTags,
    /// What every sample is multiplied by; 1 leaves the step out.
    pub(crate) gain: f32,
    /// How its reads wait, where its file is still arriving.
    pub(crate) wait: Arc<Wait>,
    /// For a test: a file named `unreadable-…` fails at its first packet.
    #[cfg(test)]
    fails: bool,
    /// For a test: the packets read.
    #[cfg(test)]
    pub(crate) packets: u64,
}

/// How far under full scale a gain held by its peak takes that peak: a
/// decibel, the usual allowance for the peaks resampling makes between the
/// samples.
const PEAK_HEADROOM: f32 = 0.891;

/// A ReplayGain tag pair: the gain in decibels and the peak it was
/// measured with, as a fraction of full scale.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GainTag {
    pub gain_db: Option<f32>,
    pub peak: Option<f32>,
}

/// A file's ReplayGain tags.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GainTags {
    pub track: GainTag,
    pub album: GainTag,
}

impl GainTag {
    /// This pair, or `other` if this has no gain: a gain and its peak are
    /// measured together, so they are not taken from two tags. Where neither
    /// has a gain, a peak that either has is kept.
    pub(crate) fn or(self, other: Self) -> Self {
        match (self.gain_db, other.gain_db) {
            (Some(_), _) => self,
            (None, Some(_)) => other,
            (None, None) => Self {
                gain_db: None,
                peak: self.peak.or(other.peak),
            },
        }
    }
}

impl GainTags {
    /// These tags, and `other`'s where these have none.
    pub(crate) fn or(self, other: Self) -> Self {
        Self {
            track: self.track.or(other.track),
            album: self.album.or(other.album),
        }
    }

    pub(crate) fn selected(&self, mode: ReplayGain) -> GainTag {
        match mode {
            ReplayGain::Off => GainTag::default(),
            ReplayGain::Track => self.track,
            ReplayGain::Album => self.album.or(self.track),
        }
    }

    /// The factor a track plays at for `mode`. Limited by the peak, less a
    /// decibel for what resampling adds between the samples, and with no
    /// peak tag never above unity, since then nothing says how far it may
    /// go. An untagged file plays unchanged.
    pub(crate) fn factor(&self, mode: ReplayGain) -> f32 {
        let tag = self.selected(mode);
        let Some(db) = tag.gain_db.filter(|db| db.is_finite()) else {
            return 1.0;
        };
        let gain = 10_f32.powf(db / 20.0);
        let ceiling = match tag.peak {
            Some(peak) if peak > 0.0 && peak.is_finite() => PEAK_HEADROOM / peak,
            _ => 1.0,
        };
        // Tags past any real level can take it past what a float holds.
        Some(gain.min(ceiling))
            .filter(|factor| factor.is_finite())
            .unwrap_or(1.0)
    }
}

/// A ReplayGain value as taggers write it: "-6.02 dB", "+3.1", "0.988". What
/// is no finite number is no value, and leaves room for one that is.
pub(crate) fn gain_number(text: &str) -> Option<f32> {
    let text = text.trim();
    let text = text
        .strip_suffix("dB")
        .or_else(|| text.strip_suffix("db"))
        .unwrap_or(text)
        .trim();
    let number: f32 = text.strip_prefix('+').unwrap_or(text).parse().ok()?;
    number.is_finite().then_some(number)
}

/// The ReplayGain tags the reader found, in any block of metadata.
fn gain_tags(format: &mut dyn FormatReader) -> GainTags {
    let opus = format
        .default_track(TrackType::Audio)
        .and_then(|track| track.codec_params.as_ref()?.audio())
        .is_some_and(|audio| audio.codec == CODEC_ID_OPUS);
    let mut tags = GainTags::default();
    let mut r128 = GainTags::default();
    let mut log = format.metadata();
    loop {
        if let Some(revision) = log.current() {
            // Each block of tags gives its own pairs, which the first block
            // with a gain wins.
            let mut found = GainTags::default();
            let per_track = revision.per_track.iter().map(|track| &track.metadata);
            for container in std::iter::once(&revision.media).chain(per_track) {
                for tag in &container.tags {
                    let (slot, value) = match &tag.std {
                        Some(StandardTag::ReplayGainTrackGain(value)) => {
                            (&mut found.track.gain_db, value)
                        }
                        Some(StandardTag::ReplayGainTrackPeak(value)) => {
                            (&mut found.track.peak, value)
                        }
                        Some(StandardTag::ReplayGainAlbumGain(value)) => {
                            (&mut found.album.gain_db, value)
                        }
                        Some(StandardTag::ReplayGainAlbumPeak(value)) => {
                            (&mut found.album.peak, value)
                        }
                        _ => {
                            if opus {
                                super::opus::read_r128(&tag.raw, &mut r128);
                            }
                            continue;
                        }
                    };
                    *slot = slot.or_else(|| gain_number(value));
                }
            }
            tags = tags.or(found);
        }
        if log.is_latest() {
            break;
        }
        log.pop();
    }
    tags.or(r128)
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source")
            .field("info", &self.info)
            .field("from_frame", &self.from_frame)
            .finish_non_exhaustive()
    }
}

fn open_error(error: &Symphonia) -> RenderError {
    match error {
        Symphonia::Unsupported(_) => RenderError::new("unsupported_format", error.to_string()),
        _ => RenderError::new("unreadable", error.to_string()),
    }
}

fn probe(source: Box<dyn MediaSource>, hint: &Hint) -> Result<Box<dyn FormatReader>, RenderError> {
    let stream = MediaSourceStream::new(
        source,
        MediaSourceStreamOptions {
            buffer_len: 64 * 1024,
        },
    );
    symphonia::default::get_probe()
        .probe(
            hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|error| open_error(&error))
}

/// A file a track was opened from, held open: each segment of the track
/// reads this file, whatever has taken its path since. Each reader keeps
/// its own place in it.
#[derive(Debug)]
pub(crate) struct Opened {
    path: PathBuf,
    bytes: Bytes,
    /// Its length when it was opened.
    len: u64,
    /// Where its audio ends: before any tag after the last frame.
    audio_end: u64,
}

/// What a track is read from.
#[derive(Debug, Clone)]
enum Bytes {
    /// A file, which had these facts when it was opened.
    Whole(Arc<File>, FileFacts),
    /// One that is still arriving.
    Arriving(Arc<Arriving>),
}

impl Bytes {
    fn read_at(&self, buffer: &mut [u8], at: u64, wait: &Wait) -> std::io::Result<usize> {
        match self {
            Self::Whole(file, _) => crate::platform::read_at(file, buffer, at),
            Self::Arriving(arriving) => arriving.read_at(buffer, at, wait),
        }
    }
}

/// What a track is refused with while bytes it needs to open have not come.
/// No fault of the track's: it is opened again once they have.
pub(crate) const NOT_ARRIVED: &str = "not_arrived";

/// What came of reading, unless a read gave up on bytes that had not come.
fn arrived<T>(wait: &Wait, read: Result<T, RenderError>) -> Result<T, RenderError> {
    match wait.gave_up() {
        Some(_) => Err(RenderError::new(
            NOT_ARRIVED,
            "what it needs of the file has not arrived",
        )),
        None => read,
    }
}

fn unreadable(error: &std::io::Error) -> RenderError {
    RenderError::new("unreadable", error.to_string())
}

/// What the file's handle says of it now: its size and time.
fn facts_of(file: &File) -> Result<FileFacts, RenderError> {
    let metadata = file.metadata().map_err(|error| unreadable(&error))?;
    Ok(FileFacts::of(&metadata))
}

fn changed(path: &Path) -> RenderError {
    RenderError::new(
        "file_changed",
        format!(
            "{} is not the file the library last read: its size or time is not the same. A \
             rescan of its folder reads it again",
            path.display()
        ),
    )
}

impl Opened {
    /// Opens the file at `path` and, when `expected` is given, holds it to
    /// what the library recorded of it: a file whose size or time is not
    /// what the scan saw is refused, since the library does not know what
    /// it is.
    pub(crate) fn open(path: &Path, expected: Option<FileFacts>) -> Result<Self, RenderError> {
        let file = File::open(path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => RenderError::new("missing", error.to_string()),
            _ => unreadable(&error),
        })?;
        let facts = facts_of(&file)?;
        if expected.is_some_and(|expected| expected != facts) {
            return Err(changed(path));
        }
        let bytes = Bytes::Whole(Arc::new(file), facts);
        Self::of(path, bytes, facts.size_bytes, &Arc::default())
    }

    /// The master still arriving that is to be kept at `path`. Its end is read
    /// here, as `wait` says.
    pub(crate) fn arriving(
        path: &Path,
        arriving: Arc<Arriving>,
        wait: &Arc<Wait>,
    ) -> Result<Self, RenderError> {
        let len = arriving.size_bytes();
        arrived(wait, Self::of(path, Bytes::Arriving(arriving), len, wait))
    }

    fn of(path: &Path, bytes: Bytes, len: u64, wait: &Arc<Wait>) -> Result<Self, RenderError> {
        let mut opened = Self {
            path: path.to_owned(),
            bytes,
            len,
            audio_end: len,
        };
        opened.audio_end =
            audio_end(&mut opened.reader(len, wait)).map_err(|error| unreadable(&error))?;
        Ok(opened)
    }

    /// Fails if the file held open has been written to since it was
    /// opened, which would put other audio under the same listen. One still
    /// arriving is, until it is whole, by what brings it alone.
    pub(crate) fn unchanged(&self) -> Result<(), RenderError> {
        let (now, then) = match &self.bytes {
            Bytes::Whole(file, facts) => (facts_of(file)?, *facts),
            Bytes::Arriving(arriving) => match arriving.facts() {
                Some(facts) => (facts_of(arriving.file())?, facts),
                None => return Ok(()),
            },
        };
        if now == then {
            Ok(())
        } else {
            Err(changed(&self.path))
        }
    }

    fn reader(&self, len: u64, wait: &Arc<Wait>) -> Held {
        Held {
            bytes: self.bytes.clone(),
            wait: Arc::clone(wait),
            at: 0,
            len,
        }
    }
}

/// A reader of a file held open, with a place of its own in it.
#[derive(Debug)]
struct Held {
    bytes: Bytes,
    wait: Arc<Wait>,
    at: u64,
    len: u64,
}

impl Read for Held {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let left = usize::try_from(self.len.saturating_sub(self.at)).unwrap_or(usize::MAX);
        let Some(buffer) = buffer.get_mut(..buffer.len().min(left)) else {
            return Ok(0);
        };
        if buffer.is_empty() {
            return Ok(0);
        }
        let read = self.bytes.read_at(buffer, self.at, &self.wait)?;
        self.at += read as u64;
        Ok(read)
    }
}

impl Seek for Held {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let from = |base: u64, offset: i64| {
            base.checked_add_signed(offset).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "a seek before the start")
            })
        };
        self.at = match to {
            SeekFrom::Start(at) => at,
            SeekFrom::End(offset) => from(self.len, offset)?,
            SeekFrom::Current(offset) => from(self.at, offset)?,
        };
        Ok(self.at)
    }
}

impl MediaSource for Held {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

impl Source {
    /// Opens the file at `path` to play from `start_ms`.
    #[cfg(test)]
    pub(crate) fn open(path: &Path, start_ms: u64) -> Result<Self, RenderError> {
        Self::of(&Opened::open(path, None)?, start_ms)
    }

    /// The file held open, to play from `start_ms`. Bytes that have not
    /// arrived are not waited for.
    pub(crate) fn of(opened: &Opened, start_ms: u64) -> Result<Self, RenderError> {
        Self::waiting(opened, start_ms, &Arc::default())
    }

    /// As [`of`](Self::of), waiting for bytes that have not arrived as `wait`
    /// says.
    pub(crate) fn waiting(
        opened: &Opened,
        start_ms: u64,
        wait: &Arc<Wait>,
    ) -> Result<Self, RenderError> {
        arrived(wait, Self::at(opened, start_ms, wait))
    }

    fn at(opened: &Opened, start_ms: u64, wait: &Arc<Wait>) -> Result<Self, RenderError> {
        let mut hint = Hint::new();
        if let Some(extension) = opened
            .path
            .extension()
            .and_then(|extension| extension.to_str())
        {
            hint.with_extension(extension);
        }
        let mut format = probe(Box::new(opened.reader(opened.len, wait)), &hint)?;
        let mut tags = gain_tags(format.as_mut());
        // As the scan reads them: a tag after the last frame of an MP3 or
        // a FLAC is hidden, or its frame scanner would play it as audio.
        if matches!(
            format.format_info().short_name,
            "mp1" | "mp2" | "mp3" | "flac"
        ) && opened.audio_end < opened.len
        {
            format = probe(Box::new(opened.reader(opened.audio_end, wait)), &hint)?;
            // The tags before the audio come first. One after it, where
            // mp3gain and foobar2000 write theirs, gives what they lack.
            tags = gain_tags(format.as_mut()).or(tags);
        }
        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| RenderError::new("unreadable", "the file has no audio track"))?
            .clone();
        let params = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .ok_or_else(|| RenderError::new("unreadable", "the audio track has no parameters"))?
            .clone();
        let rate = params
            .sample_rate
            .filter(|rate| *rate > 0)
            .ok_or_else(|| RenderError::new("unreadable", "the track has no sample rate"))?;
        if !RATES.contains(&rate) {
            return Err(RenderError::new(
                "unsupported_format",
                format!("the track says it is at {rate} Hz, which no audio is recorded at"),
            ));
        }
        let channels = params
            .channels
            .as_ref()
            .map_or(0, symphonia::core::audio::Channels::count);
        let codecs = symphonia::default::get_codecs();
        let (decoder, from_frame, codec) =
            if params.codec == CODEC_ID_OPUS && format.format_info().short_name == "ogg" {
                let opus = super::opus::Decoder::new(params.extra_data.as_deref(), channels)?;
                // Symphonia reports Ogg Opus timestamps and the end granule before pre-skip.
                let first = track.start_ts.get().max(0) as u64 + u64::from(opus.pre_skip);
                (Decoder::Opus(Box::new(opus)), first, "opus".to_owned())
            } else {
                let decoder = codecs
                    .make_audio_decoder(&params, &AudioDecoderOptions::default())
                    .map_err(|error| open_error(&error))?;
                let name = codecs
                    .get_audio_decoder(params.codec)
                    .map_or("unknown", |codec| codec.codec.info.short_name)
                    .to_owned();
                (Decoder::Symphonia(decoder), 0, name)
            };
        let duration_ms = track
            .num_frames
            .map(|end| end.saturating_sub(from_frame).saturating_mul(1000) / u64::from(rate));
        let mut source = Self {
            format,
            decoder,
            track_id: track.id,
            time_base: track.time_base,
            rate,
            channels,
            from_frame,
            from_start: start_ms == 0,
            at_end: false,
            info: Format {
                codec,
                sample_rate_hz: rate,
                channels: u32::try_from(channels).unwrap_or(0),
                bits: params.bits_per_sample,
                duration_ms,
            },
            bad_packets: 0,
            decoded: false,
            buffered: false,
            #[cfg(test)]
            fails: opened
                .path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("unreadable-")),
            #[cfg(test)]
            packets: 0,
            samples: Vec::new(),
            skip: 0,
            tags,
            gain: 1.0,
            wait: Arc::clone(wait),
        };
        if start_ms > 0 {
            if matches!(source.decoder, Decoder::Opus(_)) {
                source.seek_opus(start_ms, track.num_frames)?;
            } else {
                source.seek(start_ms)?;
            }
        }
        Ok(source)
    }

    /// Plays the track at the ReplayGain `mode` asks for.
    pub(crate) fn set_replay_gain(&mut self, mode: ReplayGain) {
        self.gain = self.tags.factor(mode);
    }

    fn seek_opus(&mut self, start_ms: u64, end: Option<u64>) -> Result<(), RenderError> {
        let first = self.from_frame;
        self.from_frame = first.saturating_add(start_ms.saturating_mul(48));
        if end.is_some_and(|end| self.from_frame >= end) {
            self.at_end = true;
            return Ok(());
        }
        // Start at least 80 ms before the first audible sample (RFC 7845 §4.6).
        // Symphonia needs the preceding page to timestamp a padded final page.
        // An Ogg page can finish at most 255 Opus packets of 120 ms apiece.
        if self.from_frame.saturating_sub(first) < super::opus::PREROLL {
            return Ok(());
        }
        let preroll = self.from_frame.saturating_sub(super::opus::PREROLL);
        if let Decoder::Opus(opus) = &mut self.decoder {
            opus.decode_from = preroll;
        }
        let seek_to = end.map_or(preroll, |end| {
            preroll.min(end.saturating_sub(255 * 5760 + 1))
        });
        if seek_to > first {
            self.format
                .seek(
                    SeekMode::Accurate,
                    SeekTo::Timestamp {
                        ts: Timestamp::new(i64::try_from(seek_to).unwrap_or(i64::MAX)),
                        track_id: self.track_id,
                    },
                )
                .map_err(|error| open_error(&error))?;
        }
        Ok(())
    }

    fn seek(&mut self, start_ms: u64) -> Result<(), RenderError> {
        let to = SeekTo::Time {
            time: Time::from_millis_u64(start_ms),
            track_id: Some(self.track_id),
        };
        match self.format.seek(SeekMode::Accurate, to) {
            Ok(seeked) => {
                self.from_frame = self.frame_of(seeked.required_ts);
                Ok(())
            }
            // A seek to the end, or past it, leaves nothing to play, and
            // nothing to read: a FLAC's reader runs out of file looking for
            // the frame there, and the others say it is out of range.
            Err(Symphonia::SeekError(SeekErrorKind::OutOfRange)) => {
                self.at_end = true;
                Ok(())
            }
            // Running out of file anywhere short of the end the track says
            // it has is a file cut short, or a reader that lost its place.
            Err(Symphonia::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof
                    && self.info.duration_ms.is_none_or(|end| start_ms >= end) =>
            {
                self.at_end = true;
                Ok(())
            }
            Err(error) => Err(RenderError::new("unreadable", error.to_string())),
        }
    }

    /// A timestamp of the track as a frame number at its own rate.
    fn frame_of(&self, ts: Timestamp) -> u64 {
        let ts = u64::try_from(ts.get().max(0)).unwrap_or(0);
        match self.time_base {
            Some(base) => {
                let frames = u128::from(ts) * u128::from(base.numer.get()) * u128::from(self.rate)
                    / u128::from(base.denom.get());
                u64::try_from(frames).unwrap_or(u64::MAX)
            }
            None => ts,
        }
    }

    /// Some containers declare their channel count only in the first packet.
    pub(crate) fn discover_channels(&mut self) -> Result<(), RenderError> {
        if self.channels == 0 {
            self.buffered = self.next()?;
        }
        Ok(())
    }

    /// The track's own rate and channels.
    pub(crate) fn spec(&self) -> (u32, usize) {
        (self.rate, self.channels)
    }

    /// The frames the last [`next`](Self::next) decoded, interleaved at
    /// the track's own rate and channels.
    pub(crate) fn frames(&self) -> &[f32] {
        self.samples.get(self.skip..).unwrap_or(&[])
    }

    /// Decodes the next frames. `false` at the end. A packet that will not
    /// decode is passed over, but a file that gives no frames at all, from
    /// its start or through packets that would not decode, is unreadable,
    /// not over.
    pub(crate) fn next(&mut self) -> Result<bool, RenderError> {
        #[cfg(test)]
        if self.fails {
            return Err(RenderError::new("unreadable", "the test made it so"));
        }
        if std::mem::take(&mut self.buffered) {
            return Ok(true);
        }
        if self.at_end {
            return Ok(false);
        }
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => return self.over(),
                // A file cut short ends where it is cut.
                Err(Symphonia::IoError(error))
                    if error.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return self.over();
                }
                Err(error) => return Err(RenderError::new("unreadable", error.to_string())),
            };
            #[cfg(test)]
            {
                self.packets += 1;
            }
            if packet.track_id != self.track_id {
                continue;
            }
            let first = self.frame_of(packet.pts.saturating_add(packet.trim_start));
            // A fresh Opus decoder only needs the packets in the seek pre-roll.
            if let Decoder::Opus(opus) = &self.decoder
                && first.saturating_add(packet.dur.get()) <= opus.decode_from
            {
                continue;
            }
            let channels = match self.decoder.decode(&packet, &mut self.samples) {
                Ok(channels) => channels,
                Err(Symphonia::DecodeError(_) | Symphonia::IoError(_)) => {
                    self.bad_packets += 1;
                    continue;
                }
                Err(error) => return Err(RenderError::new("unreadable", error.to_string())),
            };
            let frames = self.samples.len().checked_div(channels).unwrap_or(0);
            if frames == 0 || channels == 0 {
                continue;
            }
            self.decoded = true;
            if self.channels == 0 {
                self.channels = channels;
                self.info.channels = u32::try_from(channels).unwrap_or(0);
            }
            if channels != self.channels {
                return Err(RenderError::new(
                    "unreadable",
                    "the channels changed in the middle of the track",
                ));
            }
            // After a seek the packet may begin before the position.
            let skip = usize::try_from(self.from_frame.saturating_sub(first))
                .unwrap_or(usize::MAX)
                .min(frames);
            if skip == frames {
                continue;
            }
            self.skip = skip * channels;
            return Ok(true);
        }
    }

    /// The end of the file, once its packets have run out. Read from its
    /// start, or with packets passed over, a file that gave no frames is
    /// unreadable; one sought near its end may rightly give none.
    fn over(&self) -> Result<bool, RenderError> {
        if !self.decoded && (self.bad_packets > 0 || self.from_start) {
            return Err(RenderError::new(
                "unreadable",
                format!(
                    "no audio would decode: {} packets passed over",
                    self.bad_packets
                ),
            ));
        }
        Ok(false)
    }
}

/// The steps between the decoder and the output: the output's channels,
/// then its rate.
pub(crate) struct Convert {
    from_channels: usize,
    to: OutputSpec,
    resampler: Option<Box<Fft<f32>>>,
    /// Frames in the output's channels waiting for the resampler.
    pending: Vec<f32>,
    /// The resampler's output.
    resampled: Vec<f32>,
    /// Frames of the resampler's start-up delay still to drop.
    delay: usize,
    /// Frames taken in, and frames handed on, after the delay.
    taken: u64,
    given: u64,
    from_rate: u32,
    mapped: Vec<f32>,
}

impl std::fmt::Debug for Convert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Convert")
            .field("from_channels", &self.from_channels)
            .field("to", &self.to)
            .field("resamples", &self.resampler.is_some())
            .finish_non_exhaustive()
    }
}

impl Convert {
    /// The steps from a track's rate and channels to the output's. Either
    /// step that would change nothing is left out.
    pub(crate) fn new(
        from_rate: u32,
        from_channels: usize,
        to: OutputSpec,
    ) -> Result<Self, RenderError> {
        let resampler = if from_rate == to.rate {
            None
        } else {
            let fft = Fft::<f32>::new(
                usize::try_from(from_rate).unwrap_or(0),
                usize::try_from(to.rate).unwrap_or(0),
                RESAMPLER_CHUNK,
                to.channels,
                FixedSync::Input,
            )
            // A rate it cannot convert is the track's, not the output's.
            .map_err(|error| RenderError::new("unsupported_format", error.to_string()))?;
            Some(Box::new(fft))
        };
        let delay = resampler.as_ref().map_or(0, |fft| fft.output_delay());
        let resampled = resampler.as_ref().map_or(Vec::new(), |fft| {
            vec![0.0; fft.output_frames_max() * to.channels]
        });
        Ok(Self {
            from_channels: from_channels.max(1),
            to,
            resampler,
            pending: Vec::new(),
            resampled,
            delay,
            taken: 0,
            given: 0,
            from_rate,
            mapped: Vec::new(),
        })
    }

    /// Whether a track at this rate and in these channels can go on through
    /// these steps, joined to the one before it.
    fn takes(&self, rate: u32, channels: usize) -> bool {
        rate == self.from_rate && channels == self.from_channels
    }

    /// Where the input taken so far ends in the output, in frames from the
    /// first: where a track that ends here ends, once all of it is out.
    fn boundary(&self) -> u64 {
        self.taken * u64::from(self.to.rate) / u64::from(self.from_rate.max(1))
    }

    /// Puts interleaved frames in the output's channels: a mono track goes
    /// to every channel, a track's first channels go to the output's first,
    /// and a channel the track does not have is silent. Two or more going
    /// to one are averaged from the first two.
    fn map(&mut self, frames: &[f32]) {
        let (from, to) = (self.from_channels, self.to.channels);
        self.mapped.clear();
        if from == to {
            self.mapped.extend_from_slice(frames);
            return;
        }
        for frame in frames.chunks_exact(from) {
            for channel in 0..to {
                let sample = match (from, to) {
                    (1, _) => frame.first().copied(),
                    (_, 1) => match (frame.first(), frame.get(1)) {
                        (Some(left), Some(right)) => Some((left + right) * 0.5),
                        (Some(only), None) => Some(*only),
                        _ => None,
                    },
                    _ => frame.get(channel).copied(),
                };
                self.mapped.push(sample.unwrap_or(0.0));
            }
        }
    }

    /// Converts `frames`, interleaved at the track's rate and channels, and
    /// hands what comes out to `sink`. `sink` returns false to stop.
    pub(crate) fn push(
        &mut self,
        frames: &[f32],
        sink: &mut dyn FnMut(&[f32]) -> bool,
    ) -> Result<bool, RenderError> {
        self.map(frames);
        let channels = self.to.channels;
        self.taken += (self.mapped.len() / channels) as u64;
        if self.resampler.is_none() {
            return Ok(sink(&self.mapped));
        }
        let mapped = std::mem::take(&mut self.mapped);
        self.pending.extend_from_slice(&mapped);
        self.mapped = mapped;
        loop {
            let needed = self
                .resampler
                .as_ref()
                .map_or(0, |fft| fft.input_frames_next());
            if self.pending.len() < needed * channels {
                return Ok(true);
            }
            if !self.resample(false, sink)? {
                return Ok(false);
            }
        }
    }

    /// Resamples one chunk of what is pending. The last chunk of a track
    /// is what is left, padded with silence, and after it the chunks are
    /// silence alone, which bring out what the resampler still holds.
    /// Returns what `sink` said.
    fn resample(
        &mut self,
        last: bool,
        sink: &mut dyn FnMut(&[f32]) -> bool,
    ) -> Result<bool, RenderError> {
        let channels = self.to.channels;
        let Some(fft) = self.resampler.as_mut() else {
            return Ok(true);
        };
        let needed = fft.input_frames_next();
        let take = (self.pending.len() / channels).min(needed);
        // The last chunk is padded with silence to a whole one. What is
        // pending past this chunk stays for the next.
        if self.pending.len() < needed * channels {
            self.pending.resize(needed * channels, 0.0);
        }
        let input = InterleavedSlice::new(&self.pending, channels, needed)
            .map_err(|error| RenderError::new("output", error.to_string()))?;
        let output_frames = self.resampled.len() / channels;
        let mut output = InterleavedSlice::new_mut(&mut self.resampled, channels, output_frames)
            .map_err(|error| RenderError::new("output", error.to_string()))?;
        let indexing = Indexing {
            input_offset: 0,
            output_offset: 0,
            partial_len: last.then_some(take),
            active_channels_mask: None,
        };
        let (_, made) = fft
            .process_into_buffer(&input, &mut output, Some(&indexing))
            .map_err(|error| RenderError::new("output", error.to_string()))?;
        if last {
            self.pending.clear();
        } else {
            self.pending.drain(..take * channels);
        }
        // The resampler's start-up delay is silence before the track.
        let dropped = made.min(self.delay);
        self.delay -= dropped;
        // Nothing is handed on past the track's length at the new rate.
        let expected = self.taken * u64::from(self.to.rate) / u64::from(self.from_rate.max(1));
        let room = usize::try_from(expected.saturating_sub(self.given)).unwrap_or(usize::MAX);
        let give = (made - dropped).min(room);
        self.given += give as u64;
        let from = dropped * channels;
        Ok(match self.resampled.get(from..from + give * channels) {
            Some(frames) if !frames.is_empty() => sink(frames),
            _ => true,
        })
    }

    /// The track has ended: what the resampler still holds is handed on,
    /// up to the track's length at the output's rate.
    pub(crate) fn finish(
        &mut self,
        sink: &mut dyn FnMut(&[f32]) -> bool,
    ) -> Result<(), RenderError> {
        if self.resampler.is_none() {
            return Ok(());
        }
        let expected = self.taken * u64::from(self.to.rate) / u64::from(self.from_rate.max(1));
        // Each round feeds a chunk, the last of the track and then silence,
        // until the whole length has come out. The bound stops a resampler
        // that makes nothing.
        for _ in 0..64 {
            if self.given >= expected {
                break;
            }
            if !self.resample(true, sink)? {
                break;
            }
        }
        Ok(())
    }
}

/// Where the decode thread puts what it decodes.
pub(crate) trait Stream {
    /// Hands frames on, in the output's rate and channels. `false` stops
    /// the decoding.
    fn write(&mut self, frames: &[f32]) -> bool;

    /// Reports a completed track that had undecodable packets.
    fn skipped_packets(&mut self, _count: u64) {}

    /// The track to join after the one that has just ended, with the
    /// segment it plays as, if one has been handed over by now. It never
    /// waits for one: with none, the stream is finished.
    fn next(&mut self) -> Option<(u64, Source)> {
        None
    }

    /// The joined track `segment` begins at frame `at` of the stream,
    /// counted from its first.
    fn mark(&mut self, _at: u64, _segment: u64) {}
}

/// A stream that is a sink and nothing more.
struct Sink<'a>(&'a mut dyn FnMut(&[f32]) -> bool);

impl Stream for Sink<'_> {
    fn write(&mut self, frames: &[f32]) -> bool {
        (self.0)(frames)
    }
}

/// Decodes a track, converts it for the output, and hands every frame to
/// `sink`, until the track ends, `sink` returns false, or `stop` is set.
/// The file is opened by the caller, so that an error in opening it is the
/// caller's to report.
pub(crate) fn run(
    source: Source,
    to: OutputSpec,
    stop: &AtomicBool,
    sink: &mut dyn FnMut(&[f32]) -> bool,
) -> Result<(), RenderError> {
    run_joined(source, to, stop, &mut Sink(sink))
}

/// As `run`, and each time a track ends the stream may give the track
/// that follows it: it is decoded into the same stream with nothing
/// between them, and the stream is told the frame where it begins.
pub(crate) fn run_joined(
    mut source: Source,
    to: OutputSpec,
    stop: &AtomicBool,
    stream: &mut dyn Stream,
) -> Result<(), RenderError> {
    let mut convert: Option<Convert> = None;
    // Frames of the stream from steps already finished, at a change of
    // rate or channels.
    let mut base: u64 = 0;
    let mut scaled = Vec::new();
    loop {
        loop {
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            let more = match source.next() {
                Ok(more) => more,
                Err(error) => {
                    // What was decoded is heard before the error ends the
                    // stream: past a join it reaches the marker, so the
                    // track before ends and the failing one fails.
                    if let Some(convert) = &mut convert {
                        convert.finish(&mut |frames| stream.write(frames))?;
                    }
                    return Err(error);
                }
            };
            if !more {
                if source.bad_packets > 0 {
                    stream.skipped_packets(source.bad_packets);
                }
                break;
            }
            let (rate, channels) = source.spec();
            let convert = match &mut convert {
                Some(convert) => convert,
                None => convert.insert(Convert::new(rate, channels, to)?),
            };
            let frames = source.frames();
            let fit = |sample: &f32| sample.abs() <= LOUDEST;
            let frames = if source.gain == 1.0 && frames.iter().all(fit) {
                frames
            } else {
                // A broken float file can hold a sample that is not a
                // number, which is silence, or one too large for the
                // resampler, which is held to the loudest it takes.
                let gain = source.gain;
                scaled.clear();
                scaled.extend(frames.iter().map(|sample| {
                    let sample = sample * gain;
                    if sample.is_finite() {
                        sample.clamp(-LOUDEST, LOUDEST)
                    } else {
                        0.0
                    }
                }));
                &scaled
            };
            if !convert.push(frames, &mut |frames| stream.write(frames))? {
                return Ok(());
            }
        }
        let Some((segment, following)) = stream.next() else {
            break;
        };
        let (rate, channels) = following.spec();
        if let Some(mut ended) = convert.take_if(|convert| !convert.takes(rate, channels)) {
            ended.finish(&mut |frames| stream.write(frames))?;
            base += ended.boundary();
        }
        stream.mark(
            base + convert.as_ref().map_or(0, Convert::boundary),
            segment,
        );
        source = following;
    }
    if let Some(convert) = &mut convert {
        convert.finish(&mut |frames| stream.write(frames))?;
    }
    Ok(())
}

#[cfg(test)]
mod channel_discovery_tests {
    use super::*;

    #[test]
    fn completed_tracks_report_skipped_packets_once() {
        #[derive(Default)]
        struct Counts(Vec<u64>);
        impl Stream for Counts {
            fn write(&mut self, _: &[f32]) -> bool {
                true
            }
            fn skipped_packets(&mut self, count: u64) {
                self.0.push(count);
            }
        }
        let clean = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio/a.m4a");
        let scratch = crate::testing::Scratch::new();
        let damaged = scratch.path().join("skipped.m4a");
        let mut bytes = std::fs::read(&clean).unwrap();
        let mdat = bytes.windows(4).position(|w| w == b"mdat").unwrap();
        let size = u32::from_be_bytes(bytes[mdat - 4..mdat].try_into().unwrap()) as usize;
        // Damage packets in the middle of the AAC payload, preserving both ends and the container.
        bytes[mdat + size / 3..mdat + 2 * size / 3].fill(1);
        std::fs::write(&damaged, bytes).unwrap();
        let mut counts = Counts::default();
        for path in [&clean, &damaged] {
            let source = Source::open(path, 0).unwrap();
            run_joined(
                source,
                OutputSpec {
                    rate: 48_000,
                    channels: 2,
                },
                &AtomicBool::new(false),
                &mut counts,
            )
            .unwrap();
            if path == &clean {
                assert!(counts.0.is_empty());
            }
        }
        let mut check = Source::open(&damaged, 0).unwrap();
        while check.next().unwrap() {}
        assert!(check.decoded && check.bad_packets > 0);
        assert_eq!(counts.0, [check.bad_packets]);
    }

    #[test]
    fn discovering_channels_preserves_the_first_packet() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio/a.flac");
        let mut source = Source::open(&path, 0).unwrap();
        source.channels = 0;
        source.discover_channels().unwrap();
        assert_eq!(source.spec(), (16_000, 1));
        let first = source.frames().to_owned();
        let packets = source.packets;
        assert!(!first.is_empty());
        assert!(source.next().unwrap());
        assert_eq!(source.frames(), first);
        assert_eq!(source.packets, packets);
    }
}
