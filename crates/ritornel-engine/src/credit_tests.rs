//! Joint album credits through real containers: an MP3 tagged in ID3v2.3,
//! where Picard joins a list with `/`, one in ID3v2.4, where a frame holds
//! several values, and an M4A with iTunes freeform atoms, each scanned,
//! extracted and projected. See "Catalog projection and displayed
//! metadata" in docs/internals/identity.md.

use crate::scan_tests::Rig;

const ORLA: &str = "00000000-0000-4000-8000-0000000000a1";
const HARBOUR: &str = "00000000-0000-4000-8000-0000000000a2";
const JOINT: &str = "Orla Finch; Harbour Strings";

fn syncsafe(n: usize) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| ((n >> shift) & 0x7f) as u8)
}

/// An MP3 of the fixture's audio under an ID3v2 tag of this version, each
/// frame's text after its encoding byte (Latin-1 in ID3v2.3, UTF-8 in
/// ID3v2.4), values apart by NUL.
pub(crate) fn mp3(version: u8, frames: &[(&str, &str)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (id, text) in frames {
        let size = text.len() + 1;
        body.extend_from_slice(id.as_bytes());
        match version {
            3 => body.extend_from_slice(&(size as u32).to_be_bytes()),
            _ => body.extend_from_slice(&syncsafe(size)),
        }
        body.extend_from_slice(&[0, 0, if version == 3 { 0 } else { 3 }]);
        body.extend_from_slice(text.as_bytes());
    }
    let mut file = b"ID3".to_vec();
    file.extend_from_slice(&[version, 0, 0]);
    file.extend_from_slice(&syncsafe(body.len()));
    file.extend_from_slice(&body);
    // The fixture's own ID3v2.4 tag, which this one stands in for, is left
    // out: its header, then as many bytes as its size says.
    let fixture = include_bytes!("../../../fixtures/audio/a.mp3");
    let size = fixture[6..10]
        .iter()
        .fold(0, |size, byte| (size << 7) | usize::from(*byte));
    file.extend_from_slice(&fixture[10 + size..]);
    file
}

fn atom(kind: &[u8], body: &[u8]) -> Vec<u8> {
    let mut atom = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    atom.extend_from_slice(kind);
    atom.extend_from_slice(body);
    atom
}

fn data(value: &str) -> Vec<u8> {
    atom(
        b"data",
        &[&[0, 0, 0, 1, 0, 0, 0, 0], value.as_bytes()].concat(),
    )
}

/// An M4A of the fixture's audio with these atoms in place of its own
/// metadata: standard ones by their four bytes, and iTunes freeform ones,
/// each with one `data` atom per value.
fn m4a(standard: &[(&[u8; 4], &str)], freeform: &[(&str, &[&str])]) -> Vec<u8> {
    let mut list = Vec::new();
    for (kind, value) in standard {
        list.extend(atom(*kind, &data(value)));
    }
    for (name, values) in freeform {
        let mut body = atom(b"mean", b"\0\0\0\0com.apple.iTunes");
        body.extend(atom(b"name", &[b"\0\0\0\0", name.as_bytes()].concat()));
        for value in *values {
            body.extend(data(value));
        }
        list.extend(atom(b"----", &body));
    }
    // The fixture's ilst is the last atom of its meta, in its udta, in its
    // moov, the file's last atom, after its audio: so the ilst is
    // replaced, and those that hold it grow, and nothing else moves.
    let mut file = include_bytes!("../../../fixtures/audio/a.m4a").to_vec();
    let mut holders = Vec::new();
    let mut at = 0;
    for (kind, header) in [(b"moov", 8), (b"udta", 8), (b"meta", 12), (b"ilst", 8)] {
        loop {
            let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
            if &file[at + 4..at + 8] == kind {
                assert_eq!(at + size, file.len(), "{}", String::from_utf8_lossy(kind));
                holders.push(at);
                break;
            }
            at += size;
        }
        at += header;
    }
    let ilst = holders.pop().unwrap();
    let grew = 8 + list.len() - (file.len() - ilst);
    file.truncate(ilst);
    file.extend(atom(b"ilst", &list));
    for holder in holders {
        let size = u32::from_be_bytes(file[holder..holder + 4].try_into().unwrap());
        file[holder..holder + 4].copy_from_slice(&(size + grew as u32).to_be_bytes());
    }
    file
}

fn scan_one(path: &str, bytes: &[u8]) -> Rig {
    let mut rig = Rig::new();
    crate::proposal_tests::write(&mut rig, path, bytes);
    rig.scan();
    rig
}

/// Each name of the release's credit: its credit as written, the name, its
/// join, the artist's ID and whether the artist is listed.
fn album_credit(rig: &Rig) -> Vec<String> {
    rig.rows(
        "SELECT c.display_text, n.credited_name, n.join_phrase, k.key_value, a.listed
         FROM release r JOIN artist_credit c ON c.id = r.display_artist_credit_id
         JOIN artist_credit_name n ON n.artist_credit_id = c.id
         JOIN artist a ON a.id = n.artist_id
         LEFT JOIN artist_key k ON k.artist_id = a.id AND k.key_kind = 'mbid'
         ORDER BY n.position",
    )
}

/// The album is credited to both artists by their IDs, each listed, and
/// no artist is known by a name alone: none stands for the whole credit.
fn assert_joint(rig: &Rig, written: &str, names: [&str; 2], join: &str) {
    assert_eq!(
        album_credit(rig),
        [
            format!("{written}|{}|{join}|{ORLA}|1", names[0]),
            format!("{written}|{}||{HARBOUR}|1", names[1]),
        ]
    );
    assert_eq!(
        rig.rows("SELECT key_value FROM artist_key WHERE key_kind = 'name'"),
        Vec::<String>::new()
    );
    assert_eq!(rig.one("SELECT count(*) FROM artist"), "2");
}

#[test]
fn id3v23_slash_joined_lists_name_each_artist() {
    let ids = format!("{ORLA}/{HARBOUR}");
    let rig = scan_one(
        "Nocturnes/01.mp3",
        &mp3(
            3,
            &[
                ("TIT2", "Nocturne One"),
                ("TPE1", JOINT),
                ("TPE2", JOINT),
                ("TALB", "Nocturnes"),
                ("TRCK", "1"),
                ("TXXX", "ARTISTS\0Orla Finch/Harbour Strings"),
                ("TXXX", "ALBUMARTISTS\0Orla Finch/Harbour Strings"),
                ("TXXX", &format!("MusicBrainz Artist Id\0{ids}")),
                ("TXXX", &format!("MusicBrainz Album Artist Id\0{ids}")),
            ],
        ),
    );
    assert_joint(&rig, JOINT, ["Orla Finch", "Harbour Strings"], "; ");
}

#[test]
fn id3v23_name_with_a_slash_stays_one_artist() {
    let rig = scan_one(
        "Hi Lo/01.mp3",
        &mp3(
            3,
            &[
                ("TIT2", "Signal"),
                ("TPE1", "Hi/Lo"),
                ("TPE2", "Hi/Lo"),
                ("TALB", "Signal"),
                ("TXXX", "ALBUMARTISTS\0Hi/Lo"),
                ("TXXX", &format!("MusicBrainz Album Artist Id\0{ORLA}")),
            ],
        ),
    );
    assert_eq!(album_credit(&rig), [format!("Hi/Lo|Hi/Lo||{ORLA}|1")]);
}

#[test]
fn id3v24_multi_valued_frames_name_each_artist() {
    let ids = format!("{ORLA}\0{HARBOUR}");
    let rig = scan_one(
        "Nocturnes/01.mp3",
        &mp3(
            4,
            &[
                ("TIT2", "Nocturne One"),
                ("TPE1", JOINT),
                ("TPE2", JOINT),
                ("TALB", "Nocturnes"),
                ("TRCK", "1"),
                ("TXXX", "ARTISTS\0Orla Finch\0Harbour Strings"),
                ("TXXX", "ALBUMARTISTS\0Orla Finch\0Harbour Strings"),
                ("TXXX", &format!("MusicBrainz Artist Id\0{ids}")),
                ("TXXX", &format!("MusicBrainz Album Artist Id\0{ids}")),
            ],
        ),
    );
    assert_joint(&rig, JOINT, ["Orla Finch", "Harbour Strings"], "; ");
}

#[test]
fn mp4_freeform_lists_name_each_artist() {
    let split = "Band Alpha / Band Beta";
    let bands: &[&str] = &["Band Alpha", "Band Beta"];
    let ids: &[&str] = &[ORLA, HARBOUR];
    let rig = scan_one(
        "Split/01.m4a",
        &m4a(
            &[
                (b"\xa9nam", "Side A"),
                (b"\xa9ART", split),
                (b"aART", split),
                (b"\xa9alb", "Split"),
            ],
            &[
                ("ARTISTS", bands),
                ("ALBUMARTISTS", bands),
                ("MusicBrainz Artist Id", ids),
                ("MusicBrainz Album Artist Id", ids),
            ],
        ),
    );
    assert_joint(&rig, split, ["Band Alpha", "Band Beta"], " / ");
}
