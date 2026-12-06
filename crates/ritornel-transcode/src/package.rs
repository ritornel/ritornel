//! Project tags and cover art onto a separate, seekable copy of the audio.

use image::ImageDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use lofty::TextEncoding;
use lofty::config::WriteOptions;
use lofty::error::{
    FileEncodingError, FileParseError, SizeMismatchError, TagParseError, UnknownFormatError,
};
use lofty::file::FileType;
use lofty::id3::v2::{AttachedPictureFrame, ExtendedTextFrame, Frame, Id3v2Tag};
use lofty::ogg::tag::VorbisComments;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::{Accessor, ItemKey, TagExt};
use lofty::probe::Probe;
use lofty::tag::{Tag, TagType};
use serde::Serialize;
use std::fs::{File, OpenOptions};
use std::io::{self, Cursor, Read, Seek};
use std::path::Path;

use ritornel_audio::{FileFacts, audio_end};
use ritornel_store::Id;

use super::{AudioAsset, CacheEntry, GainTag, GainTags, Profile};

/// The version of the tag writer, the pictures read, by format and size, the
/// JPEG settings and the metadata projection, together: what a tagged copy of
/// given inputs looks like. A change to any of them raises it, and every copy
/// already sent is then one with other tags.
pub const TAGGING_VERSION: u32 = 1;

/// The longest sides a device is offered embedded pictures at, in pixels.
pub const COVER_SIZES: [u32; 2] = [300, 500];

/// The name of Ritornel's own tag.
const RITORNEL_ID: &str = "RITORNEL_ID";

/// Cover JPEG encoding quality.
const COVER_QUALITY: u8 = 85;
/// Maximum decoded image side length in pixels.
const MAX_COVER_SIDE: u32 = 8_192;
/// Maximum decoded image buffer size in bytes (64 MiB).
const MAX_COVER_BYTES: u64 = 64 << 20;

/// What a file Ritornel made says it was made from: a hint for a person, or
/// a program, that has the file and nothing else. No plan, check or readback
/// uses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RitornelId {
    pub library: Id,
    pub source_item: Id,
    pub appearance: Id,
}

impl std::fmt::Display for RitornelId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "1/{}/{}/{}",
            self.library, self.source_item, self.appearance
        )
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    Mp3,
    Opus,
    Flac,
}

impl Codec {
    /// The codec a file with this name's end holds.
    pub fn named(name: &str) -> Option<Self> {
        [Self::Mp3, Self::Opus, Self::Flac]
            .into_iter()
            .find(|codec| codec.extension() == name)
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Opus => "opus",
            Self::Flac => "flac",
        }
    }
}

/// The display metadata projected by the caller. Numbers use their native
/// tag fields where the format has them.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub year: Option<u16>,
    pub genre: Option<String>,
    /// What the player applies. A copy whose audio has the gain in it is
    /// written without.
    #[serde(serialize_with = "gain_bits")]
    pub replay_gain: GainTags,
    /// Left out of what a projection is told by: a record regrouped is not
    /// sent again for it.
    #[serde(skip)]
    pub id: Option<RitornelId>,
}

/// Gain by its bits, so that a key is of the exact figures.
fn gain_bits<S: serde::Serializer>(tags: &GainTags, to: S) -> Result<S::Ok, S::Error> {
    [tags.track, tags.album]
        .map(|tag| [tag.gain_db, tag.peak].map(|n| n.map(f32::to_bits)))
        .serialize(to)
}

impl Tags {
    fn tag(&self, kind: TagType) -> Tag {
        let mut tag = Tag::new(kind);
        for (key, value) in [
            (ItemKey::TrackTitle, &self.title),
            (ItemKey::TrackArtist, &self.artist),
            (ItemKey::AlbumTitle, &self.album),
            (ItemKey::AlbumArtist, &self.album_artist),
            (ItemKey::Genre, &self.genre),
        ] {
            if let Some(value) = value {
                tag.insert_text(key, value.clone());
            }
        }
        if let Some(n) = self.track {
            tag.set_track(n);
        }
        if let Some(n) = self.disc {
            tag.set_disk(n);
        }
        if let Some(year) = self.year {
            tag.insert_text(ItemKey::RecordingDate, year.to_string());
        }
        tag
    }

