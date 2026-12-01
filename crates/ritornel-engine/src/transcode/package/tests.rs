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
    picture_in(color, image::ImageFormat::Png)
}

fn picture_in(color: u8, format: image::ImageFormat) -> Vec<u8> {
    encoded(20, 10, color, format)
}

fn encoded(width: u32, height: u32, color: u8, format: image::ImageFormat) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(width, height, image::Rgb([color, 10, 90]));
    let mut image = io::Cursor::new(Vec::new());
    img.write_to(&mut image, format).unwrap();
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
fn a_recognizable_flac_with_a_truncated_metadata_block_fails_only_its_master() {
    let dir = tempfile::tempdir().unwrap();
    let master = dir.path().join("broken.flac");
    std::fs::write(&master, b"fLaC\x80\x00\x00\x22").unwrap();
    let error = Package {
        tags: &tags(),
        artwork: None,
        id3v1: false,
        minimal_id3: false,
    }
    .write(
        source(Codec::Flac, &master),
        &dir.path().join("copy.flac"),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    assert!(error.to_string().contains("failed to write"), "{error}");
}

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
            minimal_id3: false,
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

        let removed = Package {
            tags: &Tags::default(),
            artwork: None,
            id3v1: false,
            minimal_id3: false,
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
#[cfg(feature = "extra-image-formats")]
fn a_cover_of_any_format_read_is_embedded_as_a_jpeg() {
    let dir = tempfile::tempdir().unwrap();
    for format in [
        image::ImageFormat::Gif,
        image::ImageFormat::WebP,
        image::ImageFormat::Bmp,
    ] {
        let cover = picture_in(221, format);
        for codec in ALL {
            let path = dir.path().join(format!("{format:?}.{}", codec.extension()));
            Package {
                tags: &tags(),
                artwork: Some(Artwork {
                    bytes: &cover,
                    max_side: 10,
                }),
                id3v1: false,
                minimal_id3: false,
            }
            .write(
                source(codec, &fixture(codec)),
                &path,
                &AtomicBool::new(false),
            )
            .unwrap();
            let parsed = lofty::read_from_path(&path).unwrap();
            let [embedded] = parsed.primary_tag().unwrap().pictures() else {
                panic!("{format:?} {codec:?}: not one picture");
            };
            assert_eq!(embedded.mime_type(), Some(&MimeType::Jpeg));
            let jpeg =
                image::load_from_memory_with_format(embedded.data(), image::ImageFormat::Jpeg)
                    .unwrap();
            assert_eq!(jpeg.dimensions(), (10, 5), "{format:?} {codec:?}");
        }
    }
}

#[test]
fn a_cover_that_cannot_be_decoded_is_left_out_of_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let whole = picture(9);
    let too_wide = encoded(8_193, 1, 9, image::ImageFormat::Png);
    let too_tall = encoded(1, 8_193, 9, image::ImageFormat::Png);
    let tags = tags();
    for codec in ALL {
        let master = fixture(codec);
        let copy = |name: &str, bytes: Option<&[u8]>| {
            let path = dir.path().join(format!("{name}.{}", codec.extension()));
            Package {
                tags: &tags,
                artwork: bytes.map(|bytes| Artwork {
                    bytes,
                    max_side: 10,
                }),
                id3v1: codec == Codec::Mp3,
                minimal_id3: false,
            }
            .write(source(codec, &master), &path, &AtomicBool::new(false))
            .unwrap();
            assert_eq!(audio_hash(&path), audio_hash(&master));
            std::fs::read(path).unwrap()
        };
        let without = copy("without", None);
        assert_ne!(copy("whole", Some(&whole)), without, "{codec:?}");
        for (name, bytes) in [
            ("empty", &b""[..]),
            ("not-a-picture", b"invalid"),
            ("cut-short", &whole[..whole.len() / 2]),
            ("too-wide", &too_wide),
            ("too-tall", &too_tall),
        ] {
            // The same copy as one that was given no cover, byte for byte.
            assert!(copy(name, Some(bytes)) == without, "{codec:?} {name}");
        }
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
                    minimal_id3: false,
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
fn mp3_writes_text_frames_before_a_latin1_apic_frame() {
    let dir = tempfile::tempdir().unwrap();
    let (cover, tags) = (picture(9), tags());
    let path = dir.path().join("ordered.mp3");
    Package {
        tags: &tags,
        artwork: Some(Artwork {
            bytes: &cover,
            max_side: 10,
        }),
        id3v1: false,
        minimal_id3: false,
    }
    .write(
        source(Codec::Mp3, &fixture(Codec::Mp3)),
        &path,
        &AtomicBool::new(false),
    )
    .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[..6], b"ID3\x03\x00\x00");
    let tag_len = ((usize::from(bytes[6]) & 0x7f) << 21)
        | ((usize::from(bytes[7]) & 0x7f) << 14)
        | ((usize::from(bytes[8]) & 0x7f) << 7)
        | (usize::from(bytes[9]) & 0x7f);
    let end = 10 + tag_len;
    let mut at = 10;
    let mut ids = Vec::new();
    let mut apic = None;
    while at + 10 <= end && bytes[at] != 0 {
        let id = std::str::from_utf8(&bytes[at..at + 4]).unwrap().to_owned();
        let len = u32::from_be_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        assert_eq!(&bytes[at + 8..at + 10], &[0, 0], "{id}");
        let payload = &bytes[at + 10..at + 10 + len];
        if id == "APIC" {
            apic = Some(payload);
        }
        ids.push(id);
        at += 10 + len;
    }
    assert_eq!(ids.last().map(String::as_str), Some("APIC"), "{ids:?}");
    for text in [
        "TALB", "TIT2", "TPE1", "TPE2", "TPOS", "TRCK", "TXXX", "TYER",
    ] {
        assert!(ids.iter().any(|id| id == text), "missing {text} in {ids:?}");
    }
    let apic = apic.expect("APIC frame");
    // Latin-1 (0x00), MIME "image/jpeg\0", front cover (0x03), empty Latin-1
    // description (0x00), then the JPEG SOI marker (0xFF 0xD8).
    assert!(
        apic.starts_with(b"\x00image/jpeg\x00\x03\x00\xff\xd8"),
        "unexpected APIC prefix: {:02x?}",
        &apic[..apic.len().min(24)]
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
fn two_projections_say_what_changed_and_the_most_of_it() {
    let asset = |of: &[u8]| AudioAsset {
        scheme: 1,
        hash: blake3::hash(of),
    };
    let art = Some((blake3::hash(b"art"), 500));
    let (flac, mp3) = (
        Sent::AsIs(Codec::Flac),
        Sent::Encoded(crate::transcode::tests::mp3()),
    );
    let key =
        |asset, sent, tags: &Tags, art| projection_key(asset, sent, tags, art, false).unwrap();
    let old = key(asset(b"audio"), flac, &tags(), art);
    let retitled = Tags {
        title: Some("Another".into()),
        ..tags()
    };
    let mut quieter = tags();
    quieter.replay_gain.track.gain_db = Some(-1.0);
    for (new, changed, same_audio) in [
        (key(asset(b"audio"), flac, &tags(), art), None, true),
        (
            key(asset(b"other"), mp3, &retitled, None),
            Some(Changed::Audio),
            false,
        ),
        (
            key(asset(b"audio"), mp3, &retitled, None),
            Some(Changed::Format),
            false,
        ),
        (
            key(asset(b"audio"), flac, &retitled, None),
            Some(Changed::Tags),
            true,
        ),
        (
            key(asset(b"audio"), flac, &quieter, art),
            Some(Changed::Tags),
            true,
        ),
        (
            key(asset(b"audio"), flac, &tags(), None),
            Some(Changed::Cover),
            true,
        ),
    ] {
        assert_eq!(new.changed_since(&old), changed);
        assert_eq!(new.same_audio(&old), same_audio);
        assert_eq!(ProjectionKey::from_bytes(*new.as_bytes()), new);
    }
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
            minimal_id3: false,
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

#[test]
fn projection_key_without_metadata_preserves_audio_and_triggers_tag_update() {
    let key = projection_key(
        AudioAsset {
            scheme: 1,
            hash: blake3::hash(b"audio"),
        },
        Sent::AsIs(Codec::Mp3),
        &tags(),
        Some((blake3::hash(b"cover"), 500)),
        false,
    )
    .unwrap();
    let unasserted = key.without_metadata();
    assert_eq!(&unasserted.as_bytes()[..16], &key.as_bytes()[..16]);
    assert_eq!(&unasserted.as_bytes()[16..], &[0; 16]);
    assert!(key.same_audio(&unasserted));
    assert_eq!(key.changed_since(&unasserted), Some(Changed::Tags));
    assert_eq!(unasserted.without_metadata(), unasserted);
}

#[test]
fn minimal_id3_writes_only_ritornel_id_and_rejects_incompatible_options() {
    let dir = tempfile::tempdir().unwrap();
    let master = fixture(Codec::Mp3);
    let tags = tags();
    let path = dir.path().join("minimal.mp3");
    Package {
        tags: &tags,
        artwork: None,
        id3v1: false,
        minimal_id3: true,
    }
    .write(source(Codec::Mp3, &master), &path, &AtomicBool::new(false))
    .unwrap();

    assert_eq!(audio_hash(&path), audio_hash(&master));
    let mut file = File::open(&path).unwrap();
    let read = MpegFile::read_from(&mut file, Default::default()).unwrap();
    assert!(read.id3v1().is_none());
    assert!(read.ape().is_none());
    let tag = read.id3v2().unwrap();
    assert_eq!(tag.original_version(), Id3v2Version::V3);
    let frames: Vec<_> = tag.into_iter().collect();
    assert_eq!(frames.len(), 1);
    match &frames[0] {
        Frame::UserText(text) => {
            assert_eq!(text.description, RITORNEL_ID);
            assert_eq!(text.content, format!("1/{}/{}/{}", id(1), id(2), id(3)));
        }
        other => panic!("expected only TXXX:RITORNEL_ID, got {other:?}"),
    }

    // Incompatible combinations are refused cleanly.
    let cover = picture(5);
    for (codec, artwork, id3v1) in [
        (Codec::Flac, None, false),
        (Codec::Opus, None, false),
        (Codec::Mp3, None, true),
        (
            Codec::Mp3,
            Some(Artwork {
                bytes: &cover,
                max_side: 10,
            }),
            false,
        ),
    ] {
        let bad = dir.path().join("bad");
        assert!(
            Package {
                tags: &tags,
                artwork,
                id3v1,
                minimal_id3: true,
            }
            .write(
                source(codec, &fixture(codec)),
                &bad,
                &AtomicBool::new(false),
            )
            .is_err()
        );
        assert!(!bad.exists());
    }

    // Standalone cover JPEG encoding matches embedded scaling.
    let jpeg = encode_cover_jpeg(&cover, 10).unwrap();
    assert!(jpeg.starts_with(&[0xff, 0xd8]));
    assert_eq!(
        image::load_from_memory(&jpeg).unwrap().dimensions(),
        (10, 5)
    );
    assert!(encode_cover_jpeg(&cover, 0).is_err());
}
