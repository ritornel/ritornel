//! The Q subchannel: 96 bits beside each sector that say which track and index
//! the sector is in, and now and then the disc's barcode or a track's ISRC.
//!
//! A drive hands it over raw, uncorrected, so a frame counts only if its own
//! checksum agrees. That also catches a drive that fills the space with zeros.

use std::collections::BTreeMap;

/// Bytes of raw subchannel beside each sector: one bit of each of the eight
/// channels in every byte, with Q the second highest.
pub const SUBCODE_BYTES: usize = 96;

/// What one good Q frame says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Q {
    Position {
        track: u8,
        index: u8,
        /// The sector it says it is beside.
        sector: u32,
        pre_emphasis: bool,
    },
    /// The disc's barcode, 13 digits.
    Barcode(String),
    /// The ISRC of the track it lies in.
    Isrc(String),
}

/// Reads Q out of one sector's raw subchannel, if its checksum agrees.
pub fn decode(raw: &[u8]) -> Option<Q> {
    let mut q = [0_u8; 12];
    if raw.len() != SUBCODE_BYTES {
        return None;
    }
    for (byte, bits) in q.iter_mut().zip(raw.as_chunks::<8>().0) {
        *byte = bits
            .iter()
            .fold(0, |byte, bit| (byte << 1) | ((bit >> 6) & 1));
    }
    let (body, sum) = q.split_at(10);
    // The checksum is stored inverted, so all zeros is not a good frame.
    if !crc16(body) != u16::from_be_bytes([*sum.first()?, *sum.get(1)?]) {
        return None;
    }
    let &[flags, track, index, .., minute, second, frame] = body else {
        return None;
    };
    match flags & 0x0F {
        1 => {
            // Within the program, track numbers are decimal digits. The
            // lead-out is track AA.
            let (track, index) = (digits(track)?, digits(index)?);
            let at = (u32::from(digits(minute)?) * 60 + u32::from(digits(second)?)) * 75
                + u32::from(digits(frame)?);
            Some(Q::Position {
                track,
                index,
                sector: at.checked_sub(150)?,
                pre_emphasis: flags & 0b0101_0000 == 0b0001_0000,
            })
        }
        2 => {
            let text: String = body
                .get(1..8)?
                .iter()
                .flat_map(|byte| [byte >> 4, byte & 15])
                .take(13)
                .map(|digit| char::from_digit(u32::from(digit), 10))
                .collect::<Option<_>>()?;
            // A disc with no barcode may still send the frames, empty.
            text.bytes().any(|b| b != b'0').then_some(Q::Barcode(text))
        }
        3 => isrc(body.get(1..9)?).map(Q::Isrc),
        _ => None,
    }
}

/// Five characters of 6 bits, 2 bits of nothing, then 7 decimal digits. The
/// first two are a country's letters: some discs carry a number of their own
/// making there, which is no ISRC.
fn isrc(bytes: &[u8]) -> Option<String> {
    let bits = u64::from_be_bytes(bytes.try_into().ok()?);
    let mut text = String::with_capacity(12);
    for at in 0..5 {
        let code = ((bits >> (58 - at * 6)) & 63) as u8;
        // The characters are ASCII less 48.
        let c = char::from(code + b'0');
        if !c.is_ascii_digit() && !c.is_ascii_uppercase() {
            return None;
        }
        text.push(c);
    }
    for at in 0..7 {
        text.push(char::from_digit(((bits >> (28 - at * 4)) & 15) as u32, 10)?);
    }
    let country = text.bytes().take(2).all(|b| b.is_ascii_uppercase());
    country.then_some(text)
}

fn digits(byte: u8) -> Option<u8> {
    (byte >> 4 < 10 && byte & 15 < 10).then_some((byte >> 4) * 10 + (byte & 15))
}

/// CRC-16 with the polynomial 0x1021, starting from 0.
fn crc16(bytes: &[u8]) -> u16 {
    bytes.iter().fold(0_u16, |crc, byte| {
        (0..8).fold(crc ^ (u16::from(*byte) << 8), |crc, _| {
            if crc & 0x8000 == 0 {
                crc << 1
            } else {
                (crc << 1) ^ 0x1021
            }
        })
    })
}

/// What the subchannel said over a whole disc.
#[derive(Debug, Default, Clone)]
pub struct Notes {
    /// For each track and index, the first sector seen there.
    first: BTreeMap<(u8, u8), u32>,
    pre_emphasis: BTreeMap<u8, (u32, u32)>,
    barcodes: BTreeMap<String, u32>,
    isrcs: BTreeMap<(u8, String), u32>,
    /// The last position seen, for the ISRC frames, which name no track.
    track: Option<u8>,
    pub good: u32,
    pub bad: u32,
}

impl Notes {
    /// Takes in one sector's subchannel. Sectors come in order.
    pub fn note(&mut self, sector: u32, raw: &[u8]) {
        let Some(q) = decode(raw) else {
            self.bad += 1;
            return;
        };
        self.good += 1;
        match q {
            Q::Position {
                track,
                index,
                sector: says,
                pre_emphasis,
            } => {
                // The checksum lets one frame in 65,536 by, and a drive's
                // subchannel may lag its audio by a sector or two.
                if says.abs_diff(sector) > 4 || track == 0 {
                    return;
                }
                self.track = Some(track);
                self.first
                    .entry((track, index))
                    .and_modify(|first| *first = says.min(*first))
                    .or_insert(says);
                let votes = self.pre_emphasis.entry(track).or_default();
                votes.0 += u32::from(pre_emphasis);
                votes.1 += 1;
            }
            Q::Barcode(text) => *self.barcodes.entry(text).or_default() += 1,
            Q::Isrc(text) => {
                if let Some(track) = self.track {
                    *self.isrcs.entry((track, text)).or_default() += 1;
                }
            }
        }
    }

