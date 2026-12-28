//! CD-Text from MMC READ TOC/PMA/ATIP format 05h, primary language only.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CdText {
    pub title: Option<String>,
    pub performer: Option<String>,
    pub songwriter: Option<String>,
    pub composer: Option<String>,
    pub arranger: Option<String>,
    pub message: Option<String>,
    pub genre: Option<String>,
    pub upc: Option<String>,
    pub tracks: Vec<CdTextTrack>,
    pub bad_crc_packs: u32,
    pub unsupported_charset: bool,
}

impl CdText {
    /// Diagnostics alone do not constitute usable text.
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.performer.is_none()
            && self.songwriter.is_none()
            && self.composer.is_none()
            && self.arranger.is_none()
            && self.message.is_none()
            && self.genre.is_none()
            && self.upc.is_none()
            && self.tracks.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CdTextTrack {
    pub number: u8,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub songwriter: Option<String>,
    pub composer: Option<String>,
    pub arranger: Option<String>,
    pub message: Option<String>,
    pub isrc: Option<String>,
}

/// Decode complete packs within the declared transfer. Missing size information
/// defaults to Latin-1. A declared unsupported block yields diagnostics only.
pub fn parse(raw: &[u8]) -> Option<CdText> {
    let (text, _) = decode(raw)?;
    (!text.is_empty() || text.unsupported_charset).then_some(text)
}

/// The 86h disc identifier (catalogue information) is separate from the UPC
/// and the track metadata. It is always Latin-1.
pub fn disc_id(raw: &[u8]) -> Option<String> {
    decode(raw)?.1
}

fn checksum(body: &[u8]) -> u16 {
    let mut crc = 0_u16;
    for &byte in body {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            let high = crc & 0x8000 != 0;
            crc <<= 1;
            if high {
                crc ^= 0x1021;
            }
        }
    }
    !crc
}

fn decode(raw: &[u8]) -> Option<(CdText, Option<String>)> {
    let &[hi, lo, _, _, ref payload @ ..] = raw else {
        return None;
    };
    // MMC's length includes both reserved bytes and excludes the length word.
    let length = usize::from(u16::from_be_bytes([hi, lo])).checked_sub(2)?;
    let packs = payload
        .get(..length.min(payload.len()))?
        .as_chunks::<18>()
        .0;
    let mut text = CdText::default();
    let mut fields = BTreeMap::<u8, Vec<&[u8; 18]>>::new();
    let mut ascii = false;
    for pack in packs {
        let &[kind, track, _, flags, code, .., hi, lo] = pack;
        if checksum(pack.get(..16)?) != u16::from_be_bytes([hi, lo]) {
            text.bad_crc_packs += 1;
            continue;
        }
        if flags & 0x70 != 0 || (matches!(kind, 0x86 | 0x87) && track != 0) {
            continue;
        }
        text.unsupported_charset |= flags & 0x80 != 0;
        match kind {
            0x8f if track == 0 => {
                ascii = code == 1;
                text.unsupported_charset |= code > 1;
            }
            0x80..=0x87 | 0x8e if track <= 99 => fields.entry(kind).or_default().push(pack),
            _ => {}
        }
    }

    let mut tracks = BTreeMap::new();
    let mut identifier = None;
    for (kind, packs) in fields {
        if kind != 0x86 && text.unsupported_charset {
            continue;
        }
        let mut values = strings(kind, packs, ascii && kind != 0x86);
        if kind == 0x86 {
            identifier = values.remove(&0);
        } else if kind == 0x87 {
            text.genre = values.remove(&0);
        } else {
            for (number, value) in values {
                let t = tracks.entry(number).or_insert_with(|| CdTextTrack {
                    number,
                    ..Default::default()
                });
                match kind {
                    0x80 => t.title = Some(value),
                    0x81 => t.performer = Some(value),
                    0x82 => t.songwriter = Some(value),
                    0x83 => t.composer = Some(value),
                    0x84 => t.arranger = Some(value),
                    0x85 => t.message = Some(value),
                    0x8e => t.isrc = Some(value),
                    _ => {}
                }
            }
        }
    }
    if let Some(disc) = tracks.remove(&0) {
        text.title = disc.title;
        text.performer = disc.performer;
        text.songwriter = disc.songwriter;
        text.composer = disc.composer;
        text.arranger = disc.arranger;
        text.message = disc.message;
        text.upc = disc.isrc.filter(|s| !s.trim().bytes().all(|b| b == b'0'));
    }
    text.tracks = tracks.into_values().collect();
    Some((text, identifier))
}

