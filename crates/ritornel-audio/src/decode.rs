//! Pure-Rust audio decoding and resampling: a file through Symphonia (or
//! `opus1` for Ogg Opus), ReplayGain scaling, channel mapping, and `rubato`
//! sample-rate conversion. See "Audio pipeline" in docs/internals/playback.md.

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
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
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Time, TimeBase, Timestamp};

use crate::audio_end;
use crate::covers::covers;
use crate::facts::FileFacts;
use crate::gain::{GainTags, ReplayGain, from_metadata};

/// What the output or encoder takes: its sample rate and channel count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputSpec {
    pub rate: u32,
    pub channels: usize,
}

/// What a loaded track is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Format {
    /// The codec, as the decoder names it.
    pub codec: String,
    pub sample_rate_hz: u32,
    pub channels: u32,
    /// Its bit depth, where it has one.
    pub bits: Option<u32>,
    /// Its length, where the container says.
    pub duration_ms: Option<u64>,
}

/// Why a track could not be opened or decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError {
    pub reason: &'static str,
    pub message: String,
}

impl DecodeError {
    pub fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.reason, self.message)
    }
}

impl std::error::Error for DecodeError {}

/// What a track is refused with while bytes it needs to open have not come.
/// No fault of the track's: it is opened again once they have.
pub const NOT_ARRIVED: &str = "not_arrived";

/// Backing byte source for [`Opened`]: a local file or a progressively
/// arriving stream supplied by playback.
pub trait ByteSource: fmt::Debug + Send + Sync {
    fn read_at(&self, buffer: &mut [u8], at: u64) -> std::io::Result<usize>;
    fn unchanged(&self) -> Result<(), DecodeError>;
    fn gave_up(&self) -> bool {
        false
    }
}

#[derive(Debug)]
struct WholeFile {
    path: PathBuf,
    file: File,
    facts: FileFacts,
}

impl ByteSource for WholeFile {
    fn read_at(&self, buffer: &mut [u8], at: u64) -> std::io::Result<usize> {
        crate::platform::read_at(&self.file, buffer, at)
    }

    fn unchanged(&self) -> Result<(), DecodeError> {
        let now = facts_of(&self.file)?;
        if now == self.facts {
            Ok(())
        } else {
            Err(changed(&self.path))
        }
    }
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
    Opus(Box<crate::opus::Decoder>),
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
pub struct Source {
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
    pub info: Format,
    /// Packets that would not decode and were passed over.
    pub bad_packets: u64,
    /// Whether any packet decoded to frames.
    decoded: bool,
    /// The first packet was read to discover the channel count.
    buffered: bool,
    samples: Vec<f32>,
    /// Where in `samples` the frames to hand on begin.
    skip: usize,
    /// The file's ReplayGain tags.
    pub tags: GainTags,
    /// What every sample is multiplied by; 1 leaves the step out.
    pub gain: f32,
    /// For a test: fails at the next packet when armed explicitly.
    #[cfg(any(test, feature = "test-helpers"))]
    fails: bool,
    /// For a test: the packets read.
    #[cfg(any(test, feature = "test-helpers"))]
    pub packets: u64,
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Source")
            .field("info", &self.info)
            .field("from_frame", &self.from_frame)
            .finish_non_exhaustive()
    }
}

fn open_error(error: &Symphonia) -> DecodeError {
    match error {
        Symphonia::Unsupported(_) => DecodeError::new("unsupported_format", error.to_string()),
        _ => DecodeError::new("unreadable", error.to_string()),
    }
}