    /// Where the gap before a track begins, if it has one.
    pub fn gap(&self, track: u8) -> Option<u32> {
        self.first.get(&(track, 0)).copied()
    }

    /// The indexes after the first, which a few discs mark within a track.
    pub fn later_indexes(&self, track: u8) -> Vec<(u8, u32)> {
        self.first
            .range((track, 2)..=(track, 99))
            .map(|((_, index), sector)| (*index, *sector))
            .collect()
    }

    /// Whether the track itself says it is pre-emphasised. Some discs say so
    /// here and not in the table of contents.
    pub fn pre_emphasis(&self, track: u8) -> bool {
        self.pre_emphasis
            .get(&track)
            .is_some_and(|(yes, all)| yes * 2 > *all)
    }

    pub fn barcode(&self) -> Option<&str> {
        self.barcodes
            .iter()
            .filter(|(_, seen)| **seen > 1)
            .max_by_key(|(_, seen)| **seen)
            .map(|(text, _)| text.as_str())
    }

    pub fn isrc(&self, track: u8) -> Option<&str> {
        self.isrcs
            .iter()
            .filter(|((of, _), seen)| *of == track && **seen > 1)
            .max_by_key(|(_, seen)| **seen)
            .map(|((_, text), _)| text.as_str())
    }
}

/// Raw subchannel bytes holding one Q frame, for a simulated disc.
#[cfg(any(test, feature = "sim"))]
pub(crate) fn encode(body: [u8; 10]) -> [u8; SUBCODE_BYTES] {
    let mut raw = [0_u8; SUBCODE_BYTES];
    let sum = (!crc16(&body)).to_be_bytes();
    let bits = body
        .iter()
        .chain(&sum)
        .flat_map(|byte| (0..8).rev().map(move |bit| (byte >> bit) & 1));
    for (byte, bit) in raw.iter_mut().zip(bits) {
        *byte = bit << 6;
    }
    raw
}

/// The Q frame of a sector, for a simulated disc.
#[cfg(any(test, feature = "sim"))]
pub(crate) fn position(track: u8, index: u8, sector: u32) -> [u8; SUBCODE_BYTES] {
    let bcd = |n: u32| (((n / 10) << 4) | (n % 10)) as u8;
    let at = sector + 150;
    encode([
        1,
        bcd(u32::from(track)),
        bcd(u32::from(index)),
        0,
        0,
        0,
        0,
        bcd(at / 75 / 60),
        bcd(at / 75 % 60),
        bcd(at % 75),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_frame_reads_back() {
        assert_eq!(
            decode(&position(12, 1, 200_552)),
            Some(Q::Position {
                track: 12,
                index: 1,
                sector: 200_552,
                pre_emphasis: false
            })
        );
    }

    #[test]
    fn frame_with_a_flipped_bit_or_all_zeros_is_refused() {
        let mut raw = position(3, 1, 9000);
        raw[17] ^= 0x40;
        assert_eq!(decode(&raw), None);
        assert_eq!(decode(&[0; SUBCODE_BYTES]), None);
    }

    #[test]
    fn isrc_and_barcode_read_back() {
        let isrc = |owner: &str| {
            let mut bits = 0_u64;
            for c in owner.bytes() {
                bits = (bits << 6) | u64::from(c - b'0');
            }
            bits <<= 2;
            for digit in [0_u64, 4, 1, 2, 3, 4, 5] {
                bits = (bits << 4) | digit;
            }
            bits <<= 4;
            let mut body = [3, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            body[1..9].copy_from_slice(&bits.to_be_bytes());
            decode(&encode(body))
        };
        assert_eq!(isrc("USABC"), Some(Q::Isrc("USABC0412345".to_owned())));
        // Not a country's letters.
        assert_eq!(isrc("9BABC"), None);

        let body = [2, 0x01, 0x23, 0x45, 0x67, 0x89, 0x01, 0x20, 0, 0x33];
        assert_eq!(
            decode(&encode(body)),
            Some(Q::Barcode("0123456789012".to_owned()))
        );
        assert_eq!(decode(&encode([2, 0, 0, 0, 0, 0, 0, 0, 0, 0x33])), None);
    }

    #[test]
    fn notes_find_a_gap_and_ignore_a_frame_from_elsewhere() {
        let mut notes = Notes::default();
        for sector in 0..100 {
            notes.note(sector, &position(1, 1, sector));
        }
        // A frame that says it is far from where it was read.
        notes.note(100, &position(2, 0, 50));
        for sector in 101..150 {
            notes.note(sector, &position(2, 0, sector));
        }
        for sector in 150..200 {
            notes.note(sector, &position(2, 1, sector));
        }
        assert_eq!(notes.gap(1), None);
        assert_eq!(notes.gap(2), Some(101));
    }
}
