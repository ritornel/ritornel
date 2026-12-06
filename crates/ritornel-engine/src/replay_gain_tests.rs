#[cfg(feature = "transcode")]
use std::path::Path;
use std::sync::Arc;

#[cfg(feature = "transcode")]
use lofty::config::WriteOptions;
#[cfg(feature = "transcode")]
use lofty::prelude::{ItemKey, TagExt, TaggedFileExt};
#[cfg(feature = "transcode")]
use lofty::tag::{Tag as Written, TagType};

use crate::testing::{CountingEntropy, FixedClock, Scratch};
#[cfg(feature = "transcode")]
use crate::transcode::Pcm;
use crate::{Id, LibraryStore};
#[cfg(feature = "transcode")]
use ritornel_audio::gain::of_tags;
use ritornel_audio::gain::{GainTag, GainTags};

#[cfg(feature = "transcode")]
fn scanned(root: &Path, name: &str) -> GainTags {
    let payload = crate::media::read_file(root, name, 0, 0, Vec::new());
    assert!(payload.error.is_none(), "{name}: {:?}", payload.error);
    of_tags(
        &payload.tags,
        payload.audio.is_some_and(|audio| audio.codec == "opus"),
    )
}

#[cfg(feature = "transcode")]
fn decoded(path: &Path) -> GainTags {
    Pcm::open(path, None).unwrap().gain_tags()
}

/// Writes one gain and one peak for the track and for the album.
#[cfg(feature = "transcode")]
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

#[cfg(feature = "transcode")]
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

#[test]
fn a_library_at_schema_eleven_is_read_once_and_a_file_without_gain_is_not_one_unread() {
    let scratch = Scratch::new();
    let path = crate::testing::imported(scratch.path(), crate::testing::library_at_schema_eleven);
    let store = LibraryStore::open(
        &path,
        Id::from_bytes([0x01; 16]),
        Arc::new(FixedClock::at(1_794_790_000_000)),
        Arc::new(CountingEntropy::default()),
    )
    .unwrap();
    let (tagged, plain) = (Id::from_bytes([0x9b; 16]), Id::from_bytes([0x9c; 16]));
    // The two files of the first dump, and this one's two that are live.
    assert_eq!(store.replay_gain_unread().unwrap(), 4);
    assert_eq!(store.replay_gain(tagged, 2).unwrap(), None);

    // No file is there to open: it is read from what the scans stored.
    assert_eq!(store.read_replay_gain().unwrap(), 4);
    assert_eq!(store.replay_gain_unread().unwrap(), 0);
    assert_eq!(
        store.replay_gain(tagged, 2).unwrap(),
        Some(GainTags {
            track: GainTag {
                gain_db: Some(-7.5),
                peak: Some(0.5),
            },
            album: GainTag {
                gain_db: Some(-6.25),
                peak: Some(1.0),
            },
        })
    );
    // A revision that is not the file's current one is left.
    assert_eq!(store.replay_gain(tagged, 1).unwrap(), None);
    assert_eq!(
        store.replay_gain(plain, 1).unwrap(),
        Some(GainTags::default())
    );

    let revision = store.meta().unwrap().revision;
    assert_eq!(store.read_replay_gain().unwrap(), 0);
    assert_eq!(store.meta().unwrap().revision, revision);
}
