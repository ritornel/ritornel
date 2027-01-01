//! How long the library has MP3s, as a scan reads them and as it puts right
//! what an older one stored: "MP3s that do not say how long they are" in
//! docs/internals/identity.md. The songs are `fades.mp3`, 44 frames of 36 ms,
//! over and over, so that no two files have the same audio unless they are to.

use ritornel_contract::ScanSummary;
use ritornel_domain::payload::{PAYLOAD_VERSION, Payload};

use crate::media::read_file;
use crate::media_fixtures::fixtures;
use crate::scan_store::RecordOp;
use crate::scan_tests::Rig;
use crate::{Error, Id, ScanSettings, WriteRequest};

/// The frames of the song, without the header.
fn song(times: usize) -> Vec<u8> {
    let whole = std::fs::read(fixtures().join("fades.mp3")).unwrap();
    whole.get(180..).unwrap().repeat(times)
}

/// The song after a header that counts `frames`, without the part of LAME's that
/// says what is silence: its length is a whole number of frames, as a guess is.
fn counted(frames: u32, times: usize) -> Vec<u8> {
    let mut header = std::fs::read(fixtures().join("fades.mp3")).unwrap();
    header.truncate(180);
    header[21..25].copy_from_slice(&frames.to_be_bytes());
    // That part has a checksum, which is wrong for LAME's own name.
    let encoder = header.windows(4).position(|word| word == b"Lavc").unwrap();
    header[encoder..encoder + 4].copy_from_slice(b"LAME");
    [header, song(times)].concat()
}

/// The same after Fraunhofer's header, and a stray byte before it.
fn vbri(frames: u32, times: usize) -> Vec<u8> {
    let mut header = [&[0], &counted(0, 0)[..]].concat();
    header[5..].fill(0);
    header[37..43].copy_from_slice(b"VBRI\0\x01");
    header[51..55].copy_from_slice(&frames.to_be_bytes());
    [header, song(times)].concat()
}

/// Each file with the length that an older scan stored for it.
fn library() -> [(&'static str, Vec<u8>, u64); 6] {
    let whole = std::fs::read(fixtures().join("fades.mp3")).unwrap();
    [
        // More than a second short by all its frames, and less without the silence.
        ("bare.mp3", song(8), 11_664),
        ("headed.mp3", whole, 1_500),
        ("joined.mp3", counted(44, 4), 1_584),
        ("near.mp3", song(2), 2_736),
        ("unfilled.mp3", counted(0, 3), 0),
        ("vbri.mp3", vbri(44, 5), 1_584),
    ]
}

/// What the scan that is now makes of them: the length of the file, what says it,
/// and the one shown. Playback goes by the first.
const RIGHT: [&str; 6] = [
    "bare.mp3|12584|frames|12584",
    "headed.mp3|1500|header|1500",
    "joined.mp3|1584|header|1584",
    "near.mp3|3080|frames|3080",
    "unfilled.mp3|4664|frames|4664",
    "vbri.mp3|1584|header|1584",
];

/// The same where an older scan read them: those with no doubt are left alone.
fn put_right() -> Vec<&'static str> {
    let mut lengths = RIGHT.to_vec();
    lengths[1] = "headed.mp3|1500|-|1500";
    lengths[3] = "near.mp3|2736|-|2736";
    lengths
}

/// The lengths in the library, each of which playback has as well.
fn lengths(rig: &Rig) -> Vec<String> {
    let rows = rig.rows(
        "SELECT si.provider_key, json_extract(p.json, '$.audio.duration_ms'),
                json_extract(p.json, '$.audio.length_by'), t.display_duration_ms, si.id, t.id
         FROM source_item si
         JOIN (SELECT id, CAST(zstd_decompress(payload_zstd) AS TEXT) AS json
               FROM source_item_revision) p ON p.id = si.current_revision_id
         JOIN placement pl ON pl.source_item_id = si.id JOIN track t ON t.id = pl.track_id
         ORDER BY 1",
    );
    let own = |row: &String| {
        let (shown, track) = row.rsplit_once('|').unwrap();
        let (shown, item) = shown.rsplit_once('|').unwrap();
        let played = played(rig, item.parse().unwrap(), track.parse().unwrap());
        assert_eq!(shown.split('|').nth(1), Some(&*played), "{row}");
        shown.to_owned()
    };
    rows.iter().map(own).collect()
}

