//! Audio packet hashes, raw tags and picture metadata from Symphonia.

pub mod cover;
pub mod decode;
pub mod facts;
pub mod gain;
mod opus;
pub mod platform;
mod wav;

pub use facts::FileFacts;

use ritornel_domain::payload::{Audio, Picture, ReadError, Tag};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use symphonia::core::codecs::audio::well_known::{
    CODEC_ID_AAC, CODEC_ID_ALAC, CODEC_ID_FLAC, CODEC_ID_MP1, CODEC_ID_MP2, CODEC_ID_MP3,
    CODEC_ID_OPUS, CODEC_ID_PCM_ALAW, CODEC_ID_PCM_F32BE, CODEC_ID_PCM_F32LE, CODEC_ID_PCM_F64BE,
    CODEC_ID_PCM_F64LE, CODEC_ID_PCM_MULAW, CODEC_ID_PCM_S8, CODEC_ID_PCM_S16BE,
    CODEC_ID_PCM_S16LE, CODEC_ID_PCM_S24BE, CODEC_ID_PCM_S24LE, CODEC_ID_PCM_S32BE,
    CODEC_ID_PCM_S32LE, CODEC_ID_PCM_U8, CODEC_ID_VORBIS,
};
use symphonia::core::codecs::audio::{AudioCodecId, AudioCodecParameters, VerificationCheck};
use symphonia::core::common::Limit;
use symphonia::core::errors::Error as Symphonia;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions, ReadBytes};
use symphonia::core::meta::{
    MetadataLog, MetadataOptions, RawValue, StandardTag, StandardVisualKey,
};

/// The scheme of the audio hash this reader computes.
pub const HASH_SCHEME: u32 = 1;

/// The largest picture read, embedded in a file or a folder's own image. A
/// larger one is left out, and never held in memory whole.
pub const MAX_PICTURE_BYTES: usize = 64 << 20;

/// A tag value that is bytes is kept, as hex, up to this length.
const MAX_BINARY_TAG_BYTES: usize = 256;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Our own codec names. They are part of the hash, so they never follow a
/// renaming in the demuxer.
fn codec_name(id: AudioCodecId) -> String {
    let name = match id {
        CODEC_ID_FLAC => "flac",
        CODEC_ID_MP3 => "mp3",
        CODEC_ID_MP2 => "mp2",
        CODEC_ID_MP1 => "mp1",
        CODEC_ID_AAC => "aac",
        CODEC_ID_ALAC => "alac",
        CODEC_ID_VORBIS => "vorbis",
        CODEC_ID_OPUS => "opus",
        CODEC_ID_PCM_S8 => "pcm_s8",
        CODEC_ID_PCM_U8 => "pcm_u8",
        CODEC_ID_PCM_S16LE => "pcm_s16le",
        CODEC_ID_PCM_S16BE => "pcm_s16be",
        CODEC_ID_PCM_S24LE => "pcm_s24le",
        CODEC_ID_PCM_S24BE => "pcm_s24be",
        CODEC_ID_PCM_S32LE => "pcm_s32le",
        CODEC_ID_PCM_S32BE => "pcm_s32be",
        CODEC_ID_PCM_F32LE => "pcm_f32le",
        CODEC_ID_PCM_F32BE => "pcm_f32be",
        CODEC_ID_PCM_F64LE => "pcm_f64le",
        CODEC_ID_PCM_F64BE => "pcm_f64be",
        CODEC_ID_PCM_ALAW => "pcm_alaw",
        CODEC_ID_PCM_MULAW => "pcm_mulaw",
        other => return format!("symphonia:{other}"),
    };
    name.to_owned()
}

/// The last `count` bytes before `end`.
fn tail(file: &mut (impl Read + Seek), end: u64, count: u64) -> std::io::Result<Option<Vec<u8>>> {
    if end < count {
        return Ok(None);
    }
    let mut bytes = vec![0; usize::try_from(count).unwrap_or(0)];
    file.seek(SeekFrom::Start(end - count))?;
    file.read_exact(&mut bytes)?;
    Ok(Some(bytes))
}

