//! ReplayGain and Opus output levels.

use ritornel_domain::payload::Tag;
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::formats::{FormatReader, TrackType};
use symphonia::core::meta::{RawValue, StandardTag};

/// Which ReplayGain tag a track plays at. See "Audio pipeline" in
/// docs/internals/playback.md.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayGain {
    /// None: the samples as they are.
    #[default]
    Off,
    /// The track's gain.
    Track,
    /// The album's gain, or the track's where the album has none.
    Album,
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
    fn or(self, other: Self) -> Self {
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
    pub fn or(self, other: Self) -> Self {
        Self {
            track: self.track.or(other.track),
            album: self.album.or(other.album),
        }
    }

    pub fn selected(&self, mode: ReplayGain) -> GainTag {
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
    pub fn factor(&self, mode: ReplayGain) -> f32 {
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
pub(super) fn gain_number(text: &str) -> Option<f32> {
    let text = text.trim();
    let text = text
        .strip_suffix("dB")
        .or_else(|| text.strip_suffix("db"))
        .unwrap_or(text)
        .trim();
    let number: f32 = text.strip_prefix('+').unwrap_or(text).parse().ok()?;
    number.is_finite().then_some(number)
}

/// The blocks of tags that come after the audio. What comes before it is
/// taken first, as the decoder takes it.
const TRAILING: [&str; 2] = ["apev2", "id3v1"];

/// What a tag is called, whichever container it is in: a Vorbis comment's
/// or an APE item's key, a `TXXX` frame's description, or the name of a
/// freeform MP4 atom.
fn name(tag: &Tag) -> String {
    let name = tag.sub.as_deref().unwrap_or(&tag.key).to_ascii_lowercase();
    let name = name.strip_prefix("----:").unwrap_or(&name);
    name.strip_prefix("com.apple.itunes:")
        .unwrap_or(name)
        .to_owned()
}

/// The ReplayGain tags among those a scan read: what the decoder finds in
/// the file itself.
pub fn of_tags(tags: &[Tag], opus: bool) -> GainTags {
    let mut blocks: Vec<(&str, GainTags)> = Vec::new();
    let mut r128 = GainTags::default();
    for tag in tags {
        let block = tag.block.as_deref().unwrap_or_default();
        if opus
            && block == "vorbis"
            && let Some(value) = tag.values.first()
        {
            r128.read_r128(&tag.key, value);
        }
        let at = blocks
            .iter()
            .position(|(name, _)| *name == block)
            .unwrap_or_else(|| {
                blocks.push((block, GainTags::default()));
                blocks.len() - 1
            });
        let Some((_, found)) = blocks.get_mut(at) else {
            continue;
        };
        let slot = match name(tag).as_str() {
            "replaygain_track_gain" => &mut found.track.gain_db,
            "replaygain_track_peak" => &mut found.track.peak,
            "replaygain_album_gain" => &mut found.album.gain_db,
            "replaygain_album_peak" => &mut found.album.peak,
            _ => continue,
        };
        *slot = slot.or_else(|| tag.values.first().and_then(|value| gain_number(value)));
    }
    blocks.sort_by_key(|(block, _)| TRAILING.contains(block));
    blocks
        .into_iter()
        .fold(GainTags::default(), |tags, (_, found)| tags.or(found))
        .or(r128)
}

impl GainTags {
    /// Opus gains are relative to the decoded samples (after OpusHead gain).
    /// Convert signed Q7.8 dB at -23 LUFS to ReplayGain's -18 LUFS.
    fn read_r128(&mut self, key: &str, value: &str) {
        let slot = if key.eq_ignore_ascii_case("R128_TRACK_GAIN") {
            &mut self.track.gain_db
        } else if key.eq_ignore_ascii_case("R128_ALBUM_GAIN") {
            &mut self.album.gain_db
        } else {
            return;
        };
        if value.len() <= 6
            && let Ok(q8) = value.parse::<i16>()
        {
            slot.get_or_insert(f32::from(q8) / 256.0 + 5.0);
        }
    }
}

/// The ReplayGain tags the reader found, in any block of metadata.
pub fn from_metadata(format: &mut dyn FormatReader) -> GainTags {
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
                            if opus && let RawValue::String(value) = &tag.raw.value {
                                r128.read_r128(&tag.raw.key, value);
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

/// Fixed fields used by the decoder and the scanner.
#[derive(Debug)]
pub struct OpusHead<'a> {
    pub channels: u8,
    pub pre_skip: u16,
    pub output_gain_q8: i16,
    pub mapping_family: u8,
    pub mapping: &'a [u8],
}

impl<'a> OpusHead<'a> {
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let (head, mapping) = bytes.strip_prefix(b"OpusHead")?.split_first_chunk::<11>()?;
        let [
            _,
            channels,
            skip_lo,
            skip_hi,
            _,
            _,
            _,
            _,
            lo,
            hi,
            mapping_family,
        ] = *head;
        Some(Self {
            channels,
            pre_skip: u16::from_le_bytes([skip_lo, skip_hi]),
            output_gain_q8: i16::from_le_bytes([lo, hi]),
            mapping_family,
            mapping,
        })
    }
}
