use std::io::Cursor;
use std::path::Path;

use super::*;
use crate::gain::{GainTag, gain_number, of_tags};

#[test]
fn system_io_errors_mean_unavailable() {
    let gone = std::io::Error::from_raw_os_error(6);
    assert_eq!(io_kind(&gone), UNAVAILABLE);
    assert_eq!(io_kind(&std::io::Error::from_raw_os_error(5)), UNAVAILABLE);
    let missing = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
    assert_eq!(io_kind(&missing), UNAVAILABLE);
    let short = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "end of stream");
    assert_eq!(io_kind(&short), "io");
    assert_eq!(read_error(&Symphonia::IoError(gone)).kind, UNAVAILABLE);
    assert_eq!(read_error(&Symphonia::IoError(short)).kind, "io");
}

fn fixture(name: &str) -> Box<dyn FormatReader> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/audio")
        .join(name);
    probe(Box::new(std::fs::File::open(path).unwrap()), &Hint::new()).unwrap()
}

#[test]
fn container_tags_keep_their_original_names_and_values() {
    for (file, key, value) in [
        ("a.flac", "X_INVENTED", "not understood, and kept"),
        ("a.ogg", "title", "Paper Kites"),
        ("a.opus", "title", "Paper Kites"),
        (
            "a.musicbrainz.m4a",
            "com.apple.iTunes:MusicBrainz Track Id",
            "11111111-2222-4333-8444-555555555555",
        ),
    ] {
        let (tags, _) = metadata(fixture(file).as_mut());
        assert!(
            tags.iter()
                .any(|tag| tag.key == key && tag.values == [value]),
            "{file}: {tags:?}"
        );
    }
}

fn syncsafe(n: usize) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| ((n >> shift) & 127) as u8)
}

fn id3_frames(version: u8, frames: &[(&str, &[u8])]) -> Vec<Tag> {
    let mut body = Vec::new();
    for (key, value) in frames {
        body.extend(key.as_bytes());
        if version == 2 {
            body.extend(&(value.len() as u32).to_be_bytes()[1..]);
        } else {
            body.extend(syncsafe(value.len()));
            body.extend([0, 0]);
        }
        body.extend_from_slice(value);
    }
    id3_tags(version, &body)
}

fn id3_tags(version: u8, body: &[u8]) -> Vec<Tag> {
    let mut bytes = b"ID3".to_vec();
    bytes.extend([version, 0, 0]);
    bytes.extend(syncsafe(body.len()));
    bytes.extend_from_slice(body);
    bytes.extend(include_bytes!("../../../fixtures/audio/a.flac"));
    let mut format = probe(Box::new(Cursor::new(bytes)), &Hint::new()).unwrap();
    metadata(format.as_mut())
        .0
        .into_iter()
        .filter(|tag| tag.block.as_deref() == Some("id3v2"))
        .collect()
}

#[test]
fn a_split_frame_is_stored_once_and_the_original_order_is_preserved() {
    let people = b"\x03producer\0Dawn\0engineer\0Ash";
    let tags = id3_frames(
        4,
        &[
            ("TIPL", people),
            ("IPLS", people),
            ("TRCK", b"\x032/9"),
            ("TRCK", b"\x033/9"),
            ("TPOS", b"\x031/2"),
            ("TRCK", b"\x032/9"),
            ("TCOM", b"\x03A"),
            ("TCOM", b"\x03A"),
        ],
    );
    assert_eq!(
        tags.iter().map(|tag| tag.key.as_str()).collect::<Vec<_>>(),
        [
            "TIPL", "IPLS", "TRCK", "TRCK", "TPOS", "TRCK", "TCOM", "TCOM"
        ]
    );
    for tag in &tags[..2] {
        assert_eq!(tag.values, ["producer", "Dawn", "engineer", "Ash"]);
    }
    assert_eq!(tags[2].values, ["2/9"]);
    assert_eq!(tags[3].values, ["3/9"]);
    assert_eq!(tags[4].values, ["1/2"]);
    assert_eq!(tags[5], tags[2]);
}