    /// The gain tags as taggers write them, then Ritornel's own, in the
    /// order they are written.
    fn named(&self) -> Vec<(&'static str, String)> {
        let mut named = Vec::new();
        let mut pair = |tag: GainTag, gain: &'static str, peak: &'static str| {
            if let Some(db) = tag.gain_db {
                named.push((gain, format!("{db:.2} dB")));
            }
            if let Some(n) = tag.peak {
                named.push((peak, format!("{n:.6}")));
            }
        };
        pair(
            self.replay_gain.track,
            "REPLAYGAIN_TRACK_GAIN",
            "REPLAYGAIN_TRACK_PEAK",
        );
        pair(
            self.replay_gain.album,
            "REPLAYGAIN_ALBUM_GAIN",
            "REPLAYGAIN_ALBUM_PEAK",
        );
        if let Some(id) = self.id {
            named.push((RITORNEL_ID, id.to_string()));
        }
        named
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Artwork<'a> {
    pub bytes: &'a [u8],
    /// Longest side in pixels. Smaller originals keep their dimensions.
    pub max_side: u32,
}

impl Artwork<'_> {
    /// The picture as it is embedded.
    fn jpeg(self) -> io::Result<Vec<u8>> {
        encode_cover_jpeg(self.bytes, self.max_side)
    }
}

/// Decodes an original cover image and scales it to a JPEG whose longest side
/// is at most `max_side` pixels.
pub fn encode_cover_jpeg(bytes: &[u8], max_side: u32) -> io::Result<Vec<u8>> {
    if max_side == 0 {
        return Err(io::Error::other("cover size must be positive"));
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(io::Error::other)?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_COVER_SIDE);
    limits.max_image_height = Some(MAX_COVER_SIDE);
    limits.max_alloc = Some(MAX_COVER_BYTES);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(io::Error::other)?;
    limits
        .reserve(decoder.total_bytes())
        .map_err(io::Error::other)?;
    decoder.set_limits(limits).map_err(io::Error::other)?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut decoded = image::DynamicImage::from_decoder(decoder).map_err(io::Error::other)?;
    decoded.apply_orientation(orientation);
    let longer = decoded.width().max(decoded.height());
    let scaled = if longer > max_side {
        decoded.resize(max_side, max_side, FilterType::Triangle)
    } else {
        decoded
    };
    let rgb = scaled.to_rgb8();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, COVER_QUALITY)
        .encode_image(&rgb)
        .map_err(|error| io::Error::other(format!("the cover could not be written: {error}")))?;
    Ok(jpeg)
}

#[derive(Debug, Clone, Copy)]
pub struct Package<'a> {
    pub tags: &'a Tags,
    /// A cover that cannot be decoded, or is too large to be, is left out.
    pub artwork: Option<Artwork<'a>>,
    /// Also write an ID3v1 trailer for older MP3 players.
    pub id3v1: bool,
    /// Write only an ID3v2.3 `TXXX:RITORNEL_ID` tag (no text frames, `APIC`,
    /// ReplayGain, or ID3v1), for MP3 players whose metadata lives out of band.
    pub minimal_id3: bool,
}

/// Keep the hold on a derivative until the package call returns.
#[derive(Debug, Clone, Copy)]
pub enum PackageSource<'a> {
    Derivative(&'a CacheEntry),
    Master {
        asset: AudioAsset,
        path: &'a Path,
        facts: FileFacts,
        codec: Codec,
    },
}
impl PackageSource<'_> {
    pub(crate) fn codec(self) -> Codec {
        match self {
            Self::Derivative(entry) => entry.codec(),
            Self::Master { codec, .. } => codec,
        }
    }
    fn input_error(self, error: io::Error) -> io::Error {
        match self {
            Self::Master { .. } => super::master_error(error),
            Self::Derivative(_) => error,
        }
    }
    // The tag writer parses the staged audio before it writes. A malformed
    // master belongs to this track; a write failure can affect every transfer.
    fn tag_error(self, error: FileEncodingError) -> io::Error {
        use std::error::Error;
        let malformed = error.source().is_some_and(|cause| {
            cause.is::<FileParseError>()
                || cause.is::<TagParseError>()
                || cause.is::<UnknownFormatError>()
                || cause.is::<SizeMismatchError>()
                || cause.downcast_ref::<io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                    )
                })
        });
        let error = io::Error::other(error);
        if malformed {
            self.input_error(error)
        } else {
            error
        }
    }
    fn verify(self, input: &File) -> io::Result<()> {
        if let Self::Master { facts, .. } = self
            && FileFacts::of(&input.metadata()?) != facts
        {
            return Err(io::Error::other("master changed since the scan"));
        }
        Ok(())
    }
    fn open(self, expected: FileType) -> io::Result<(File, u64)> {
        let mut input = File::open(self.path())?;
        self.verify(&input)?;
        if Probe::new(std::io::BufReader::new(&mut input))
            .guess_file_type()?
            .file_type()
            != Some(expected)
        {
            return Err(io::Error::other("package source does not match its codec"));
        }
        input.rewind()?;
        // The projection replaces any trailing ID3v1, APE or lyrics tags.
        let end = match self.codec() {
            Codec::Mp3 | Codec::Flac => audio_end(&mut input)?,
            Codec::Opus => input.metadata()?.len(),
        };
        Ok((input, end))
    }
    fn path(&self) -> &Path {
        match self {
            Self::Derivative(entry) => entry.path(),
            Self::Master { path, .. } => path,
        }
    }
}

