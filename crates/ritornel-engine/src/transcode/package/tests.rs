use super::*;
use image::GenericImageView;
use lofty::file::TaggedFileExt;
use lofty::id3::v2::Id3v2Version;
use lofty::mpeg::MpegFile;
use lofty::prelude::AudioFile;
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

fn fixture(codec: Codec) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/audio")
        .join(format!("a.{}", codec.extension()))
}

fn audio_hash(path: &Path) -> String {
    let payload = crate::media::read_file(
        path.parent().unwrap(),
        path.file_name().unwrap().to_str().unwrap(),
        path.metadata().unwrap().len(),
        0,
        vec![],
    );
    assert!(payload.error.is_none(), "{:?}", payload.error);
    payload.audio.unwrap().hash
}

fn picture(color: u8) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(20, 10, image::Rgb([color, 10, 90]));
    let mut image = io::Cursor::new(Vec::new());
    img.write_to(&mut image, image::ImageFormat::Png).unwrap();
    image.into_inner()
}

fn id(n: u8) -> Id {
    Id::from_bytes([n; 16])
}

fn tags() -> Tags {
    Tags {
        title: Some("Cloud Orchard 雪".into()),
        artist: Some("Invented Trio".into()),
        album: Some("Winter Branches".into()),
        track: Some(9),
        album_artist: Some("Winter Trio".into()),
        disc: Some(2),
        year: Some(2024),
        genre: Some("Folk".into()),
        replay_gain: GainTags {
            track: GainTag {
                gain_db: Some(-7.25),
                peak: Some(0.5),
            },
            album: GainTag {
                gain_db: Some(1.5),
                peak: Some(0.987_654_3),
            },
        },
        id: Some(RitornelId {
            library: id(1),
            source_item: id(2),
            appearance: id(3),
        }),
    }
}

fn source(codec: Codec, path: &Path) -> PackageSource<'_> {
    PackageSource::Master {
        asset: AudioAsset {
            scheme: 1,
            hash: blake3::hash(b"audio"),
        },
        path,
        facts: FileFacts::of(&path.metadata().unwrap()),
        codec,
    }
}

const ALL: [Codec; 3] = [Codec::Flac, Codec::Mp3, Codec::Opus];

#[test]
fn all_three_formats_round_trip_projected_tags_and_baseline_front_cover() {
    let dir = tempfile::tempdir().unwrap();
    let cover = picture(221);
    let tags = tags();
    let not = AtomicBool::new(false);
    for codec in ALL {
        let master = fixture(codec);
        let hash = blake3::hash(&std::fs::read(&master).unwrap());
        let package = Package {
            tags: &tags,
            artwork: Some(Artwork {
                bytes: &cover,
                max_side: 10,
            }),
            id3v1: codec == Codec::Mp3,
        };
        let path = dir.path().join(format!("copy.{}", codec.extension()));
        package.write(source(codec, &master), &path, &not).unwrap();
        let parsed = lofty::read_from_path(&path).unwrap();
        let tag = parsed.primary_tag().unwrap();
        assert_eq!(tag.title().as_deref(), Some("Cloud Orchard 雪"));
        assert_eq!(tag.artist().as_deref(), Some("Invented Trio"));
        assert_eq!(tag.album().as_deref(), Some("Winter Branches"));
        assert_eq!((tag.track(), tag.disk()), (Some(9), Some(2)));
        assert_eq!(tag.genre().as_deref(), Some("Folk"));
        for (key, value) in [
            (ItemKey::AlbumArtist, "Winter Trio"),
            (ItemKey::RecordingDate, "2024"),
            (ItemKey::ReplayGainTrackGain, "-7.25 dB"),
            (ItemKey::ReplayGainTrackPeak, "0.500000"),
            (ItemKey::ReplayGainAlbumGain, "1.50 dB"),
            (ItemKey::ReplayGainAlbumPeak, "0.987654"),
        ] {
            assert_eq!(tag.get_string(key), Some(value), "{codec:?} {key:?}");
        }
        assert_eq!(tag.pictures().len(), 1);
        let data = tag.pictures()[0].data();
        // Baseline, and not progressive.
        assert!(data.starts_with(&[0xff, 0xd8]));
        assert!(data.windows(2).any(|m| m == [0xff, 0xc0]));
        assert!(!data.windows(2).any(|m| m == [0xff, 0xc2]));
        assert_eq!(image::load_from_memory(data).unwrap().dimensions(), (10, 5));
        if codec == Codec::Mp3 {
            assert_eq!(
                parsed.tag(TagType::Id3v1).unwrap().title().as_deref(),
                Some("Cloud Orchard ?")
            );
            assert!(parsed.tag(TagType::Ape).is_none());
        }
        // The scan reads back what was written, and Ritornel's own tag with
        // it.
        let read = crate::media::read_file(
            dir.path(),
            path.file_name().unwrap().to_str().unwrap(),
            0,
            0,
            vec![],
        );
        let ours: Vec<_> = read
            .tags
            .iter()
            .filter(|tag| tag.key == RITORNEL_ID || tag.sub.as_deref() == Some(RITORNEL_ID))
            .flat_map(|tag| tag.values.clone())
            .collect();
        assert_eq!(
            ours,
            [format!("1/{}/{}/{}", id(1), id(2), id(3))],
            "{codec:?}"
        );
        assert_eq!(audio_hash(&path), audio_hash(&master));
        assert_eq!(hash, blake3::hash(&std::fs::read(&master).unwrap()));

        let bad_art = Package {
            artwork: Some(Artwork {
                bytes: b"invalid",
                max_side: 10,
            }),
            ..package
        };
        let failed = dir.path().join("failed");
        assert!(
            bad_art
                .write(source(codec, &master), &failed, &not)
                .is_err()
        );
        std::fs::remove_file(failed).unwrap();
        let removed = Package {
            tags: &Tags::default(),
            artwork: None,
            id3v1: false,
        };
        let bare = dir.path().join(format!("bare.{}", codec.extension()));
        removed.write(source(codec, &master), &bare, &not).unwrap();
        let parsed = lofty::read_from_path(&bare).unwrap();
        assert!(parsed.tags().iter().all(|t| {
            t.title().is_none()
                && t.pictures().is_empty()
                && t.get_string(ItemKey::ReplayGainTrackGain).is_none()
        }));
    }
}

