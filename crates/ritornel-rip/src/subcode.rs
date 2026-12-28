//! The Q subchannel: 96 bits beside each sector that say which track and index
//! the sector is in, and now and then the disc's barcode or a track's ISRC.
//!
//! A drive hands it over raw, uncorrected, so a frame counts only if its own
//! checksum agrees. That also catches a drive that fills the space with zeros.

use std::collections::BTreeMap;
use std::ops::Range;

use serde::{Deserialize, Serialize};

/// Bytes of raw subchannel beside each sector: one bit of each of the eight
/// channels in every byte, with Q the second highest.
pub const SUBCODE_BYTES: usize = 96;

/// Maximum sector gap between two Q frames to corroborate a track/index entry.
const CORROBORATION_SPAN: u32 = 15;

/// Where a track control flag (`PRE`, `DCP`, `4CH`) was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FlagSource {
    /// Not set in either TOC or Subchannel Q.
    #[default]
    None,
    /// Set only in the TOC.
    Toc,
    /// Set only in Subchannel Q.
    SubchannelQ,
    /// Set in both TOC and Subchannel Q.
    Both,
    /// TOC did not set it and Subchannel Q was unavailable for this track.
    SubchannelUnavailable,
}

/// What one good Q frame says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Q {
    Position {
        track: u8,
        index: u8,
        /// The sector it says it is beside.
        sector: u32,
        pre_emphasis: bool,
        digital_copy_permitted: bool,
        four_channel: bool,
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
            let (m, s, f) = (digits(minute)?, digits(second)?, digits(frame)?);
            if s >= 60 || f >= 75 {
                return None;
            }
            let at = (u32::from(m) * 60 + u32::from(s)) * 75 + u32::from(f);
            let data = flags & 0b0100_0000 != 0;
            Some(Q::Position {
                track,
                index,
                sector: at.checked_sub(150)?,
                pre_emphasis: !data && (flags & 0b0001_0000 != 0),
                digital_copy_permitted: flags & 0b0010_0000 != 0,
                four_channel: !data && (flags & 0b1000_0000 != 0),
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

/// Candidate start for an index boundary awaiting a second corroborating frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct PendingBoundary {
    first: u32,
    last: u32,
}

/// Per-track Q control flag votes `(yes, total)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct FlagVotes {
    pre_emphasis: u32,
    dcp: u32,
    four_channel: u32,
    total: u32,
}

/// What the subchannel said over a whole disc.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Notes {
    /// Confirmed first sector seen for each `(track, index)`.
    #[serde(with = "map_as_vec")]
    first: BTreeMap<(u8, u8), u32>,
    /// Unconfirmed single-frame boundary candidates for `index == 0` or `index >= 2`.
    #[serde(default, with = "map_as_vec")]
    pending: BTreeMap<(u8, u8), PendingBoundary>,
    /// Per-track Q control flag votes.
    #[serde(default)]
    flags: BTreeMap<u8, FlagVotes>,
    barcodes: BTreeMap<String, u32>,
    #[serde(with = "map_as_vec")]
    isrcs: BTreeMap<(u8, String), u32>,
    /// The last position seen, for the ISRC frames, which name no track.
    track: Option<u8>,
    pub good: u32,
    pub bad: u32,
}