/// Where the audio ends: the file's length with the trailing ID3v1,
/// Lyrics3v2 and APEv2 tags removed, repeatedly. These are the three kinds
/// of tag that sit after the last frame of an MP3 or a FLAC.
pub fn audio_end(file: &mut (impl Read + Seek)) -> std::io::Result<u64> {
    let mut end = file.seek(SeekFrom::End(0))?;
    loop {
        let before = end;
        if tail(file, end, 128)?.is_some_and(|bytes| bytes.starts_with(b"TAG")) {
            end -= 128;
        }
        if let Some(bytes) = tail(file, end, 15)?
            && bytes.ends_with(b"LYRICS200")
            && let Some(size) = bytes
                .get(..6)
                .and_then(|digits| std::str::from_utf8(digits).ok())
            && let Ok(size) = size.parse::<u64>()
        {
            // The size leaves out these 15 bytes.
            end = end.saturating_sub(size + 15);
        }
        if let Some(bytes) = tail(file, end, 32)?
            && bytes.starts_with(b"APETAGEX")
        {
            let word = |at: usize| {
                bytes
                    .get(at..at + 4)
                    .and_then(|word| <[u8; 4]>::try_from(word).ok())
                    .map_or(0, u32::from_le_bytes)
            };
            // The size is the items and the footer; a header is 32 more.
            let header = if word(20) & 0x8000_0000 != 0 { 32 } else { 0 };
            end = end.saturating_sub(u64::from(word(12)) + header);
        }
        if end == before {
            break;
        }
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(end)
}

/// Probe a media source with the scan's embedded-picture limit. The metadata
/// of a WAV file includes the ID3 tag in a chunk of its own.
pub fn probe(
    mut source: Box<dyn MediaSource>,
    hint: &Hint,
) -> Result<Box<dyn FormatReader>, ReadError> {
    let mut options = FormatOptions::default();
    if source.is_seekable() {
        let id3 = wav::id3(source.as_mut()).map_err(|error| io_failed(&error))?;
        if let Some(id3) = id3 {
            let mut log = MetadataLog::default();
            log.push(id3);
            options.external_data.metadata = Some(log);
        }
        let start = source.seek(SeekFrom::Start(0));
        start.map_err(|error| io_failed(&error))?;
    }
    let stream = MediaSourceStream::new(
        source,
        MediaSourceStreamOptions {
            buffer_len: 64 * 1024,
        },
    );
    let metadata = MetadataOptions::default().limit_visual_bytes(Limit::Maximum(MAX_PICTURE_BYTES));
    symphonia::default::get_probe()
        .probe(hint, stream, options, metadata)
        .map_err(|error| read_error(&error))
}

/// The kind of a read that failed because the file could not be reached,
/// not because of what is in it: it was opened, or read, and the system
/// said no, as a disk that went away does. A scan records nothing of such
/// a read, so the file keeps what was last read of it and is read again.
pub const UNAVAILABLE: &str = "unavailable";

/// The kind of an I/O failure. One the system reports, or a file that has
/// gone, says nothing of the file's content; a short read does.
fn io_kind(error: &std::io::Error) -> &'static str {
    if error.raw_os_error().is_some() || error.kind() == std::io::ErrorKind::NotFound {
        UNAVAILABLE
    } else {
        "io"
    }
}

/// Classify an I/O failure for a scan payload.
pub fn io_failed(error: &std::io::Error) -> ReadError {
    failed(io_kind(error), error.to_string())
}

fn read_error(error: &Symphonia) -> ReadError {
    let kind = match error {
        Symphonia::IoError(error) => io_kind(error),
        Symphonia::DecodeError(_) => "malformed",
        Symphonia::SeekError(_) => "seek",
        Symphonia::Unsupported(_) => "unsupported",
        Symphonia::LimitError(_) => "limit",
        _ => "other",
    };
    ReadError {
        kind: kind.to_owned(),
        message: error.to_string(),
    }
}