/// How long playback has the file of `item`, one of the copies of `track`.
fn played(rig: &Rig, item: i64, track: i64) -> String {
    let id = move |sql, row: i64| {
        let read = move |connection: &rusqlite::Connection| {
            Ok(connection.query_row(sql, [row], |row| row.get(0))?)
        };
        Id::from_bytes(rig.library.read(read).unwrap())
    };
    let track = id("SELECT public_uuid FROM entity WHERE id = ?1", track);
    let item = id("SELECT public_uuid FROM source_item WHERE id = ?1", item);
    let server = id("SELECT public_uuid FROM server WHERE id > ?1 LIMIT 1", 0);
    let copies = ritornel_playback::ranked_copies(&rig.library, track, server).unwrap();
    let mut own = copies.iter().filter(|(_, copy)| copy.source_item() == item);
    own.next().unwrap().1.duration_ms().to_string()
}

fn record(rig: &Rig, ops: Vec<RecordOp>) {
    let request = WriteRequest {
        method: "scan.step",
        command: None,
        client: None,
    };
    let (source, receipt) = (rig.main.row, String::new());
    rig.library.record(request, source, ops, receipt).unwrap();
}

/// A file as a scan that did not say what its length is by stored it.
fn older(rig: &Rig, name: &str, duration_ms: Option<u64>) -> Payload {
    let mut payload = read_file(&rig.root(), name, 0, 0, Vec::new());
    let audio = payload.audio.as_mut().unwrap();
    audio.length_by = None;
    audio.duration_ms = duration_ms.unwrap_or(audio.duration_ms);
    payload
}

fn scanned_by_an_older_build() -> Rig {
    let rig = Rig::new();
    let files = library().map(|(name, bytes, duration_ms)| {
        std::fs::write(rig.root().join(name), bytes).unwrap();
        RecordOp::New(older(&rig, name, Some(duration_ms)))
    });
    record(&rig, files.into());
    rig
}

/// Every item, by the path of its file.
fn items(rig: &Rig) -> Vec<(i64, String)> {
    let rows = rig.rows("SELECT id, provider_key FROM source_item ORDER BY 2");
    let parted = rows.iter().map(|row| row.split_once('|').unwrap());
    parted
        .map(|(id, path)| (id.parse().unwrap(), path.to_owned()))
        .collect()
}

fn nothing_is_read(rig: &mut Rig) {
    let (revision, before) = (rig.revision(), lengths(rig));
    let ScanSummary {
        changed,
        unchanged,
        bytes_read,
        ..
    } = rig.scan();
    assert_eq!((changed, unchanged, bytes_read), (0, 6, 0));
    assert_eq!((rig.revision(), lengths(rig)), (revision, before));
}

#[test]
fn a_scan_says_what_the_length_of_an_mp3_is_by() {
    let mut rig = Rig::new();
    for (name, bytes, _) in library() {
        std::fs::write(rig.root().join(name), bytes).unwrap();
    }
    assert_eq!(rig.scan().new, 6);
    assert_eq!(lengths(&rig), RIGHT);
    nothing_is_read(&mut rig);
}

#[test]
fn a_length_that_may_be_a_guess_is_read_again_once() {
    let mut rig = scanned_by_an_older_build();
    let summary = rig.scan();
    assert_eq!((summary.changed, summary.unchanged), (4, 2));
    assert_eq!(lengths(&rig), put_right());
    nothing_is_read(&mut rig);
}

#[test]
fn a_cover_that_changed_in_between_leaves_the_length_in_doubt() {
    let mut rig = scanned_by_an_older_build();
    for version in [1, PAYLOAD_VERSION] {
        let covers = items(&rig)
            .into_iter()
            .map(|(item, _)| RecordOp::UpdateFolderImages {
                item,
                folder_images: Vec::new(),
                version,
            });
        record(&rig, covers.collect());
    }
    assert_eq!(rig.scan().changed, 4);
    assert_eq!(lengths(&rig), put_right());
    nothing_is_read(&mut rig);
}

