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

fn id3_frames(frames: &[(&str, &[u8])]) -> Vec<Tag> {
    let mut body = Vec::new();
    for (key, value) in frames {
        body.extend(key.as_bytes());
        body.extend(syncsafe(value.len()));
        body.extend([0, 0]);
        body.extend_from_slice(value);
    }
    let mut bytes = b"ID3\x04\0\0".to_vec();
    bytes.extend(syncsafe(body.len()));
    bytes.extend(body);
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
    let tags = id3_frames(&[
        ("TIPL", people),
        ("IPLS", people),
        ("TRCK", b"\x032/9"),
        ("TRCK", b"\x033/9"),
        ("TPOS", b"\x031/2"),
        ("TRCK", b"\x032/9"),
        ("TCOM", b"\x03A"),
        ("TCOM", b"\x03A"),
    ]);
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
    let tags = id3_frames(&frames);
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
    let tags = id3_frames(&[("SYLT", &[0xab; 256]), ("SYLT", &[0xab; 257])]);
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