#[test]
fn a_copy_is_the_same_bytes_every_time_it_is_made() {
    let dir = tempfile::tempdir().unwrap();
    let (cover, tags) = (picture(9), tags());
    for codec in ALL {
        let master = fixture(codec);
        // A hash map's order is made afresh in each map, so this many would
        // not agree by chance.
        let made: HashSet<_> = (0..24)
            .map(|n| {
                let path = dir.path().join(format!("{n}.{}", codec.extension()));
                Package {
                    tags: &tags,
                    artwork: Some(Artwork {
                        bytes: &cover,
                        max_side: 10,
                    }),
                    id3v1: codec == Codec::Mp3,
                }
                .write(source(codec, &master), &path, &AtomicBool::new(false))
                .unwrap();
                blake3::hash(&std::fs::read(path).unwrap())
            })
            .collect();
        assert_eq!(made.len(), 1, "{codec:?}");
    }
    let mut file = File::open(dir.path().join("0.mp3")).unwrap();
    let read = MpegFile::read_from(&mut file, Default::default()).unwrap();
    let tag = read.id3v2().unwrap();
    assert_eq!(tag.original_version(), Id3v2Version::V3);
    let named: Vec<_> = tag
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::UserText(text) => Some(text.description.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(
        named,
        [
            "REPLAYGAIN_ALBUM_GAIN",
            "REPLAYGAIN_ALBUM_PEAK",
            "REPLAYGAIN_TRACK_GAIN",
            "REPLAYGAIN_TRACK_PEAK",
            "RITORNEL_ID",
        ]
    );
}

#[test]
fn a_projection_follows_what_is_sent_and_neither_the_encoder_nor_the_hint() {
    let asset = AudioAsset {
        scheme: 1,
        hash: blake3::hash(b"audio"),
    };
    let art = Some((blake3::hash(b"art"), 500));
    let mp3 = Sent::Encoded(crate::transcode::tests::mp3());
    let key =
        |sent, tags: &Tags, art, id3v1| projection_key(asset, sent, tags, art, id3v1).unwrap();
    let first = key(mp3, &tags(), art, false);
    let other_hint = Tags { id: None, ..tags() };
    assert_eq!(first, key(mp3, &other_hint, art, false));
    let retitled = Tags {
        title: Some("Another".into()),
        ..tags()
    };
    let mut quieter = tags();
    quieter.replay_gain.album.peak = Some(0.25);
    let changed = HashSet::from([
        first,
        key(mp3, &retitled, art, false),
        key(mp3, &quieter, art, false),
        key(mp3, &tags(), None, false),
        key(mp3, &tags(), Some((blake3::hash(b"art"), 300)), false),
        key(mp3, &tags(), art, true),
        key(Sent::AsIs(Codec::Flac), &tags(), art, false),
        key(
            Sent::Encoded(crate::transcode::tests::opus()),
            &tags(),
            art,
            false,
        ),
    ]);
    assert_eq!(changed.len(), 8);
}

#[test]
fn what_a_format_cannot_carry_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cover = picture(1);
    for (codec, id3v1, max_side) in [(Codec::Flac, true, 10), (Codec::Mp3, false, 0)] {
        let master = fixture(codec);
        let package = Package {
            tags: &Tags::default(),
            artwork: Some(Artwork {
                bytes: &cover,
                max_side,
            }),
            id3v1,
        };
        let path = dir.path().join("refused");
        assert!(
            package
                .write(source(codec, &master), &path, &AtomicBool::new(false))
                .is_err()
        );
        assert!(!path.exists());
    }
}