impl Package<'_> {
    fn check(&self, codec: Codec) -> io::Result<()> {
        if self.id3v1 && codec != Codec::Mp3 {
            return Err(io::Error::other("ID3v1 requires MP3 audio"));
        }
        if self.minimal_id3 {
            if codec != Codec::Mp3 {
                return Err(io::Error::other("minimal ID3 requires MP3 audio"));
            }
            if self.id3v1 {
                return Err(io::Error::other(
                    "minimal ID3 cannot be combined with ID3v1",
                ));
            }
            if self.artwork.is_some() {
                return Err(io::Error::other(
                    "minimal ID3 cannot embed artwork in the MP3",
                ));
            }
        }
        if self.artwork.is_some_and(|art| art.max_side == 0) {
            return Err(io::Error::other("cover size must be positive"));
        }
        Ok(())
    }

    pub(crate) fn write(
        &self,
        source: PackageSource<'_>,
        staged: &Path,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> io::Result<()> {
        let codec = source.codec();
        self.check(codec)?;
        let expected = match codec {
            Codec::Mp3 => FileType::Mpeg,
            Codec::Opus => FileType::Opus,
            Codec::Flac => FileType::Flac,
        };
        let (mut input, end) = source.open(expected).map_err(|e| source.input_error(e))?;
        let mut output = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(staged)?;
        super::copy(&mut (&mut input).take(end), &mut output, cancel, |e| {
            source.input_error(e)
        })?;
        source.verify(&input).map_err(|e| source.input_error(e))?;
        output.rewind()?;
        let mut tag = self.tags.tag(expected.primary_tag_type());
        let cover = self.artwork.and_then(|art| match art.jpeg() {
            Ok(jpeg) => Some(
                Picture::unchecked(jpeg)
                    .pic_type(PictureType::CoverFront)
                    .mime_type(MimeType::Jpeg)
                    .build(),
            ),
            Err(error) => {
                tracing::warn!(%error, "a cover could not be embedded, so a copy goes without");
                None
            }
        });
        super::check_cancel(cancel)?;
        let options = WriteOptions::new()
            .use_id3v23(true)
            .respect_read_only(false);
        if self.minimal_id3 {
            let mut ordered = Id3v2Tag::new();
            if let Some(id) = self.tags.id {
                ordered.insert(Frame::UserText(ExtendedTextFrame::new(
                    TextEncoding::Latin1,
                    RITORNEL_ID,
                    id.to_string(),
                )));
            }
            ordered
                .save_to(&mut output, options.remove_others(true))
                .map_err(|e| source.tag_error(e))?;
            return Ok(());
        }
        let named = self.tags.named();
        if codec == Codec::Mp3 {
            let mut converted = Id3v2Tag::from(tag);
            for (name, value) in named {
                converted.insert(Frame::UserText(ExtendedTextFrame::new(
                    TextEncoding::Latin1,
                    name,
                    value,
                )));
            }
            // Conversion groups fields by frame ID in a hash map. One frame
            // of an ID is told from another by its description, so sorting
            // by both makes the same copy the same bytes every time. Text
            // frames come before APIC so hardware players read every text
            // field before the cover payload.
            let mut frames: Vec<_> = converted.into_iter().collect();
            frames.sort_by(|a, b| frame_order(a).cmp(&frame_order(b)));
            let mut ordered = Id3v2Tag::new();
            for frame in frames {
                ordered.insert(frame);
            }
            if let Some(picture) = cover {
                // Use Latin-1 (0x00) for the empty picture description: a
                // UTF-16 BOM + double-null trips embedded-art parsers on
                // hardware players.
                ordered.insert(Frame::Picture(AttachedPictureFrame::new(
                    TextEncoding::Latin1,
                    picture,
                )));
            }
            ordered.save_to(&mut output, options.remove_others(true))
        } else {
            if let Some(picture) = cover {
                tag.push_picture(picture);
            }
            let mut comments = VorbisComments::from(tag);
            for (name, value) in named {
                comments.insert(name.to_owned(), value);
            }
            comments.save_to(&mut output, options.remove_others(true))
        }
        .map_err(|e| source.tag_error(e))?;
        if self.id3v1 {
            output.rewind()?;
            self.tags
                .tag(TagType::Id3v1)
                .save_to(&mut output, options)
                .map_err(|e| source.tag_error(e))?;
        }
        Ok(())
    }
}

/// What one frame of a tag is ordered by: its ID, then what tells it from
/// another of that ID.
fn frame_order<'a>(frame: &'a Frame<'_>) -> (&'a str, &'a str) {
    let description = match frame {
        Frame::UserText(text) => text.description.as_ref(),
        _ => "",
    };
    (frame.id().as_str(), description)
}