mod map_as_vec {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S, K, V>(map: &BTreeMap<K, V>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        K: Serialize,
        V: Serialize,
    {
        let entries: Vec<(&K, &V)> = map.iter().collect();
        entries.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D, K, V>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        D: Deserializer<'de>,
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
    {
        let entries = Vec::<(K, V)>::deserialize(deserializer)?;
        Ok(entries.into_iter().collect())
    }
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
                digital_copy_permitted,
                four_channel,
            } => {
                // The checksum lets one frame in 65,536 by, and a drive's
                // subchannel may lag its audio by a sector or two.
                if says.abs_diff(sector) > 4 || track == 0 {
                    return;
                }
                self.track = Some(track);
                if index == 1 {
                    self.first
                        .entry((track, index))
                        .and_modify(|first| *first = says.min(*first))
                        .or_insert(says);
                } else {
                    self.record_corroborated_boundary(track, index, says);
                }
                let votes = self.flags.entry(track).or_default();
                votes.pre_emphasis += u32::from(pre_emphasis);
                votes.dcp += u32::from(digital_copy_permitted);
                votes.four_channel += u32::from(four_channel);
                votes.total += 1;
            }
            Q::Barcode(text) => *self.barcodes.entry(text).or_default() += 1,
            Q::Isrc(text) => {
                if let Some(track) = self.track {
                    *self.isrcs.entry((track, text)).or_default() += 1;
                }
            }
        }
    }

    /// Requires at least two valid Q frames in monotonic proximity before
    /// accepting an `INDEX 00` or `INDEX 02..99` boundary.
    fn record_corroborated_boundary(&mut self, track: u8, index: u8, says: u32) {
        let key = (track, index);
        if let Some(confirmed) = self.first.get_mut(&key) {
            // Only refine downward if close to the confirmed start (handles
            // slight out-of-order subcode lag without letting a distant stray
            // frame move a confirmed boundary).
            if says < *confirmed && *confirmed - says <= CORROBORATION_SPAN {
                *confirmed = says;
            }
            return;
        }
        match self.pending.get_mut(&key) {
            Some(pending)
                if says >= pending.last
                    && says.saturating_sub(pending.last) <= CORROBORATION_SPAN =>
            {
                if says > pending.last {
                    // Two distinct monotonic frames confirm the earliest sector.
                    self.first.insert(key, pending.first);
                    self.pending.remove(&key);
                }
            }
            _ => {
                self.pending.insert(
                    key,
                    PendingBoundary {
                        first: says,
                        last: says,
                    },
                );
            }
        }
    }

    /// Clears stale Q boundary and flag observations for retried sectors/tracks.
    ///
    /// Boundary entries (`first` and `pending`) are removed only when their
    /// recorded sector lies within `sectors`, preserving boundaries outside
    /// the retried span (such as Track 2's pregap `INDEX 00` located before
    /// Track 2's start when retrying Track 2 alone).
    pub fn clear_range(&mut self, sectors: Range<u32>, tracks: &[u8]) {
        self.first.retain(|_, at| !sectors.contains(at));
        self.pending
            .retain(|_, p| !sectors.contains(&p.first) && !sectors.contains(&p.last));
        for track in tracks {
            self.flags.remove(track);
            self.isrcs.retain(|(t, _), _| t != track);
        }
        self.track = None;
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

    /// Sub-indexes (`INDEX 02..99`) validated to lie within `[start, end)` and
    /// increase monotonically with index number.
    pub fn later_indexes_within(&self, track: u8, range: Range<u32>) -> Vec<(u8, u32)> {
        let mut out = Vec::new();
        let mut prev = range.start;
        for (index, sector) in self.later_indexes(track) {
            if range.contains(&sector) && sector > prev {
                out.push((index, sector));
                prev = sector;
            }
        }
        out
    }

    /// Whether any valid Q position frames were seen for `track`.
    pub fn has_subchannel_for(&self, track: u8) -> bool {
        self.flags.get(&track).is_some_and(|v| v.total > 0)
    }

    /// Whether the track itself says it is pre-emphasised. Some discs say so
    /// here and not in the table of contents.
    pub fn pre_emphasis(&self, track: u8) -> bool {
        self.flags
            .get(&track)
            .is_some_and(|v| v.pre_emphasis * 2 > v.total)
    }

    /// Whether subchannel Q marks `track` as Digital Copy Permitted (`DCP`).
    pub fn dcp(&self, track: u8) -> bool {
        self.flags.get(&track).is_some_and(|v| v.dcp * 2 > v.total)
    }

    /// Whether subchannel Q marks `track` as four-channel audio (`4CH`).
    pub fn four_channel(&self, track: u8) -> bool {
        self.flags
            .get(&track)
            .is_some_and(|v| v.four_channel * 2 > v.total)
    }

    /// Reports the combined source of a track's pre-emphasis flag.
    pub fn pre_emphasis_source(&self, toc_flag: bool, track: u8) -> FlagSource {
        flag_source(
            toc_flag,
            self.pre_emphasis(track),
            self.has_subchannel_for(track),
        )
    }

    /// Reports the combined source of a track's Digital Copy Permitted flag.
    pub fn dcp_source(&self, toc_flag: bool, track: u8) -> FlagSource {
        flag_source(toc_flag, self.dcp(track), self.has_subchannel_for(track))
    }

    /// Reports the combined source of a track's four-channel audio flag.
    pub fn four_channel_source(&self, toc_flag: bool, track: u8) -> FlagSource {
        flag_source(
            toc_flag,
            self.four_channel(track),
            self.has_subchannel_for(track),
        )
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

fn flag_source(toc: bool, q: bool, q_available: bool) -> FlagSource {
    match (toc, q, q_available) {
        (true, true, _) => FlagSource::Both,
        (true, false, _) => FlagSource::Toc,
        (false, true, _) => FlagSource::SubchannelQ,
        (false, false, true) => FlagSource::None,
        (false, false, false) => FlagSource::SubchannelUnavailable,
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
    position_with_control(track, index, sector, 0)
}

/// The Q frame of a sector with explicit high-nibble control bits (bit 4=PRE,
/// bit 5=DCP, bit 6=DATA, bit 7=4CH).
#[cfg(any(test, feature = "sim"))]
pub(crate) fn position_with_control(
    track: u8,
    index: u8,
    sector: u32,
    control_high_nibble: u8,
) -> [u8; SUBCODE_BYTES] {
    let bcd = |n: u32| (((n / 10) << 4) | (n % 10)) as u8;
    let at = sector + 150;
    encode([
        (control_high_nibble & 0xF0) | 1,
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
    fn position_frame_reads_back_with_control_flags() {
        assert_eq!(
            decode(&position(12, 1, 200_552)),
            Some(Q::Position {
                track: 12,
                index: 1,
                sector: 200_552,
                pre_emphasis: false,
                digital_copy_permitted: false,
                four_channel: false,
            })
        );
        // PRE (0x10) + DCP (0x20) + 4CH (0x80) = 0xB0
        assert_eq!(
            decode(&position_with_control(2, 1, 500, 0xB0)),
            Some(Q::Position {
                track: 2,
                index: 1,
                sector: 500,
                pre_emphasis: true,
                digital_copy_permitted: true,
                four_channel: true,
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
    fn notes_require_corroboration_for_gaps_and_sub_indexes() {
        let mut notes = Notes::default();
        for sector in 0..50 {
            notes.note(sector, &position(1, 1, sector));
        }
        // Single stray valid-CRC Q frame claiming Track 2 INDEX 00 at sector 50.
        notes.note(50, &position(2, 0, 50));
        for sector in 51..100 {
            notes.note(sector, &position(1, 1, sector));
        }
        // Another stray claiming sub-index 2 at sector 70 (single frame).
        notes.note(70, &position(1, 2, 70));
        // Real gap at 101..150 (multiple corroborating frames).
        notes.note(100, &position(2, 0, 50)); // far from sector 100 -> ignored
        for sector in 101..150 {
            notes.note(sector, &position(2, 0, sector));
        }
        for sector in 150..200 {
            notes.note(sector, &position(2, 1, sector));
        }
        // Real sub-index 2 at 170..180 and sub-index 3 at 190..200.
        for sector in 170..175 {
            notes.note(sector, &position(2, 2, sector));
        }
        for sector in 190..195 {
            notes.note(sector, &position(2, 3, sector));
        }
        assert_eq!(notes.gap(1), None);
        assert_eq!(notes.gap(2), Some(101));
        assert!(notes.later_indexes_within(1, 0..150).is_empty());
        assert_eq!(
            notes.later_indexes_within(2, 150..200),
            vec![(2, 170), (3, 190)]
        );
    }

    #[test]
    fn flag_sources_distinguish_toc_subchannel_both_and_unavailable() {
        let mut notes = Notes::default();
        assert_eq!(
            notes.pre_emphasis_source(false, 1),
            FlagSource::SubchannelUnavailable
        );
        assert_eq!(notes.pre_emphasis_source(true, 1), FlagSource::Toc);
        for sector in 0..10 {
            notes.note(sector, &position_with_control(1, 1, sector, 0x30)); // PRE + DCP
        }
        assert_eq!(notes.pre_emphasis_source(false, 1), FlagSource::SubchannelQ);
        assert_eq!(notes.pre_emphasis_source(true, 1), FlagSource::Both);
        assert_eq!(notes.dcp_source(false, 1), FlagSource::SubchannelQ);
        assert_eq!(notes.four_channel_source(false, 1), FlagSource::None);
    }

    #[test]
    fn clear_range_preserves_pregap_before_retried_track_start() {
        let mut notes = Notes::default();
        for sector in 0..525 {
            notes.note(sector, &position(1, 1, sector));
        }
        // Track 2 pregap INDEX 00 lives in sectors 525..600 (before Track 2 start).
        for sector in 525..600 {
            notes.note(sector, &position(2, 0, sector));
        }
        for sector in 600..900 {
            notes.note(sector, &position_with_control(2, 1, sector, 0x10));
        }
        for sector in 900..910 {
            notes.note(sector, &position(2, 2, sector));
        }
        for sector in 1125..1200 {
            notes.note(sector, &position(3, 0, sector));
        }
        assert_eq!(notes.gap(2), Some(525));
        assert_eq!(notes.gap(3), Some(1125));
        assert_eq!(notes.later_indexes_within(2, 600..1200), vec![(2, 900)]);

        // Retrying Track 2 alone (600..1200) must preserve Track 2's pregap at
        // 525 while clearing boundaries inside 600..1200 and Track 2's flags.
        notes.clear_range(600..1200, &[2]);
        assert_eq!(notes.gap(2), Some(525));
        assert_eq!(notes.gap(3), None);
        assert!(notes.later_indexes_within(2, 600..1200).is_empty());
        assert!(!notes.has_subchannel_for(2));
    }
}