/// Each pack names the track at its start. A hole in a continued string
/// invalidates only that string. The next NUL reestablishes track alignment.
fn strings(kind: u8, packs: Vec<&[u8; 18]>, ascii: bool) -> BTreeMap<u8, String> {
    let mut values = BTreeMap::new();
    let mut bytes = Vec::new();
    let mut next = None;
    let mut damaged = false;
    let mut genre = None;
    for &[_, start, seq, flags, ref data @ .., _, _] in packs {
        let mut number = start;
        if next != Some((seq, start)) || flags & 15 == 0 {
            bytes.clear();
            damaged = flags & 15 != 0;
        }
        let mut data = data.as_slice();
        if kind == 0x87
            && genre.is_none()
            && !damaged
            && let [hi, lo, rest @ ..] = data
        {
            genre = Some(u16::from_be_bytes([*hi, *lo]));
            data = rest;
        }
        for &byte in data {
            if byte != 0 {
                bytes.push(byte);
                continue;
            }
            if !damaged && !bytes.is_empty() && (!ascii || bytes.is_ascii()) {
                let value = if bytes == b"\t" && kind != 0x8e {
                    number.checked_sub(1).and_then(|n| values.get(&n).cloned())
                } else {
                    Some(
                        bytes
                            .iter()
                            .copied()
                            .filter(|b| !matches!(b, b'\r' | b'\n'))
                            .map(char::from)
                            .collect::<String>(),
                    )
                };
                if let Some(s) = value.filter(|s| !s.trim().is_empty()) {
                    values.insert(number, s);
                }
            }
            bytes.clear();
            damaged = false;
            if number == 99 || matches!(kind, 0x86 | 0x87) {
                break;
            }
            number += 1;
        }
        next = Some((seq.wrapping_add(1), number));
    }
    if let Some(name) = genre.and_then(genre_name) {
        values.entry(0).or_insert_with(|| name.to_owned());
    }
    values
}