#[test]
fn a_scan_cut_off_has_the_next_one_read_the_rest() {
    for step in 1..=4 {
        let mut rig = scanned_by_an_older_build();
        let source = rig.main.clone();
        let settings = ScanSettings {
            batch_files: 1,
            fail_after_step: Some(step),
            ..ScanSettings::default()
        };
        let cut_off = rig.try_scan(&source, settings);
        assert!(matches!(cut_off, Err(Error::FailPoint)), "step {step}");
        rig.scan();
        assert_eq!(lengths(&rig), put_right(), "step {step}");
        // Each of the four was read and recorded once more, and no file twice.
        let revisions = "SELECT count(*) FROM source_item_revision";
        assert_eq!(rig.one(revisions), "10", "step {step}");
        nothing_is_read(&mut rig);
    }
}

#[test]
fn an_older_server_in_between_does_no_harm() {
    let mut rig = scanned_by_an_older_build();
    rig.scan();
    // It keeps the lengths, and drops the word it does not know with a cover.
    let files = items(&rig).into_iter().filter(|(_, path)| {
        let untouched = ["headed.mp3", "near.mp3"];
        !untouched.contains(&path.as_str())
    });
    let dropped = files.map(|(item, path)| RecordOp::Update {
        item,
        payload: older(&rig, &path, None),
    });
    record(&rig, dropped.collect());
    // Frames that go on after a header's end are looked at once more. A length by
    // the frames is right, and leaves no doubt.
    assert_eq!(rig.scan().changed, 2);
    let shown = |line: &String| line.replace("|frames|", "|-|");
    let right: Vec<_> = put_right()
        .iter()
        .map(|line| shown(&line.to_string()))
        .collect();
    assert_eq!(lengths(&rig), right);
    nothing_is_read(&mut rig);
}

/// Files with the same frames share what is stored of their audio. Each keeps its
/// own length and plays by it, whichever came first and whatever is read later.
#[test]
fn files_with_the_same_audio_each_have_their_own_length() {
    let whole = std::fs::read(fixtures().join("fades.mp3")).unwrap();
    for (files, expected) in [
        // Two headers that are right, one of which also says what is silence.
        (
            [("a.mp3", whole), ("b.mp3", counted(44, 1))],
            ["a.mp3|1500|header", "b.mp3|1584|header"],
        ),
        // Just under 30 seconds by the header, and just over by the frames.
        (
            [("a.mp3", counted(833, 19)), ("b.mp3", song(19))],
            ["a.mp3|29988|header", "b.mp3|30008|frames"],
        ),
        // Two songs, of which a header counts the first.
        (
            [("a.mp3", counted(44, 8)), ("b.mp3", song(8))],
            ["a.mp3|1584|header", "b.mp3|12584|frames"],
        ),
    ] {
        // They are one song, which shows one length.
        let own = |rig: &Rig| -> Vec<String> {
            let lengths = lengths(rig);
            let cut = lengths.iter().map(|line| line.rsplit_once('|').unwrap().0);
            cut.map(str::to_owned).collect()
        };
        for order in [[0, 1], [1, 0]] {
            let mut rig = Rig::new();
            for at in order {
                let (name, bytes) = &files[at];
                std::fs::write(rig.root().join(name), bytes).unwrap();
                assert_eq!(rig.scan().new, 1);
            }
            assert_eq!(rig.one("SELECT count(*) FROM audio_asset"), "1");
            assert_eq!(own(&rig), expected, "{order:?}");
            // Each is recorded once more, as with a new cover.
            for (item, _) in items(&rig) {
                let (folder_images, version) = (Vec::new(), 1);
                let op = RecordOp::UpdateFolderImages {
                    item,
                    folder_images,
                    version,
                };
                record(&rig, vec![op]);
                rig.scan();
                assert_eq!(own(&rig), expected, "{order:?}, then {item}");
            }
        }
    }
}

/// Matroska says when each packet is, so there is nothing to count or to doubt.
#[test]
fn an_mp3_in_another_container_has_the_length_that_gives() {
    let mut rig = Rig::new();
    let whole = std::fs::read(fixtures().join("fades.mka")).unwrap();
    std::fs::write(rig.root().join("boxed.mka"), whole).unwrap();
    assert_eq!(rig.scan().new, 1);
    assert_eq!(lengths(&rig), ["boxed.mka|1584|-|1584"]);
    let (item, _) = items(&rig).remove(0);
    let payload = older(&rig, "boxed.mka", Some(100));
    record(&rig, vec![RecordOp::Update { item, payload }]);
    assert_eq!(rig.scan().changed, 0);
}