/// What a file on a device is told by: the master's audio, the format it is
/// sent in, the tags and how they are written, and the picture. It is worked
/// out from the library alone. The encoder's build and Ritornel's own tag are
/// left out of it, so a newer encoder or a regrouped record sends no file
/// again by itself.
///
/// It is a digest of each of the four, side by side, so that two keys say
/// what changed between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProjectionKey([u8; 32]);

/// What a file would be written again for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Changed {
    /// The master's audio.
    Audio,
    /// The format it is sent in.
    Format,
    /// The tags, or how they are written.
    Tags,
    /// The picture.
    Cover,
}

impl ProjectionKey {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// What changed most since `old`. Audio and format are more than tags,
    /// and tags more than a picture: only a file whose tags or picture alone
    /// changed may wait.
    pub fn changed_since(&self, old: &Self) -> Option<Changed> {
        let order = [
            Changed::Audio,
            Changed::Format,
            Changed::Tags,
            Changed::Cover,
        ];
        self.0
            .chunks(PART)
            .zip(old.0.chunks(PART))
            .zip(order)
            .find_map(|((new, old), what)| (new != old).then_some(what))
    }

    /// Whether the audio written is the same, whatever is written around it.
    pub fn same_audio(&self, other: &Self) -> bool {
        !matches!(
            self.changed_since(other),
            Some(Changed::Audio | Changed::Format)
        )
    }

    /// Keeps the audio and format parts of this key and zeroes the tags and
    /// cover parts. Used when crash recovery proves the file bytes landed on a
    /// persistent-key device without proving out-of-band metadata or cover art.
    pub fn without_metadata(mut self) -> Self {
        for byte in self.0.iter_mut().skip(PART * 2) {
            *byte = 0;
        }
        self
    }
}

/// The bytes of a projection's key each of its four parts has.
const PART: usize = 8;

/// The key of what a master is written as.
pub fn projection_key(
    asset: AudioAsset,
    sent: Sent,
    tags: &Tags,
    picture: Option<(blake3::Hash, u32)>,
    id3v1: bool,
) -> io::Result<ProjectionKey> {
    projection_key_inner(asset, sent, tags, picture, id3v1, None)
}

/// The key of what a master is written as on an out-of-band metadata player,
/// hashing the canonical album identity (`album`) into the `tags` part so
/// moving a track between releases with identical text triggers a retag.
pub fn out_of_band_projection_key(
    asset: AudioAsset,
    sent: Sent,
    tags: &Tags,
    picture: Option<(blake3::Hash, u32)>,
    album: Option<Id>,
) -> io::Result<ProjectionKey> {
    projection_key_inner(asset, sent, tags, picture, false, Some(album))
}

fn projection_key_inner(
    asset: AudioAsset,
    sent: Sent,
    tags: &Tags,
    picture: Option<(blake3::Hash, u32)>,
    id3v1: bool,
    out_of_band_album: Option<Option<Id>>,
) -> io::Result<ProjectionKey> {
    let sent = match sent {
        Sent::AsIs(codec) => (Some(codec), None),
        Sent::Encoded(profile) => (None, Some(profile.canonical_json()?)),
    };
    let part = |name: &str, of: Vec<u8>| {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"ritornel-projection-v1 ");
        hasher.update(name.as_bytes());
        hasher.update(&[0]);
        hasher.update(&of);
        hasher.finalize()
    };
    let tags_bytes = match out_of_band_album {
        None => serde_json::to_vec(&(TAGGING_VERSION, tags, id3v1))?,
        Some(album) => {
            serde_json::to_vec(&(TAGGING_VERSION, tags, id3v1, album.map(|id| id.to_string())))?
        }
    };
    let parts = [
        part(
            "audio",
            serde_json::to_vec(&(asset.scheme, asset.hash.to_hex().as_str()))?,
        ),
        part("format", serde_json::to_vec(&sent)?),
        part("tags", tags_bytes),
        part(
            "cover",
            serde_json::to_vec(&picture.map(|(hash, side)| (hash.to_hex().to_string(), side)))?,
        ),
    ];
    let mut key = [0; 32];
    for (to, part) in key.chunks_mut(PART).zip(&parts) {
        for (to, from) in to.iter_mut().zip(part.as_bytes()) {
            *to = *from;
        }
    }
    Ok(ProjectionKey(key))
}

/// How a file's audio is made, by value.
#[derive(Debug, Clone, Copy)]
pub enum Sent {
    /// The master's own.
    AsIs(Codec),
    /// Encoded with these settings, whichever build encodes it.
    Encoded(Profile),
}

#[cfg(test)]
mod tests;