// DiscRecording's CD-Text genre codes. Prefer the disc's supplementary
// string when present. 0 and 1 are unspecified and unknown respectively.
fn genre_name(code: u16) -> Option<&'static str> {
    const GENRES: [&str; 27] = [
        "Adult Contemporary",
        "Alternative Rock",
        "Children's Music",
        "Classical",
        "Contemporary Christian",
        "Country",
        "Dance",
        "Easy Listening",
        "Erotic",
        "Folk",
        "Gospel",
        "Hip Hop",
        "Jazz",
        "Latin",
        "Musical",
        "New Age",
        "Opera",
        "Operetta",
        "Pop",
        "Rap",
        "Reggae",
        "Rock",
        "Rhythm and Blues",
        "Sound Effects",
        "Soundtrack",
        "Spoken Word",
        "World Music",
    ];
    GENRES.get(usize::from(code.checked_sub(2)?)).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(kind: u8, track: u8, seq: u8, flags: u8, data: &[u8]) -> [u8; 18] {
        let mut p = [0; 18];
        p[..4].copy_from_slice(&[kind, track, seq, flags]);
        p[4..4 + data.len()].copy_from_slice(data);
        let crc = checksum(&p[..16]);
        p[16..].copy_from_slice(&crc.to_be_bytes());
        p
    }

    fn response(packs: &[[u8; 18]]) -> Vec<u8> {
        let mut raw = ((packs.len() * 18 + 2) as u16).to_be_bytes().to_vec();
        raw.extend([0, 0]);
        raw.extend(packs.iter().flatten());
        raw
    }

    #[test]
    fn checksum_matches_independent_vector() {
        assert_eq!(checksum(b"123456789"), 0xce3c);
        assert_eq!(&pack(0x80, 0, 0, 0, b"abc")[16..], &[0xf3, 0xdf]);
    }

    #[test]
    fn spans_packs_with_latin1_and_repeated_tracks() {
        let text = parse(&response(&[
            pack(0x80, 0, 0, 0, b"Caf\xe9 on Main"),
            pack(0x80, 0, 1, 12, b" St\0Un\0Deux\0"),
            pack(0x81, 0, 2, 0, b"Trio\0\t\0\t\0"),
            pack(0x8f, 0, 3, 0, b"\0"),
            pack(0x8f, 1, 4, 0, b"\x80"),
        ]))
        .unwrap();
        assert_eq!(text.title.as_deref(), Some("Café on Main St"));
        assert_eq!(text.tracks.len(), 2);
        assert_eq!(text.tracks[0].title.as_deref(), Some("Un"));
        assert_eq!(text.tracks[1].title.as_deref(), Some("Deux"));
        assert_eq!(text.tracks[1].performer.as_deref(), Some("Trio"));
    }

    #[test]
    fn barcodes_and_recording_ids_keep_leading_zeroes() {
        let text = parse(&response(&[
            pack(0x8e, 0, 0, 0, b"012345678901"),
            pack(0x8e, 0, 1, 12, b"2\0USABC26000"),
            pack(0x8e, 1, 2, 10, b"01\0USABC2600"),
            pack(0x8e, 2, 3, 9, b"002\0"),
        ]))
        .unwrap();
        assert_eq!(text.upc.as_deref(), Some("0123456789012"));
        assert_eq!(text.tracks[0].isrc.as_deref(), Some("USABC2600001"));
        assert_eq!(text.tracks[1].isrc.as_deref(), Some("USABC2600002"));
    }

    #[test]
    fn tab_never_copies_upc_to_isrc() {
        let text = parse(&response(&[
            pack(0x8e, 0, 0, 0, b"012345678901"),
            pack(0x8e, 0, 1, 12, b"2\0\t\0"),
        ]))
        .unwrap();
        assert_eq!(text.upc.as_deref(), Some("0123456789012"));
        assert!(text.tracks.is_empty());
    }

    #[test]
    fn ignores_track_packs_for_disc_only_fields() {
        let raw = response(&[
            pack(0x86, 1, 0, 0, b"Invalid"),
            pack(0x87, 1, 1, 0, b"\0\x0e"),
            pack(0x87, 0, 2, 0, b"\0\x05"),
        ]);
        assert_eq!(disc_id(&raw), None);
        assert_eq!(parse(&raw).unwrap().genre.as_deref(), Some("Classical"));
    }

    #[test]
    fn fresh_start_discards_unterminated_text() {
        let text = parse(&response(&[
            pack(0x80, 0, 0, 0, b"Unterminated"),
            pack(0x80, 0, 1, 0, b"New title"),
        ]))
        .unwrap();
        assert_eq!(text.title.as_deref(), Some("New title"));
    }

    #[test]
    fn rejects_placeholder_upc() {
        assert!(
            parse(&response(&[
                pack(0x8e, 0, 0, 0, b"000000000000"),
                pack(0x8e, 0, 1, 12, b"0\0"),
            ]))
            .is_none()
        );
    }

    #[test]
    fn strips_line_breaks_from_text() {
        let text = parse(&response(&[pack(0x85, 0, 0, 0, b"One\r\n Two\n")])).unwrap();
        assert_eq!(text.message.as_deref(), Some("One Two"));
    }

    #[test]
    fn credits_are_sparse_and_ordered() {
        let text = parse(&response(&[
            pack(0x82, 3, 0, 0, b"Writer"),
            pack(0x83, 1, 1, 0, b"Composer"),
            pack(0x84, 0, 2, 0, b"Arranger"),
            pack(0x85, 0, 3, 0, b"Note"),
            pack(0x8f, 0, 4, 0, b"\x01"),
        ]))
        .unwrap();
        assert_eq!(text.arranger.as_deref(), Some("Arranger"));
        assert_eq!(text.message.as_deref(), Some("Note"));
        assert_eq!(text.tracks[0].number, 1);
        assert_eq!(text.tracks[0].composer.as_deref(), Some("Composer"));
        assert_eq!(text.tracks[1].number, 3);
        assert_eq!(text.tracks[1].songwriter.as_deref(), Some("Writer"));
    }

    #[test]
    fn keeps_disc_identifier_separate_from_genre() {
        let raw = response(&[
            pack(0x86, 0, 0, 0, b"CAT-42/Label"),
            pack(0x86, 0, 1, 12, b"/2026"),
            pack(0x87, 0, 2, 0, b"\0\x0eModal Jazz"),
            pack(0x87, 0, 3, 10, b" Trio"),
        ]);
        assert_eq!(disc_id(&raw).as_deref(), Some("CAT-42/Label/2026"));
        assert_eq!(
            parse(&raw).unwrap().genre.as_deref(),
            Some("Modal Jazz Trio")
        );
        let code = response(&[pack(0x87, 0, 0, 0, b"\0\x0e")]);
        assert_eq!(parse(&code).unwrap().genre.as_deref(), Some("Jazz"));
    }

    #[test]
    fn bad_crc_loses_only_the_affected_title() {
        let mut broken = pack(0x80, 0, 1, 12, b"middle of a ");
        broken[4] ^= 1;
        assert!(parse(&response(&[broken])).is_none());
        let text = parse(&response(&[
            pack(0x80, 0, 0, 0, b"This is the "),
            broken,
            pack(0x80, 0, 2, 15, b"title\0Track"),
        ]))
        .unwrap();
        assert_eq!(text.bad_crc_packs, 1);
        assert_eq!(text.title, None);
        assert_eq!(text.tracks[0].title.as_deref(), Some("Track"));
    }

    #[test]
    fn honors_transfer_bounds() {
        let mut raw = response(&[pack(0x80, 0, 0, 0, b"Title")]);
        for n in 0..raw.len() {
            assert!(parse(&raw[..n]).is_none());
        }
        raw.extend(pack(0x81, 0, 1, 0, b"Padding"));
        assert_eq!(parse(&raw).unwrap().performer, None);
        raw[1] = 1;
        assert!(parse(&raw).is_none());
    }

    #[test]
    fn unsupported_primary_yields_diagnostics_only() {
        for unsupported in [pack(0x8f, 0, 1, 0, b"\x80"), pack(0x81, 0, 1, 0x80, b"abc")] {
            let text = parse(&response(&[pack(0x80, 0, 0, 0, b"\x82\xa0"), unsupported])).unwrap();
            assert!(text.unsupported_charset && text.is_empty());
        }
        let other = pack(0x8f, 0, 1, 0x10, b"\x80");
        assert!(parse(&response(&[other])).is_none());
        let text = parse(&response(&[pack(0x80, 0, 0, 0, b"Primary"), other])).unwrap();
        assert_eq!(text.title.as_deref(), Some("Primary"));
        assert!(!text.unsupported_charset);
    }
}