#[test]
fn distinct_identical_frames_survive_even_when_each_frame_splits() {
    let tags = id3_frames(
        4,
        &[
            ("MVIN", b"\x032/4"),
            ("TRCK", b"\x032/9"),
            ("TRCK", b"\x032/9"),
        ],
    );
    assert_eq!(
        tags,
        [
            written("id3v2", "MVIN", "2/4"),
            written("id3v2", "TRCK", "2/9"),
            written("id3v2", "TRCK", "2/9")
        ]
    );
}

#[test]
fn a_grouped_track_number_keeps_one_value_and_its_group_id() {
    // ID3v2.4 grouping flag (0x40), group ID (0x81), then the UTF-8 text.
    let tags = id3_tags(4, b"TRCK\0\0\0\x05\0\x40\x81\x032/9");
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].values, ["2/9"]);
    assert_eq!(tags[0].sub.as_deref(), Some("129"));
}

#[test]
fn legacy_id3_frames_keep_their_raw_ids_and_values() {
    let tags = id3_frames(
        2,
        &[
            ("TRK", b"\x002/9"),
            ("TPA", b"\x001/2"),
            ("IPL", b"\x00producer\0Dawn\0engineer\0Ash"),
        ],
    );
    assert_eq!(
        tags.iter().map(|tag| tag.key.as_str()).collect::<Vec<_>>(),
        ["TRK", "TPA", "IPL"]
    );
    assert_eq!(tags[0].values, ["2/9"]);
    assert_eq!(tags[1].values, ["1/2"]);
    assert_eq!(tags[2].values, ["producer", "Dawn", "engineer", "Ash"]);
}

#[test]
fn vorbis_comment_track_and_disc_pairs_stay_verbatim() {
    let (tags, _) = metadata(fixture("a.flac").as_mut());
    for (key, expected) in [("TRACKNUMBER", "2/9"), ("DISCNUMBER", "1/1")] {
        let mut matching = tags.iter().filter(|tag| tag.key == key);
        assert_eq!(matching.next().unwrap().values, [expected]);
        assert_eq!(matching.next(), None);
    }
}

#[test]
fn ape_track_pairs_stay_verbatim() {
    let mut bytes = include_bytes!("../../../fixtures/audio/a.flac").to_vec();
    // One text item followed by its 32-byte APEv2 footer.
    let item = b"\x04\0\0\0\0\0\0\0Track\x003/12";
    let size = item.len() as u32 + 32;
    bytes.extend(item);
    bytes.extend(b"APETAGEX");
    for word in [2000_u32, size, 1, 0x40000000, 0, 0] {
        bytes.extend(word.to_le_bytes());
    }
    let mut format = probe(Box::new(Cursor::new(bytes)), &Hint::new()).unwrap();
    let tags: Vec<_> = metadata(format.as_mut())
        .0
        .into_iter()
        .filter(|tag| tag.key == "Track")
        .collect();
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].values, ["3/12"]);
}

#[test]
fn an_mp4_track_number_equal_to_the_total_keeps_both_fields() {
    let mut bytes = include_bytes!("../../../fixtures/audio/a.m4a").to_vec();
    let trkn = bytes.windows(4).position(|w| w == b"trkn").unwrap();
    assert_eq!(&bytes[trkn + 8..trkn + 12], b"data");
    // In this atom the data payload holds a reserved u16, number, total, then padding.
    bytes[trkn + 22..trkn + 26].copy_from_slice(&[0, 12, 0, 12]);
    let mut format = probe(Box::new(Cursor::new(bytes)), &Hint::new()).unwrap();
    let tags: Vec<_> = metadata(format.as_mut())
        .0
        .into_iter()
        .filter(|tag| tag.key == "trkn")
        .collect();
    assert_eq!(tags.len(), 2);
    for tag in tags {
        assert_eq!(tag.values, ["12"]);
    }
}

#[test]
fn mp4_track_number_of_0_keeps_its_total_apart() {
    let mut bytes = include_bytes!("../../../fixtures/audio/a.m4a").to_vec();
    let trkn = bytes.windows(4).position(|w| w == b"trkn").unwrap();
    bytes[trkn + 22..trkn + 26].copy_from_slice(&[0, 0, 0, 12]);
    let mut format = probe(Box::new(Cursor::new(bytes)), &Hint::new()).unwrap();
    let mut tags = metadata(format.as_mut()).0;
    tags.retain(|tag| tag.key == "trkn");
    let values: Vec<_> = tags.into_iter().flat_map(|tag| tag.values).collect();
    assert_eq!(values, ["0/12"]);
}