fn probe(source: Box<dyn MediaSource>, hint: &Hint) -> Result<Box<dyn FormatReader>, DecodeError> {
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
#[derive(Debug, Clone)]
pub struct Opened {
    path: PathBuf,
    bytes: Arc<dyn ByteSource>,
    /// Its length when it was opened.
    len: u64,
    /// Where its audio ends: before any tag after the last frame.
    audio_end: u64,
    /// The covers in it that are not waited for.
    passed_over: Arc<[Range<u64>]>,
}

fn unreadable(error: &std::io::Error) -> DecodeError {
    DecodeError::new("unreadable", error.to_string())
}

/// What the file's handle says of it now: its size and time.
fn facts_of(file: &File) -> Result<FileFacts, DecodeError> {
    let metadata = file.metadata().map_err(|error| unreadable(&error))?;
    Ok(FileFacts::of(&metadata))
}

fn changed(path: &Path) -> DecodeError {
    DecodeError::new(
        "file_changed",
        format!(
            "{} is not the file the library last read: its size or time is not the same. A \
             rescan of its folder reads it again",
            path.display()
        ),
    )
}

fn arrived<T>(bytes: &dyn ByteSource, read: Result<T, DecodeError>) -> Result<T, DecodeError> {
    if bytes.gave_up() {
        Err(DecodeError::new(
            NOT_ARRIVED,
            "what it needs of the file has not arrived",
        ))
    } else {
        read
    }
}

impl Opened {
    /// Opens the file at `path` and, when `expected` is given, holds it to
    /// what the library recorded of it: a file whose size or time is not
    /// what the scan saw is refused, since the library does not know what
    /// it is.
    pub fn open(path: &Path, expected: Option<FileFacts>) -> Result<Self, DecodeError> {
        let file = File::open(path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => DecodeError::new("missing", error.to_string()),
            _ => unreadable(&error),
        })?;
        let facts = facts_of(&file)?;
        if expected.is_some_and(|expected| expected != facts) {
            return Err(changed(path));
        }
        let bytes = Arc::new(WholeFile {
            path: path.to_owned(),
            file,
            facts,
        });
        Self::from_bytes(path, bytes, facts.size_bytes)
    }

    /// Opens a track over a caller-supplied [`ByteSource`] of total length `len`.
    pub fn from_bytes(
        path: &Path,
        bytes: Arc<dyn ByteSource>,
        len: u64,
    ) -> Result<Self, DecodeError> {
        let read = (|| {
            let mut opened = Self {
                path: path.to_owned(),
                bytes: Arc::clone(&bytes),
                len,
                audio_end: len,
                passed_over: Arc::default(),
            };
            opened.audio_end = audio_end(&mut opened.reader(len)).map_err(|e| unreadable(&e))?;
            Ok(opened)
        })();
        arrived(bytes.as_ref(), read)
    }

    /// Reads on after a cover, and not through it, where `passes_over` says so of
    /// its pixels. For a track still on its way.
    pub fn passing_over(
        mut self,
        passes_over: impl Fn(Range<u64>) -> bool,
    ) -> Result<Self, DecodeError> {
        let covers = covers(&mut self.reader(self.len), self.len, passes_over);
        let covers = arrived(self.bytes.as_ref(), Ok(covers))?;
        self.passed_over = covers.unwrap_or_default().into();
        Ok(self)
    }

    /// Returns a view of this opened source backed by `bytes` for a subsequent read.
    pub fn with_bytes(&self, bytes: Arc<dyn ByteSource>) -> Self {
        Self {
            path: self.path.clone(),
            bytes,
            len: self.len,
            audio_end: self.audio_end,
            passed_over: Arc::clone(&self.passed_over),
        }
    }

    /// Fails if the file held open has been written to since it was
    /// opened, which would put other audio under the same listen.
    pub fn unchanged(&self) -> Result<(), DecodeError> {
        self.bytes.unchanged()
    }

    fn reader(&self, len: u64) -> Held {
        Held {
            bytes: Arc::clone(&self.bytes),
            at: 0,
            len,
            passed_over: Arc::clone(&self.passed_over),
        }
    }
}

/// A reader of a file held open, with a place of its own in it.
#[derive(Debug)]
struct Held {
    bytes: Arc<dyn ByteSource>,
    at: u64,
    len: u64,
    passed_over: Arc<[Range<u64>]>,
}