pub fn failed(kind: &str, message: impl Into<String>) -> ReadError {
    ReadError {
        kind: kind.to_owned(),
        message: message.into(),
    }
}

/// The size of an image, from the header of a PNG, a JPEG, a GIF, a WebP or
/// a BMP.
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let be16 = |at: usize| {
        let pair = bytes.get(at..)?.first_chunk()?;
        Some(u32::from(u16::from_be_bytes(*pair)))
    };
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let be32 = |at: usize| Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk()?));
        return Some((be32(16)?, be32(20)?));
    }
    let le16 = |at: usize| {
        let pair = bytes.get(at..)?.first_chunk()?;
        Some(u32::from(u16::from_le_bytes(*pair)))
    };
    let le32 = |at: usize| Some(le16(at)? | le16(at + 2)? << 16);
    if bytes.starts_with(b"GIF8") {
        return Some((le16(6)?, le16(8)?));
    }
    if bytes.starts_with(&[0xff, 0xd8]) {
        // Walk the segments to the first start-of-frame.
        let mut at = 2;
        loop {
            if *bytes.get(at)? != 0xff {
                return None;
            }
            let marker = *bytes.get(at + 1)?;
            if marker == 0xff {
                at += 1;
                continue;
            }
            if matches!(marker, 0xd0..=0xd9 | 0x01) {
                at += 2;
                continue;
            }
            let frame = matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc);
            if frame {
                return Some((be16(at + 7)?, be16(at + 5)?));
            }
            at += 2 + usize::try_from(be16(at + 2)?).ok()?;
        }
    }
    if is_webp(bytes) {
        return match bytes.get(12..16)? {
            // Lossy: the first frame's own header, in 14 bits a side.
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            // Lossless: after the signature, 14 bits a side, less one.
            b"VP8L" => {
                let sides = le32(21)?;
                Some(((sides & 0x3fff) + 1, (sides >> 14 & 0x3fff) + 1))
            }
            // Extended: the canvas, 24 bits a side, less one.
            b"VP8X" => Some(((le32(24)? & 0xff_ffff) + 1, (le32(26)? >> 8) + 1)),
            _ => None,
        };
    }
    if bytes.starts_with(b"BM") {
        // The oldest header has sides of 16 bits. The others have signed
        // ones of 32, and a height below zero has its top row first.
        return if le32(14)? == 12 {
            Some((le16(18)?, le16(20)?))
        } else {
            Some((le32(18)?, le32(22)?.cast_signed().unsigned_abs()))
        };
    }
    None
}

fn is_webp(bytes: &[u8]) -> bool {
    bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP")
}

pub fn mime_of(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG") {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if is_webp(bytes) {
        "image/webp"
    } else if bytes.starts_with(b"BM") {
        "image/bmp"
    } else {
        "application/octet-stream"
    }
}

/// Only the bytes identify the image. A tag may describe a different picture,
/// or give dimensions even when the picture block is empty.
pub fn picture(bytes: &[u8], kind: Option<u32>) -> Picture {
    let size = image_size(bytes).filter(|(width, height)| *width > 0 && *height > 0);
    Picture {
        hash: blake3::hash(bytes).to_hex().to_string(),
        mime: mime_of(bytes).to_owned(),
        width: size.map(|(width, _)| width),
        height: size.map(|(_, height)| height),
        size: bytes.len() as u64,
        kind,
    }
}