#[test]
fn credits_dates_work_and_lyrics_survive_id3_reading() {
    let keys = [
        "TCOM", "TEXT", "TPE3", "TPE4", "TPUB", "TDOR", "TDRC", "TDRL", "TSRC", "TSST", "GRP1",
        "MVIN", "MVNM", "TSOC", "TMOO",
    ];
    let mut frames = keys.map(|key| (key, &b"\x03MiXed case"[..])).to_vec();
    frames.extend([
        ("TMCL", &b"\x03cello\0River"[..]),
        ("USLT", &b"\x03engNotes\0First line\nSecond"[..]),
    ]);
    let tags = id3_frames(4, &frames);
    assert_eq!(tags.len(), frames.len());
    for (tag, key) in tags.iter().zip(keys) {
        assert_eq!(tag.key, key);
        assert_eq!(tag.values, ["MiXed case"]);
    }
    assert_eq!(tags[15].key, "TMCL");
    assert_eq!(tags[15].values, ["cello", "River"]);
    assert_eq!(tags[16].key, "USLT");
    assert_eq!(tags[16].sub.as_deref(), Some("eng:Notes"));
    assert_eq!(tags[16].values, ["First line\nSecond"]);
}

#[test]
fn binary_lyrics_over_256_bytes_only_keep_the_length() {
    let tags = id3_frames(4, &[("SYLT", &[0xab; 256]), ("SYLT", &[0xab; 257])]);
    assert_eq!(tags.len(), 2);
    assert_eq!(tags[0].values, ["ab".repeat(256)]);
    assert_eq!(tags[0].binary_len, Some(256));
    assert!(tags[1].values.is_empty());
    assert_eq!(tags[1].binary_len, Some(257));
}

#[test]
fn opus_gain_comments_are_relative_to_the_applied_header_gain() {
    let mut format = fixture("gain.opus");
    let (mut tags, _) = metadata(format.as_mut());
    let (audio, error) = read_packets(format.as_mut()).unwrap();
    assert!(error.is_none());
    assert_eq!(audio.opus_output_gain_q8, Some(-1536));
    let gain = gain::of_tags(&tags, true);
    assert_eq!(gain.track.gain_db, Some(-3.0));
    assert_eq!(gain.album.gain_db, Some(-4.0));
    let mut track = tags
        .iter()
        .find(|tag| tag.key.eq_ignore_ascii_case("R128_ALBUM_GAIN"))
        .unwrap()
        .clone();
    track.key = "r128_track_GAIN".into();
    track.values = vec!["-2688".into()];
    tags.insert(0, track.clone());
    assert_eq!(gain::of_tags(&tags, true), gain);
    assert_eq!(
        gain::of_tags(std::slice::from_ref(&track), true)
            .track
            .gain_db,
        Some(-5.5)
    );
    assert_eq!(gain::of_tags(&[track], false), gain::GainTags::default());
    assert_eq!(
        read_packets(fixture("a.opus").as_mut())
            .unwrap()
            .0
            .opus_output_gain_q8,
        Some(0)
    );
    assert_eq!(
        read_packets(fixture("a.flac").as_mut())
            .unwrap()
            .0
            .opus_output_gain_q8,
        None
    );
}

fn written(block: &str, key: &str, value: &str) -> Tag {
    Tag {
        key: key.to_owned(),
        block: Some(block.to_owned()),
        sub: None,
        values: vec![value.to_owned()],
        binary_len: None,
    }
}

#[test]
fn matroska_song_and_album_gains_survive_playback_and_scan() {
    // Eight silent PCM samples, with a SONG target on the audio track and
    // an ALBUM target on the segment.
    let bytes = include_bytes!("../tests/fixtures/replaygain.mka").as_slice();
    let open = || probe(Box::new(Cursor::new(bytes)), &Hint::new()).unwrap();
    let expected = gain::GainTags {
        track: GainTag {
            gain_db: Some(-3.0),
            peak: Some(0.75),
        },
        album: GainTag {
            gain_db: Some(-6.0),
            peak: Some(0.875),
        },
    };
    assert_eq!(gain::from_metadata(open().as_mut()), expected);
    let (tags, _) = metadata(open().as_mut());
    assert_eq!(of_tags(&tags, false), expected);
}

