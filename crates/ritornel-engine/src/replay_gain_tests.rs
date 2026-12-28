use std::path::Path;

use lofty::config::WriteOptions;
use lofty::prelude::{ItemKey, TagExt, TaggedFileExt};
use lofty::tag::{Tag as Written, TagType};

use crate::testing::Scratch;
use crate::transcode::Pcm;
use ritornel_audio::gain::of_tags;
use ritornel_audio::gain::{GainTag, GainTags};

fn scanned(root: &Path, name: &str) -> GainTags {
    let payload = crate::media::read_file(root, name, 0, 0, Vec::new());
    assert!(payload.error.is_none(), "{name}: {:?}", payload.error);
    of_tags(
        &payload.tags,
        payload.audio.is_some_and(|audio| audio.codec == "opus"),
    )
}

fn decoded(path: &Path) -> GainTags {
    Pcm::open(path, None).unwrap().gain_tags()
}

/// Writes one gain and one peak for the track and for the album.
fn tag(path: &Path, kind: TagType, album_gain: &str) {
    let mut tag = lofty::read_from_path(path)
        .unwrap()
        .tag(kind)
        .cloned()
        .unwrap_or_else(|| Written::new(kind));
    for (key, value) in [
        (ItemKey::ReplayGainTrackGain, "-8.25 dB"),
        (ItemKey::ReplayGainTrackPeak, "0.75"),
        (ItemKey::ReplayGainAlbumGain, album_gain),
        (ItemKey::ReplayGainAlbumPeak, "1.0"),
    ] {
        tag.insert_text(key, value.to_owned());
    }
    tag.save_to_path(path, WriteOptions::default()).unwrap();
}

#[test]
fn what_a_scan_kept_says_what_the_decoder_reads_in_every_format() {
    let fixtures = crate::media_fixtures::fixtures();
    for name in ["a.flac", "a.mp3", "a.wav", "rg.flac", "rg.mp3", "gain.opus"] {
        assert_eq!(
            scanned(&fixtures, name),
            decoded(&fixtures.join(name)),
            "{name}"
        );
    }
    assert_eq!(scanned(&fixtures, "a.flac"), GainTags::default());
    assert!(scanned(&fixtures, "rg.flac").track.gain_db.is_some());

    let scratch = Scratch::new();
    let root = scratch.path();
    for (name, kinds) in [
        ("a.flac", &[TagType::VorbisComments][..]),
        ("a.ogg", &[TagType::VorbisComments]),
        ("a.mp3", &[TagType::Id3v2]),
        ("a.m4a", &[TagType::Mp4Ilst]),
        ("a.alac.m4a", &[TagType::Mp4Ilst]),
        // A tag before the audio wins over one after it, whichever the
        // reader comes to first.
        ("a.mp3", &[TagType::Ape]),
        ("a.mp3", &[TagType::Ape, TagType::Id3v2]),
    ] {
        let path = root.join(name);
        std::fs::copy(fixtures.join(name), &path).unwrap();
        for (at, kind) in kinds.iter().enumerate() {
            tag(&path, *kind, &format!("-{at}.5 dB"));
        }
        let found = scanned(root, name);
        assert_eq!(found, decoded(&path), "{name} {kinds:?}");
        let last = kinds.len() - 1;
        assert_eq!(
            found,
            GainTags {
                track: GainTag {
                    gain_db: Some(-8.25),
                    peak: Some(0.75),
                },
                album: GainTag {
                    gain_db: Some(-(last as f32) - 0.5),
                    peak: Some(1.0),
                },
            },
            "{name} {kinds:?}"
        );
    }
}