/// The picture type as ID3v2 and FLAC number it; 3 is a front cover.
fn picture_kind(usage: Option<StandardVisualKey>) -> Option<u32> {
    Some(match usage? {
        StandardVisualKey::FileIcon => 1,
        StandardVisualKey::OtherIcon => 2,
        StandardVisualKey::FrontCover => 3,
        StandardVisualKey::BackCover => 4,
        StandardVisualKey::Leaflet => 5,
        StandardVisualKey::Media => 6,
        StandardVisualKey::LeadArtistPerformerSoloist => 7,
        StandardVisualKey::ArtistPerformer => 8,
        StandardVisualKey::Conductor => 9,
        StandardVisualKey::BandOrchestra => 10,
        StandardVisualKey::Composer => 11,
        StandardVisualKey::Lyricist => 12,
        StandardVisualKey::RecordingLocation => 13,
        StandardVisualKey::RecordingSession => 14,
        StandardVisualKey::Performance => 15,
        StandardVisualKey::ScreenCapture => 16,
        StandardVisualKey::Illustration => 18,
        StandardVisualKey::BandArtistLogo => 19,
        StandardVisualKey::PublisherStudioLogo => 20,
        _ => 0,
    })
}

/// One tag as the payload keeps it: the key and the value as read.
fn tag(block: &str, tag: &symphonia::core::meta::Tag) -> Tag {
    let raw = &tag.raw;
    let text = |value: &RawValue| -> (Vec<String>, Option<u64>) {
        match value {
            RawValue::String(text) => (vec![text.as_ref().clone()], None),
            RawValue::StringList(list) => (list.as_ref().clone(), None),
            RawValue::Binary(bytes) if bytes.len() <= MAX_BINARY_TAG_BYTES => {
                (vec![hex(bytes)], Some(bytes.len() as u64))
            }
            RawValue::Binary(bytes) => (Vec::new(), Some(bytes.len() as u64)),
            RawValue::Boolean(flag) => (vec![flag.to_string()], None),
            RawValue::Flag => (Vec::new(), None),
            RawValue::Float(number) => (vec![number.to_string()], None),
            RawValue::SignedInt(number) => (vec![number.to_string()], None),
            RawValue::UnsignedInt(number) => (vec![number.to_string()], None),
            _ => (Vec::new(), None),
        }
    };
    let (values, binary_len) = text(&raw.value);
    // What tells one frame of this key from another: a TXXX frame's
    // description, a UFID's owner, a freeform atom's mean and name.
    let sub = raw.sub_fields.as_ref().map(|fields| {
        fields
            .iter()
            .flat_map(|field| text(&field.value).0)
            .collect::<Vec<_>>()
            .join(":")
    });
    Tag {
        key: raw.key.clone(),
        block: Some(block.to_owned()),
        sub: sub.filter(|sub| !sub.is_empty()),
        values,
        binary_len,
    }
}

/// Every tag and picture the reader has, across every block of metadata
/// the file holds, each tag with the block it came from.
pub fn metadata(format: &mut dyn FormatReader) -> (Vec<Tag>, Vec<Picture>) {
    metadata_with_visuals(format, &mut |_, _| {})
}

/// As [`metadata`], invoking `on_visual` with each embedded picture and its
/// raw bytes before the bytes are dropped.
pub fn metadata_with_visuals(
    format: &mut dyn FormatReader,
    on_visual: &mut dyn FnMut(&mut Picture, &[u8]),
) -> (Vec<Tag>, Vec<Picture>) {
    let mut pictures = Vec::new();
    let tags = read_tags(
        format,
        Some(VisualSink {
            pictures: &mut pictures,
            on_visual,
        }),
    );
    (tags, pictures)
}

struct VisualSink<'a> {
    pictures: &'a mut Vec<Picture>,
    on_visual: &'a mut dyn FnMut(&mut Picture, &[u8]),
}