#[test]
fn matroska_track_targets_are_scoped_to_the_container() {
    for (block, expected) in [
        (
            "mkv",
            GainTag {
                gain_db: Some(-4.5),
                peak: Some(0.5),
            },
        ),
        ("vorbis", GainTag::default()),
    ] {
        let tags = [
            written(block, "TRACK@REPLAYGAIN_GAIN", "-4.5 dB"),
            written(block, "TRACK@REPLAYGAIN_PEAK", "0.5"),
        ];
        assert_eq!(of_tags(&tags, false).track, expected);
    }
}

#[test]
fn a_peak_with_no_gain_is_kept_and_never_paired_with_another_blocks_gain() {
    let peak = written("id3v2", "REPLAYGAIN_TRACK_PEAK", "0.75");
    // A later block that says nothing of it takes nothing away.
    for other in ["id3v1", "apev2"] {
        let alone = of_tags(&[peak.clone(), written(other, "GENRE", "Folk")], false);
        assert_eq!(
            alone.track,
            GainTag {
                gain_db: None,
                peak: Some(0.75),
            }
        );
    }
    // A block with a gain is taken whole, its peak or its lack of one.
    let gain = written("apev2", "REPLAYGAIN_TRACK_GAIN", "-3 dB");
    for tags in [[peak.clone(), gain.clone()], [gain, peak]] {
        assert_eq!(
            of_tags(&tags, false).track,
            GainTag {
                gain_db: Some(-3.0),
                peak: None,
            }
        );
    }
}

#[test]
fn what_is_no_number_does_not_stand_in_the_way_of_one_that_is() {
    for corrupt in ["NaN", "inf", "-inf dB", "1e39", "loud"] {
        assert_eq!(gain_number(corrupt), None, "{corrupt}");
        let tags = [
            written("flac", "REPLAYGAIN_TRACK_GAIN", corrupt),
            written("flac", "REPLAYGAIN_TRACK_GAIN", "-5.5 dB"),
            written("id3v2", "REPLAYGAIN_ALBUM_GAIN", corrupt),
            written("apev2", "REPLAYGAIN_ALBUM_GAIN", "-4 dB"),
        ];
        let found = of_tags(&tags, false);
        assert_eq!(found.track.gain_db, Some(-5.5), "{corrupt}");
        assert_eq!(found.album.gain_db, Some(-4.0), "{corrupt}");
    }
}

#[test]
fn a_url_description_and_hex_encoded_bytes_cannot_set_playback_gain() {
    let urls = id3_frames(4, &[("WXXX", b"\x03REPLAYGAIN_TRACK_GAIN\x0012")]);
    assert_eq!(urls.len(), 1);
    assert_eq!(urls[0].sub.as_deref(), Some("REPLAYGAIN_TRACK_GAIN"));
    assert_eq!(of_tags(&urls, false), gain::GainTags::default());

    let mut binary = written("apev2", "REPLAYGAIN_TRACK_GAIN", "12");
    binary.binary_len = Some(1);
    assert_eq!(of_tags(&[binary], false), gain::GainTags::default());
}

#[test]
fn r128_limits_the_width_of_the_text_as_well_as_the_number() {
    for (value, expected) in [
        ("0000001", None),
        ("000001", Some(5.0 + 1.0 / 256.0)),
        ("+32767", Some(5.0 + 32767.0 / 256.0)),
        ("-32768", Some(-123.0)),
        ("32768", None),
        (" 1", None),
    ] {
        assert_eq!(
            of_tags(&[written("vorbis", "R128_TRACK_GAIN", value)], true)
                .track
                .gain_db,
            expected
        );
    }
}