impl Read for Held {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        // Up to the end of a cover passed over, or to the start of the next.
        let cover = self.passed_over.iter().find(|cover| self.at < cover.end);
        let blank = cover.is_some_and(|cover| cover.start <= self.at);
        let end = cover.map_or(
            self.len,
            |cover| if blank { cover.end } else { cover.start },
        );
        let end = end.min(self.len);
        let left = usize::try_from(end.saturating_sub(self.at)).unwrap_or(usize::MAX);
        let Some(buffer) = buffer.get_mut(..buffer.len().min(left)) else {
            return Ok(0);
        };
        if buffer.is_empty() {
            return Ok(0);
        }
        let read = if blank {
            buffer.fill(0);
            buffer.len()
        } else {
            self.bytes.read_at(buffer, self.at)?
        };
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
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn open(path: &Path, start_ms: u64) -> Result<Self, DecodeError> {
        Self::of(&Opened::open(path, None)?, start_ms)
    }

    pub fn of(opened: &Opened, start_ms: u64) -> Result<Self, DecodeError> {
        arrived(opened.bytes.as_ref(), Self::at(opened, start_ms))
    }

    fn at(opened: &Opened, start_ms: u64) -> Result<Self, DecodeError> {
        let mut hint = Hint::new();
        if let Some(extension) = opened
            .path
            .extension()
            .and_then(|extension| extension.to_str())
        {
            hint.with_extension(extension);
        }
        let mut format = probe(Box::new(opened.reader(opened.len)), &hint)?;
        let mut tags = from_metadata(format.as_mut());
        // As the scan reads them: a tag after the last frame of an MP3 or
        // a FLAC is hidden, or its frame scanner would play it as audio.
        if matches!(
            format.format_info().short_name,
            "mp1" | "mp2" | "mp3" | "flac"
        ) && opened.audio_end < opened.len
        {
            format = probe(Box::new(opened.reader(opened.audio_end)), &hint)?;
            // The tags before the audio come first. One after it, where
            // mp3gain and foobar2000 write theirs, gives what they lack.
            tags = from_metadata(format.as_mut()).or(tags);
        }
        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| DecodeError::new("unreadable", "the file has no audio track"))?
            .clone();
        let params = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .ok_or_else(|| DecodeError::new("unreadable", "the audio track has no parameters"))?
            .clone();
        let rate = params
            .sample_rate
            .filter(|rate| *rate > 0)
            .ok_or_else(|| DecodeError::new("unreadable", "the track has no sample rate"))?;
        if !RATES.contains(&rate) {
            return Err(DecodeError::new(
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
                let opus = crate::opus::Decoder::new(params.extra_data.as_deref(), channels)?;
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
            #[cfg(any(test, feature = "test-helpers"))]
            fails: false,
            #[cfg(any(test, feature = "test-helpers"))]
            packets: 0,
            samples: Vec::new(),
            skip: 0,
            tags,
            gain: 1.0,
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

    /// Plays or decodes the track at the ReplayGain `mode` asks for.
    pub fn set_replay_gain(&mut self, mode: ReplayGain) {
        self.gain = mode.select(self.tags).factor();
    }

    /// Arms a test-only failure on the next decoded packet.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn fail_next_packet(&mut self) {
        self.fails = true;
    }

    fn seek_opus(&mut self, start_ms: u64, end: Option<u64>) -> Result<(), DecodeError> {
        let first = self.from_frame;
        self.from_frame = first.saturating_add(start_ms.saturating_mul(48));
        if end.is_some_and(|end| self.from_frame >= end) {
            self.at_end = true;
            return Ok(());
        }
        // Start at least 80 ms before the first audible sample (RFC 7845 §4.6).
        // Symphonia needs the preceding page to timestamp a padded final page.
        // An Ogg page can finish at most 255 Opus packets of 120 ms apiece.
        if self.from_frame.saturating_sub(first) < crate::opus::PREROLL {
            return Ok(());
        }
        let preroll = self.from_frame.saturating_sub(crate::opus::PREROLL);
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

    fn seek(&mut self, start_ms: u64) -> Result<(), DecodeError> {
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
            Err(error) => Err(DecodeError::new("unreadable", error.to_string())),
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
    pub fn discover_channels(&mut self) -> Result<(), DecodeError> {
        if self.channels == 0 {
            self.buffered = self.next_frames()?;
        }
        Ok(())
    }

    /// The track's own rate and channels.
    pub fn spec(&self) -> (u32, usize) {
        (self.rate, self.channels)
    }

    /// The frames the last [`next_frames`](Self::next_frames) decoded, interleaved at
    /// the track's own rate and channels.
    pub fn frames(&self) -> &[f32] {
        self.samples.get(self.skip..).unwrap_or(&[])
    }

    /// Decodes the next frames. `false` at the end. A packet that will not
    /// decode is passed over, but a file that gives no frames at all, from
    /// its start or through packets that would not decode, is unreadable,
    /// not over.
    pub fn next_frames(&mut self) -> Result<bool, DecodeError> {
        #[cfg(any(test, feature = "test-helpers"))]
        if self.fails {
            return Err(DecodeError::new("unreadable", "the test made it so"));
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
                Err(error) => return Err(DecodeError::new("unreadable", error.to_string())),
            };
            #[cfg(any(test, feature = "test-helpers"))]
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
                Err(error) => return Err(DecodeError::new("unreadable", error.to_string())),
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
                return Err(DecodeError::new(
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
    fn over(&self) -> Result<bool, DecodeError> {
        if !self.decoded && (self.bad_packets > 0 || self.from_start) {
            return Err(DecodeError::new(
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
pub struct Convert {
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

impl fmt::Debug for Convert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
    pub fn new(from_rate: u32, from_channels: usize, to: OutputSpec) -> Result<Self, DecodeError> {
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
            .map_err(|error| DecodeError::new("unsupported_format", error.to_string()))?;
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
    pub fn push(
        &mut self,
        frames: &[f32],
        sink: &mut dyn FnMut(&[f32]) -> bool,
    ) -> Result<bool, DecodeError> {
        let channels = self.to.channels;
        let source = if self.from_channels == channels {
            frames
        } else {
            self.map(frames);
            &self.mapped
        };
        self.taken += (source.len() / channels) as u64;
        if self.resampler.is_none() {
            return Ok(sink(source));
        }
        self.pending.extend_from_slice(source);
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
    ) -> Result<bool, DecodeError> {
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
            .map_err(|error| DecodeError::new("output", error.to_string()))?;
        let output_frames = self.resampled.len() / channels;
        let mut output = InterleavedSlice::new_mut(&mut self.resampled, channels, output_frames)
            .map_err(|error| DecodeError::new("output", error.to_string()))?;
        let indexing = Indexing {
            input_offset: 0,
            output_offset: 0,
            partial_len: last.then_some(take),
            active_channels_mask: None,
        };
        let (_, made) = fft
            .process_into_buffer(&input, &mut output, Some(&indexing))
            .map_err(|error| DecodeError::new("output", error.to_string()))?;
        if last {
            self.pending.clear();
        } else {
            self.pending.drain(..take * channels);
        }
        // The resampler's start-up delay is silence before the track.
        let dropped = made.min(self.delay);
        self.delay -= dropped;
        // Nothing is handed on past the track's length at the new rate.
        let expected = self.boundary();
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
    pub fn finish(&mut self, sink: &mut dyn FnMut(&[f32]) -> bool) -> Result<(), DecodeError> {
        if self.resampler.is_none() {
            return Ok(());
        }
        let expected = self.boundary();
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
pub trait Stream {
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

/// Decodes a track, converts it for `to`, and hands every frame to `sink`,
/// until the track ends, `sink` returns false, or `stop` is set.
/// The file is opened by the caller, so that an error in opening it is the
/// caller's to report.
pub fn run(
    source: Source,
    to: OutputSpec,
    stop: &AtomicBool,
    sink: &mut dyn FnMut(&[f32]) -> bool,
) -> Result<(), DecodeError> {
    run_joined(source, to, stop, &mut Sink(sink))
}

/// As `run`, and each time a track ends the stream may give the track
/// that follows it: it is decoded into the same stream with nothing
/// between them, and the stream is told the frame where it begins.
pub fn run_joined(
    mut source: Source,
    to: OutputSpec,
    stop: &AtomicBool,
    stream: &mut dyn Stream,
) -> Result<(), DecodeError> {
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
            let more = match source.next_frames() {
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
        let clean = PathBuf::from("../../fixtures/audio/a.m4a");
        let scratch = tempfile::tempdir().unwrap();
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
        while check.next_frames().unwrap() {}
        assert!(check.decoded && check.bad_packets > 0);
        assert_eq!(counts.0, [check.bad_packets]);
    }

    #[test]
    fn discovering_channels_preserves_the_first_packet() {
        let path = Path::new("../../fixtures/audio/a.flac");
        let mut source = Source::open(path, 0).unwrap();
        source.channels = 0;
        source.discover_channels().unwrap();
        assert_eq!(source.spec(), (16_000, 1));
        let first = source.frames().to_owned();
        let packets = source.packets;
        assert!(!first.is_empty());
        assert!(source.next_frames().unwrap());
        assert_eq!(source.frames(), first);
        assert_eq!(source.packets, packets);
    }

    #[test]
    fn convert_skips_channel_map_copy_when_channels_match() {
        let mut pass = Convert::new(
            48_000,
            2,
            OutputSpec {
                rate: 48_000,
                channels: 2,
            },
        )
        .unwrap();
        let input = [0.25_f32, -0.25, 0.5, -0.5, 0.75, -0.75];
        let mut out = Vec::new();
        assert!(
            pass.push(&input, &mut |frames| {
                out.extend_from_slice(frames);
                true
            })
            .unwrap()
        );
        assert_eq!(out, input);
        assert!(pass.mapped.is_empty());

        let mut resamp = Convert::new(
            96_000,
            2,
            OutputSpec {
                rate: 48_000,
                channels: 2,
            },
        )
        .unwrap();
        let block = vec![0.1_f32; 4096 * 2];
        let mut resampled = Vec::new();
        assert!(
            resamp
                .push(&block, &mut |frames| {
                    resampled.extend_from_slice(frames);
                    true
                })
                .unwrap()
        );
        resamp
            .finish(&mut |frames| {
                resampled.extend_from_slice(frames);
                true
            })
            .unwrap();
        assert_eq!(resampled.len(), 2048 * 2);
        assert!(resamp.mapped.is_empty());

        let mut upmix = Convert::new(
            48_000,
            1,
            OutputSpec {
                rate: 48_000,
                channels: 2,
            },
        )
        .unwrap();
        let mut stereo = Vec::new();
        assert!(
            upmix
                .push(&[0.2, -0.4], &mut |frames| {
                    stereo.extend_from_slice(frames);
                    true
                })
                .unwrap()
        );
        assert_eq!(stereo, [0.2, 0.2, -0.4, -0.4]);
        assert!(!upmix.mapped.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Ones;

    impl ByteSource for Ones {
        fn read_at(&self, buffer: &mut [u8], _: u64) -> std::io::Result<usize> {
            buffer.fill(1);
            Ok(buffer.len())
        }
        fn unchanged(&self) -> Result<(), DecodeError> {
            Ok(())
        }
    }

    /// A reader of the audio alone ends before a tag at the end of the file, and so
    /// may end inside or before a cover that the file has whole.
    #[test]
    fn a_reader_ends_where_it_is_told_whatever_is_passed_over() {
        for (len, expected) in [
            (3, vec![1; 3]),
            (6, vec![1, 1, 1, 1, 0, 0]),
            (10, vec![1, 1, 1, 1, 0, 0, 0, 0, 1, 1]),
        ] {
            let mut held = Held {
                bytes: Arc::new(Ones),
                at: 0,
                len,
                passed_over: Arc::from_iter(std::iter::once(4..8)),
            };
            let mut read = Vec::new();
            held.read_to_end(&mut read).unwrap();
            assert_eq!(read, expected, "{len}");
        }
    }
}