/// Playback needs only the tags. Scanning also hashes embedded artwork.
fn read_tags(format: &mut dyn FormatReader, mut visuals: Option<VisualSink<'_>>) -> Vec<Tag> {
    let mut tags = Vec::new();
    let mut log = format.metadata();
    loop {
        if let Some(revision) = log.current() {
            let block = revision.info.short_name;
            let per_track = revision.per_track.iter().map(|track| &track.metadata);
            for container in std::iter::once(&revision.media).chain(per_track) {
                // A split tag shares its raw text between the standard tags
                // derived from it. Separate source tags have separate allocations.
                let frames = container.tags.chunk_by(|a, b| {
                    a.raw.key == b.raw.key
                        && match (&a.raw.value, &b.raw.value) {
                            (RawValue::String(x), RawValue::String(y)) => Arc::ptr_eq(x, y),
                            (RawValue::StringList(x), RawValue::StringList(y)) => Arc::ptr_eq(x, y),
                            _ => false,
                        }
                });
                let mut all = container.tags.iter();
                let is_numbered = all.any(|of| matches!(of.std, Some(StandardTag::TrackNumber(_))));
                tags.extend(frames.filter_map(|frame| frame.first()).map(|read| {
                    let mut tag = tag(block, read);
                    // The number of an MP4 atom is left out when it is 0, and
                    // its total alone would be taken for the number.
                    if !is_numbered
                        && tag.key == "trkn"
                        && let Some(StandardTag::TrackTotal(total)) = read.std
                    {
                        tag.values = vec![format!("0/{total}")];
                    }
                    tag
                }));
                if let Some(sink) = visuals.as_mut() {
                    for found in &container.visuals {
                        let mut pic = picture(&found.data, picture_kind(found.usage));
                        (sink.on_visual)(&mut pic, &found.data);
                        sink.pictures.push(pic);
                    }
                }
            }
        }
        if log.is_latest() {
            break;
        }
        log.pop();
    }
    tags
}

/// Find the embedded picture recorded under this content hash.
pub fn embedded_picture(format: &mut dyn FormatReader, hash: &[u8]) -> Option<Vec<u8>> {
    let mut log = format.metadata();
    loop {
        if let Some(revision) = log.current() {
            let per_track = revision.per_track.iter().map(|track| &track.metadata);
            for container in std::iter::once(&revision.media).chain(per_track) {
                if let Some(found) = container
                    .visuals
                    .iter()
                    .find(|visual| blake3::hash(&visual.data).as_bytes() == hash)
                {
                    return Some(found.data.to_vec());
                }
            }
        }
        if log.is_latest() {
            return None;
        }
        log.pop();
    }
}

/// How many channels the container says there are.
fn channels(params: &AudioCodecParameters) -> Option<u32> {
    let count = params.channels.as_ref()?.count();
    Some(u32::try_from(count).unwrap_or(u32::MAX))
}

/// The STREAMINFO MD5 of a FLAC, unless it is zero, which says that it was left out.
fn flac_md5(params: &AudioCodecParameters) -> Option<String> {
    match params.verification_check {
        Some(VerificationCheck::Md5(md5)) if md5 != [0; 16] => Some(hex(&md5)),
        _ => None,
    }
}

/// Whether a FLAC just probed holds the audio that `had` was read from, told without reading
/// it: the MD5 of its samples, its format and its length are the same, and so is the number of
/// bytes from its first frame to `end`, where its audio ends. Damage within the frames goes
/// unseen.
pub fn same_flac(format: Box<dyn FormatReader + '_>, end: u64, had: &Audio) -> bool {
    let same = || {
        let track = format.default_track(TrackType::Audio)?;
        let params = track.codec_params.as_ref()?.audio()?;
        let rate = params.sample_rate?;
        let duration_ms = (u128::from(track.num_frames?) * 1000).checked_div(u128::from(rate))?;
        Some(
            had.hash_scheme == HASH_SCHEME
                && flac_md5(params)? == *had.flac_md5.as_ref()?
                && had.sample_rate == Some(rate)
                && had.channels == channels(params)
                && had.bits == params.bits_per_sample
                && u128::from(had.duration_ms) == duration_ms,
        )
    };
    same() == Some(true) && format.into_inner().pos().checked_add(had.payload_bytes) == Some(end)
}