#[test]
fn the_size_of_an_image_is_read_from_its_header() {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend([0, 0, 1, 0x2c, 0, 0, 0, 0xc8]);
    assert_eq!(image_size(&png), Some((300, 200)));
    let jpeg = [
        0xff, 0xd8, 0xff, 0xe0, 0, 4, 1, 2, 0xff, 0xc0, 0, 11, 8, 0, 0x40, 0, 0x80, 3,
    ];
    assert_eq!(image_size(&jpeg), Some((128, 64)));
    assert_eq!(image_size(b"GIF89a\x10\0\x08\0"), Some((16, 8)));
    // Lossy WebP, whose sides have a scale in their top two bits, and
    // extended WebP, whose sides are of 24 bits.
    let lossy = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\x10\0\0\x9d\x01\x2a\x2c\x41\xc8\x80";
    assert_eq!(image_size(lossy), Some((300, 200)));
    let extended = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\x2b\x01\0\xc7\0\x01";
    assert_eq!(image_size(extended), Some((300, 65_736)));
    assert_eq!(image_size(b"RIFF\0\0\0\0WEBPOTHER"), None);
    // BMP: its oldest header, and one whose top row is first.
    let mut oldest = b"BM".to_vec();
    oldest.resize(14, 0);
    oldest.extend([12, 0, 0, 0, 0x2c, 1, 0xc8, 0]);
    assert_eq!(image_size(&oldest), Some((300, 200)));
    let mut top_first = b"BM".to_vec();
    top_first.resize(14, 0);
    for word in [40_i32, 300, -200] {
        top_first.extend(word.to_le_bytes());
    }
    assert_eq!(image_size(&top_first), Some((300, 200)));
    assert_eq!(image_size(b"not an image"), None);
    assert_eq!(image_size(&[0xff, 0xd8, 0xff]), None);
    for cut in [
        &lossy[..28],
        &extended[..29],
        &oldest[..20],
        &top_first[..24],
    ] {
        assert_eq!(image_size(cut), None);
    }
}

#[test]
fn an_image_is_told_by_its_bytes_as_its_decoder_tells_it() {
    use image::ImageFormat;
    for format in [
        ImageFormat::Png,
        ImageFormat::Jpeg,
        ImageFormat::Gif,
        ImageFormat::WebP,
        ImageFormat::Bmp,
    ] {
        let mut written = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(30, 20)
            .write_to(&mut written, format)
            .unwrap();
        let bytes = written.into_inner();
        assert_eq!(mime_of(&bytes), format.to_mime_type());
        assert_eq!(image_size(&bytes), Some((30, 20)), "{format:?}");
    }
    for other in [&b"not an image"[..], b"RIFF\0\0\0\0WAVE", b""] {
        assert_eq!(mime_of(other), "application/octet-stream");
    }
}

#[test]
fn picture_dimensions_need_a_recognized_header_with_two_positive_sides() {
    for bytes in [
        &[][..],
        b"opaque data",
        b"GIF89a\0\0\x01\0",
        b"GIF89a\x01\0\0\0",
    ] {
        let pic = picture(bytes, Some(3));
        assert_eq!((pic.width, pic.height), (None, None));
        assert_eq!(pic.mime, mime_of(bytes));
        assert_eq!(pic.kind, Some(3));
    }
}

/// The ID3 tag of a WAV file in a chunk of its own.
mod wav {
    use super::*;

    /// An ID3v2.3 tag with these frames.
    fn id3(frames: &[(&str, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (key, value) in frames {
            body.extend(key.as_bytes());
            body.extend((value.len() as u32).to_be_bytes());
            body.extend([0, 0]);
            body.extend_from_slice(value);
        }
        let mut tag = b"ID3\x03\0\0".to_vec();
        tag.extend(syncsafe(body.len()));
        tag.extend(body);
        tag
    }

    fn titled(title: &str) -> Vec<u8> {
        id3(&[("TIT2", &[b"\0", title.as_bytes()].concat())])
    }

    /// A chunk that says it has `size` bytes, with a byte after an odd number.
    fn sized(id: &[u8; 4], size: usize, body: &[u8]) -> Vec<u8> {
        let mut chunk = id.to_vec();
        chunk.extend((size as u32).to_le_bytes());
        chunk.extend_from_slice(body);
        chunk.resize(chunk.len() + body.len() % 2, 0);
        chunk
    }

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        sized(id, body.len(), body)
    }

    /// A 24-bit stereo file at 96 kHz, with these chunks before its audio and
    /// after it.
    fn file(before: &[Vec<u8>], after: &[Vec<u8>]) -> Vec<u8> {
        let mut format = vec![1, 0, 2, 0];
        format.extend(96_000_u32.to_le_bytes());
        format.extend(576_000_u32.to_le_bytes());
        format.extend([6, 0, 24, 0]);
        let mut chunks = chunk(b"fmt ", &format);
        chunks.extend(before.concat());
        chunks.extend(chunk(b"data", &[7; 600]));
        chunks.extend(after.concat());
        let mut file = b"RIFF".to_vec();
        file.extend((4 + chunks.len() as u32).to_le_bytes());
        file.extend(b"WAVE");
        file.extend(chunks);
        file
    }

    fn open(bytes: Vec<u8>) -> Box<dyn FormatReader> {
        probe(Box::new(Cursor::new(bytes)), &Hint::new()).unwrap()
    }

    /// The titles read, and that the audio is what a file without a tag has.
    fn titles(bytes: Vec<u8>) -> Vec<String> {
        let mut format = open(bytes);
        let (tags, _) = metadata(format.as_mut());
        let (audio, error) = read_packets(format.as_mut()).unwrap();
        let (plain, _) = read_packets(open(file(&[], &[])).as_mut()).unwrap();
        assert_eq!((audio, error), (plain, None));
        let titles = tags.into_iter().filter(|tag| tag.key == "TIT2");
        titles.flat_map(|tag| tag.values).collect()
    }

    #[test]
    fn tag_is_read_wherever_its_chunk_is() {
        for id in [b"ID3 ", b"id3 "] {
            let tag = chunk(id, &titled("Low Sun"));
            // The first has a byte after it that its size leaves out.
            let other = chunk(b"LIST", b"adtl!");
            let after = [other, tag.clone()];
            assert_eq!(titles(file(&[], &after)), ["Low Sun"], "{id:?}");
            assert_eq!(titles(file(&[tag], &[])), ["Low Sun"], "{id:?}");
        }
    }

    #[test]
    fn last_chunk_may_lack_the_byte_after_an_odd_size() {
        let tag = titled("Relay");
        let tag = if tag.len() % 2 == 1 {
            tag
        } else {
            titled("Relays")
        };
        let mut bytes = file(&[], &[chunk(b"ID3 ", &tag)]);
        bytes.pop();
        assert_eq!(titles(bytes).len(), 1);
    }

    #[test]
    fn first_chunk_with_a_tag_counts() {
        let tags = [
            b"ID3\x03\0\0\0\0\0\0".to_vec(),
            titled("One"),
            titled("Two"),
        ];
        let chunks = tags.map(|tag| chunk(b"ID3 ", &tag));
        assert_eq!(titles(file(&[], &chunks)), ["One"]);
    }

    #[test]
    fn embedded_picture_is_found_again_by_its_hash() {
        let png = b"\x89PNG\r\n\x1a\n invented";
        let frame = [b"\0image/png\0\x03\0".as_slice(), png].concat();
        let bytes = file(&[], &[chunk(b"ID3 ", &id3(&[("APIC", &frame)]))]);
        let mut seen = Vec::new();
        let mut on_visual = |pic: &mut Picture, _: &[u8]| seen.push(pic.hash.clone());
        let (_, pictures) = metadata_with_visuals(open(bytes.clone()).as_mut(), &mut on_visual);
        assert_eq!((pictures.len(), pictures[0].kind), (1, Some(3)));
        assert_eq!(seen, [pictures[0].hash.clone()]);
        let found = embedded_picture(open(bytes).as_mut(), blake3::hash(png).as_bytes());
        assert_eq!(found.as_deref(), Some(png.as_slice()));
    }

    /// What is wrong with a chunk costs the tag, and never the audio.
    #[test]
    fn malformed_chunks_leave_the_audio_as_it_is() {
        let tag = titled("Low Sun");
        let size = tag.len();
        for (what, after) in [
            ("past the end", vec![sized(b"ID3 ", size + 9, &tag)]),
            (
                "as large as can be",
                vec![sized(b"ID3 ", u32::MAX as usize, &tag)],
            ),
            (
                "after one past the end",
                vec![sized(b"junk", 1 << 30, b"ab"), chunk(b"ID3 ", &tag)],
            ),
            ("a cut-off header", vec![b"ID3 \x01".to_vec()]),
            ("no tag", vec![chunk(b"ID3 ", b"not a tag at all")]),
            ("empty", vec![chunk(b"ID3 ", b"")]),
            (
                "after more chunks than any file has",
                vec![chunk(b"junk", b"").repeat(300), chunk(b"ID3 ", &tag)],
            ),
        ] {
            assert_eq!(titles(file(&[], &after)), [""; 0], "{what}");
        }
    }
}