/// Hash the selected audio track. A truncated stream can yield both audio and an error.
pub fn read_packets(
    format: &mut dyn FormatReader,
) -> Result<(Audio, Option<ReadError>), ReadError> {
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| failed("no_audio_track", "the file has no audio track"))?
        .clone();
    let params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or_else(|| failed("no_audio_track", "the audio track has no parameters"))?;
    let codec = codec_name(params.codec);
    let channels = channels(params);

    // Only what the packets cannot be read without, and only from a source
    // that is the same in every container. PCM has nothing in its stream,
    // so its rate and channel count are hashed. FLAC takes rate, channels
    // and bit depth from STREAMINFO. Every other codec carries them in its
    // frames or in its configuration.
    let (rate, count, bits) = if codec.starts_with("pcm_") {
        (params.sample_rate.unwrap_or(0), channels.unwrap_or(0), 0)
    } else if codec == "flac" {
        (
            params.sample_rate.unwrap_or(0),
            channels.unwrap_or(0),
            params.bits_per_sample.unwrap_or(0),
        )
    } else {
        (0, 0, 0)
    };
    let extra: &[u8] = params.extra_data.as_deref().unwrap_or(&[]);
    // FLAC is deliberately absent: its extra data is STREAMINFO, which
    // also holds the MD5, the sample count and frame sizes that tools
    // rewrite.
    let hashed = matches!(codec.as_str(), "aac" | "alac" | "vorbis" | "opus")
        || codec.starts_with("symphonia:");
    let mut config: &[u8] = if hashed { extra } else { &[] };
    // CAF wraps the 24-byte ALACSpecificConfig in `frma` and `alac` atoms.
    if codec == "alac" && config.len() == 48 && config.get(4..8) == Some(b"frma".as_slice()) {
        config = config.get(24..).unwrap_or(config);
    }
    let length = |bytes: &[u8]| u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_le_bytes();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ritornel-audio\x01");
    hasher.update(&length(codec.as_bytes()));
    hasher.update(codec.as_bytes());
    hasher.update(&rate.to_le_bytes());
    hasher.update(&count.to_le_bytes());
    hasher.update(&bits.to_le_bytes());
    hasher.update(&length(config));
    hasher.update(config);

    let (mut packets, mut payload_bytes, mut units) = (0_u64, 0_u64, 0_u64);
    let mut error = None;
    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(failure) => {
                // A truncated file ends in an error. What was read is kept,
                // and its hash differs from the whole file's.
                error = Some(read_error(&failure));
                break;
            }
        };
        if packet.track_id != track.id {
            continue;
        }
        hasher.update(&packet.data);
        packets += 1;
        payload_bytes += packet.data.len() as u64;
        // The duration is that of the packets read: a header's sample
        // count can be stale.
        units += packet
            .dur
            .get()
            .saturating_sub(packet.trim_start.get())
            .saturating_sub(packet.trim_end.get());
    }
    if packets == 0 {
        // Two different files that yield no packets would hash the same.
        return Err(error.unwrap_or_else(|| failed("no_packets", "the audio track has no packets")));
    }
    let duration_ms = match (track.time_base, params.sample_rate) {
        (Some(base), _) => {
            u128::from(units) * u128::from(base.numer.get()) * 1000 / u128::from(base.denom.get())
        }
        (None, Some(rate)) if rate > 0 => u128::from(units) * 1000 / u128::from(rate),
        _ => 0,
    };
    Ok((
        Audio {
            opus_output_gain_q8: if params.codec == CODEC_ID_OPUS {
                gain::OpusHead::parse(extra).map(|head| head.output_gain_q8)
            } else {
                None
            },
            hash_scheme: HASH_SCHEME,
            hash: hasher.finalize().to_hex().to_string(),
            codec,
            sample_rate: params.sample_rate,
            channels,
            bits: params.bits_per_sample,
            duration_ms: u64::try_from(duration_ms).unwrap_or(u64::MAX),
            packets,
            payload_bytes,
            flac_md5: flac_md5(params),
        },
        error,
    ))
}

#[cfg(test)]
mod tests;
