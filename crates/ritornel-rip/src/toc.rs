//! A disc's table of contents, and the IDs worked out from it.

use std::collections::BTreeMap;

use ritornel_domain::layout;
use serde::{Deserialize, Serialize};

/// Samples in one sector, each a left and a right value of 16 bits.
pub const SECTOR_SAMPLES: usize = 588;
/// Bytes of audio in one sector.
pub const SECTOR_BYTES: usize = SECTOR_SAMPLES * 4;
/// Sectors in one second.
pub const SECTORS_PER_SECOND: u32 = 75;
/// Sectors before address 0: the first track's obligatory gap.
pub const LEAD_IN: u32 = 150;
/// Sectors between the end of the audio and the data session of an enhanced
/// CD: the first session's lead-out, the second's lead-in and its gap.
const SESSION_GAP: u32 = 11_400;

/// Subchannel Q control flags extracted from a TOC entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ControlFlags {
    /// Bit 0 (audio only): treble pre-emphasis was applied in mastering.
    pub pre_emphasis: bool,
    /// Bit 1 (`DCP`): digital copy permitted.
    pub digital_copy_permitted: bool,
    /// Bit 3 (`4CH`, audio only): four-channel audio.
    pub four_channel: bool,
}

/// One entry of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub number: u8,
    /// Its first sector, counted from the end of the lead-in.
    pub start: u32,
    pub data: bool,
    /// The treble was boosted in mastering, and a player is asked to cut it.
    pub pre_emphasis: bool,
}

/// What a disc says it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscToc {
    /// Every track, data tracks too, in order.
    pub entries: Vec<Entry>,
    /// The lead-out of the last session.
    pub lead_out: u32,
    /// Where the audio ends, if a session of data comes after its own.
    pub audio_end: Option<u32>,
    /// Full Q control flags keyed by track number.
    #[serde(default)]
    pub control_flags: BTreeMap<u8, ControlFlags>,
}

/// The three numbers AccurateRip files a disc under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccurateRipId {
    pub tracks: u8,
    pub id1: u32,
    pub id2: u32,
    pub cddb: u32,
}

impl DiscToc {
    /// Reads the drive's full table (`READ TOC`, format 2): a 4-byte header,
    /// then 11 bytes for each point of each session.
    pub fn from_full(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 4 {
            return None;
        }
        let length = usize::from(u16::from_be_bytes([*bytes.first()?, *bytes.get(1)?])) + 2;
        if length < 4 || length > bytes.len() || !(length - 4).is_multiple_of(11) {
            return None;
        }
        let points = bytes.get(4..length)?;
        let mut entries: Vec<(u8, Entry)> = Vec::new();
        let mut control_flags = BTreeMap::new();
        let mut lead_outs = BTreeMap::new();
        let mut last = None;
        for point in points.as_chunks::<11>().0 {
            let &[session, flags, _, number, _, _, _, _, minute, second, frame] = point;
            // Only mode 1 entries place anything.
            if flags >> 4 != 1 {
                continue;
            }
            // The number of a session's last track, in place of a time.
            if number == 0xA1 {
                last = last.max(Some(minute));
                continue;
            }
            if !matches!(number, 1..=99 | 0xA2) {
                continue;
            }
            if second >= 60 || frame >= 75 {
                return None;
            }
            let at = (u32::from(minute) * 60 + u32::from(second)) * SECTORS_PER_SECOND
                + u32::from(frame);
            match number {
                1..=99 => {
                    let data = flags & 0b0100 != 0;
                    let pre_emphasis = !data && (flags & 0b0001 != 0);
                    let digital_copy_permitted = flags & 0b0010 != 0;
                    let four_channel = !data && (flags & 0b1000 != 0);
                    entries.push((
                        session,
                        Entry {
                            number,
                            start: at.checked_sub(LEAD_IN)?,
                            data,
                            pre_emphasis,
                        },
                    ));
                    control_flags.insert(
                        number,
                        ControlFlags {
                            pre_emphasis,
                            digital_copy_permitted,
                            four_channel,
                        },
                    );
                }
                0xA2 => {
                    lead_outs.insert(session, at.checked_sub(LEAD_IN)?);
                }
                _ => {}
            }
        }
        entries.sort_by_key(|(_, entry)| entry.number);
        // One cut short lacks tracks that it says there are.
        let whole = entries
            .windows(2)
            .all(|pair| matches!(pair, [(_, a), (_, b)] if a.number + 1 == b.number))
            && last.is_none_or(|last| entries.last().is_some_and(|(_, e)| e.number == last));
        if !whole {
            return None;
        }
        // Validate any audio-to-data session boundary strictly: never underflow
        // or place audio_end at or before the last audio track's start.
        let mut audio_end = None;
        for pair in entries.windows(2).rev() {
            if let [(own, audio), (other, data)] = pair
                && own != other
                && !audio.data
                && data.data
            {
                let end = lead_outs
                    .get(own)
                    .copied()
                    .filter(|end| (audio.start + 1..=data.start).contains(end))
                    .or_else(|| {
                        let fallback = data.start.checked_sub(SESSION_GAP)?;
                        (fallback > audio.start).then_some(fallback)
                    })?;
                audio_end = Some(end);
                break;
            }
        }
        let (_, lead_out) = lead_outs.pop_last()?;
        let entries = entries.into_iter().map(|(_, entry)| entry).collect();
        let mut toc = Self::checked(entries, lead_out)?;
        toc.audio_end = audio_end;
        toc.control_flags = control_flags;
        Some(toc)
    }

    /// A table a disc can have: at least one track, each after the last, and
    /// no data track interleaved between audio tracks.
    pub fn checked(entries: Vec<Entry>, lead_out: u32) -> Option<Self> {
        let valid_numbers = entries.iter().all(|e| (1..=99).contains(&e.number));
        let rising = entries
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if a.start < b.start && a.number < b.number));
        let ends = entries.last().is_some_and(|last| last.start < lead_out);
        if !(valid_numbers && rising && ends) {
            return None;
        }
        // Reject interleaved audio -> data -> audio layouts so a data track is
        // never treated as CD-DA audio.
        let mut seen_audio = false;
        let mut seen_data_after_audio = false;
        for entry in &entries {
            if !entry.data {
                if seen_data_after_audio {
                    return None;
                }
                seen_audio = true;
            } else if seen_audio {
                seen_data_after_audio = true;
            }
        }
        let control_flags = entries
            .iter()
            .map(|entry| {
                (
                    entry.number,
                    ControlFlags {
                        pre_emphasis: entry.pre_emphasis,
                        digital_copy_permitted: false,
                        four_channel: false,
                    },
                )
            })
            .collect();
        Some(Self {
            entries,
            lead_out,
            audio_end: None,
            control_flags,
        })
    }

    /// Returns the Q control flags recorded in the TOC for `track`.
    pub fn control_flags(&self, track: u8) -> ControlFlags {
        if let Some(flags) = self.control_flags.get(&track) {
            return *flags;
        }
        let pre_emphasis = self
            .entries
            .iter()
            .find(|e| e.number == track)
            .is_some_and(|e| e.pre_emphasis);
        ControlFlags {
            pre_emphasis,
            digital_copy_permitted: false,
            four_channel: false,
        }
    }

    /// Whether the TOC marks `track` with the Digital Copy Permitted (`DCP`) flag.
    pub fn digital_copy_permitted(&self, track: u8) -> bool {
        self.control_flags(track).digital_copy_permitted
    }

    /// Whether the TOC marks `track` as four-channel audio (`4CH`).
    pub fn four_channel(&self, track: u8) -> bool {
        self.control_flags(track).four_channel
    }

    /// The audio tracks, each with the sector after its last.
    pub fn audio(&self) -> Vec<(Entry, u32)> {
        let ends = self.entries.iter().skip(1).map(|next| {
            let end = self.audio_end.filter(|_| next.data).unwrap_or(next.start);
            end.min(next.start)
        });
        self.entries
            .iter()
            .copied()
            .zip(ends.chain([self.lead_out]))
            .filter(|(entry, _)| !entry.data)
            .collect()
    }

    /// Whether anything can be heard before track 1 by winding back.
    pub fn hidden_sectors(&self) -> u32 {
        self.entries
            .first()
            .filter(|first| !first.data)
            .map_or(0, |first| first.start)
    }

    pub fn accurate_rip(&self) -> AccurateRipId {
        let audio = self.audio();
        let mut id1 = self.lead_out;
        // The lead-out counts as one more track than the audio has.
        let mut id2 = self.lead_out.wrapping_mul(audio.len() as u32 + 1);
        for (entry, _) in &audio {
            id1 = id1.wrapping_add(entry.start);
            id2 = id2.wrapping_add(entry.start.max(1).wrapping_mul(u32::from(entry.number)));
        }
        AccurateRipId {
            tracks: audio.len() as u8,
            id1,
            id2,
            cddb: self.cddb(),
        }
    }

    /// The freedb disc ID, which counts data tracks.
    pub fn cddb(&self) -> u32 {
        let seconds = |sector: u32| (sector + LEAD_IN) / SECTORS_PER_SECOND;
        let digits = |mut n: u32| {
            let mut sum = 0;
            while n > 0 {
                sum += n % 10;
                n /= 10;
            }
            sum
        };
        let sum: u32 = self.entries.iter().map(|e| digits(seconds(e.start))).sum();
        let first = self.entries.first().map_or(0, |e| seconds(e.start));
        let length = seconds(self.lead_out).saturating_sub(first);
        ((sum % 255) << 24) | (length << 8) | self.entries.len() as u32
    }

    /// The table as CTDB takes it: each start, a data track's negative, then
    /// the lead-out.
    pub fn ctdb(&self) -> String {
        let mut parts: Vec<String> = self
            .entries
            .iter()
            .map(|e| format!("{}{}", if e.data { "-" } else { "" }, e.start))
            .collect();
        parts.push(self.lead_out.to_string());
        parts.join(":")
    }

    /// The CTDB TOCID: URL-safe base64 SHA-1 of the audio track offsets
    /// relative to the first audio track, followed by the audio lead-out,
    /// zero-padded to 800 ASCII hex characters.
    pub fn ctdb_id(&self) -> Option<String> {
        let audio = self.audio();
        let (first, _) = audio.first()?;
        let (_, audio_end) = audio.last()?;
        let base = first.start;
        let mut text = String::with_capacity(800);
        for (entry, _) in audio.iter().skip(1) {
            let rel = entry.start.checked_sub(base)?;
            text.push_str(&format!("{rel:08X}"));
        }
        let rel_end = audio_end.checked_sub(base)?;
        text.push_str(&format!("{rel_end:08X}"));
        if text.len() > 800 {
            return None;
        }
        while text.len() < 800 {
            text.push('0');
        }
        let digest = sha1(text.as_bytes());
        Some(ctdb_base64(&digest))
    }

    /// The MusicBrainz disc ID per the public Disc ID Calculation spec:
    /// all Session 1 entries (including leading Session 1 data tracks on
    /// Mixed-Mode CDs) are kept, while Session 2 data tracks on an Enhanced CD
    /// (`audio_end.is_some()`) are excluded with lead-out `data.start - SESSION_GAP`.
    pub fn musicbrainz(&self) -> Option<String> {
        let audio = self.audio();
        let (last_audio, _) = audio.last()?;
        let (session1, lead_out): (&[Entry], u32) = match self.audio_end {
            Some(audio_end) => {
                let cut = self
                    .entries
                    .iter()
                    .position(|entry| entry.number > last_audio.number)
                    .unwrap_or(self.entries.len());
                let lead_out = match self.entries.get(cut) {
                    Some(data) if data.data => data.start.checked_sub(SESSION_GAP)?,
                    _ => audio_end,
                };
                (self.entries.get(..cut)?, lead_out)
            }
            None => (self.entries.as_slice(), self.lead_out),
        };
        if session1.is_empty() {
            return None;
        }
        layout::Toc {
            starts: session1.iter().map(|e| u64::from(e.start)).collect(),
            lead_out: u64::from(lead_out),
        }
        .disc_id()
    }
}

/// Sectors as minutes, seconds and frames.
pub fn msf(sectors: u32) -> String {
    let seconds = sectors / SECTORS_PER_SECOND;
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 60,
        seconds % 60,
        sectors % SECTORS_PER_SECOND
    )
}

/// Pure-Rust FIPS 180-4 SHA-1 used solely for CTDB TOCID computation.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0_u32; 80];
        for (slot, word) in w.iter_mut().take(16).zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            let a = w.get(i - 3).copied().unwrap_or(0);
            let b = w.get(i - 8).copied().unwrap_or(0);
            let c = w.get(i - 14).copied().unwrap_or(0);
            let d = w.get(i - 16).copied().unwrap_or(0);
            if let Some(slot) = w.get_mut(i) {
                *slot = (a ^ b ^ c ^ d).rotate_left(1);
            }
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, word) in w.iter().copied().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999_u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1_u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC_u32),
                _ => (b ^ c ^ d, 0xCA62_C1D6_u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    let mut out = [0_u8; 20];
    for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *chunk = word.to_be_bytes();
    }
    out
}

/// Base64 with CTDB/MusicBrainz URL-safe alphabet (`+` -> `.`, `/` -> `_`, `=` -> `-`).
fn ctdb_base64(digest: &[u8; 20]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._";
    let symbol = |idx: u32| {
        ALPHABET
            .get((idx & 63) as usize)
            .map_or('?', |byte| char::from(*byte))
    };
    let mut text = String::with_capacity(28);
    for chunk in digest.chunks(3) {
        let b0 = u32::from(chunk.first().copied().unwrap_or(0));
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let group = (b0 << 16) | (b1 << 8) | b2;
        text.push(symbol(group >> 18));
        text.push(symbol(group >> 12));
        text.push(if chunk.len() > 1 {
            symbol(group >> 6)
        } else {
            '-'
        });
        text.push(if chunk.len() > 2 { symbol(group) } else { '-' });
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(number: u8, start: u32, data: bool) -> Entry {
        Entry {
            number,
            start,
            data,
            pre_emphasis: false,
        }
    }

    fn full_toc_bytes(rows: &[(u8, u8, u8, u8, u8, u8)]) -> Vec<u8> {
        let mut bytes = vec![0, 0, 1, 2];
        for &(session, flags, number, m, s, f) in rows {
            bytes.extend([session, flags, 0, number, 0, 0, 0, 0, m, s, f]);
        }
        let length = (bytes.len() - 2) as u16;
        bytes[..2].copy_from_slice(&length.to_be_bytes());
        bytes
    }

    #[test]
    fn full_table_gives_tracks_flags_and_the_last_lead_out() {
        let mut bytes = full_toc_bytes(&[
            (1, 0x10, 0xA0, 1, 0, 0),
            (1, 0x10, 0xA1, 2, 0, 0),
            (1, 0x10, 0xA2, 10, 2, 0),
            (1, 0x11, 1, 0, 2, 0),
            (1, 0x1A, 2, 5, 2, 10), // DCP (0x2) + 4CH (0x8)
            (2, 0x50, 0xB0, 9, 9, 9),
            (2, 0x14, 0xA1, 3, 0, 0),
            (2, 0x14, 0xA2, 20, 2, 0),
            (2, 0x16, 3, 12, 34, 0), // data (0x4) + DCP (0x2)
        ]);

        let toc = DiscToc::from_full(&bytes).unwrap();
        assert_eq!(toc.lead_out, 90_000);
        assert_eq!(
            toc.entries.iter().map(|e| e.start).collect::<Vec<_>>(),
            [0, 22_510, 56_400]
        );
        assert!(toc.entries[0].pre_emphasis);
        assert!(!toc.digital_copy_permitted(1));
        assert!(!toc.four_channel(1));
        assert!(!toc.entries[1].pre_emphasis);
        assert!(toc.digital_copy_permitted(2));
        assert!(toc.four_channel(2));
        assert!(toc.entries[2].data && !toc.entries[2].pre_emphasis);
        assert!(toc.digital_copy_permitted(3));
        assert!(!toc.four_channel(3));
        // The audio ends where the first session does.
        assert_eq!(toc.audio().last().unwrap().1, 45_000);
        assert_eq!(toc.ctdb(), "0:22510:-56400:90000");

        // Without its last track, it is not the whole table.
        assert!(DiscToc::from_full(&bytes[..bytes.len() - 11]).is_none());
        // Truncated descriptor (non-multiple of 11) is rejected.
        let mut partial = bytes.clone();
        partial.extend([1, 2, 3]);
        let len = (partial.len() - 2) as u16;
        partial[..2].copy_from_slice(&len.to_be_bytes());
        assert!(DiscToc::from_full(&partial).is_none());

        // In one session, the audio runs up to the data.
        for point in bytes[4..].chunks_mut(11) {
            point[0] = 1;
        }
        let toc = DiscToc::from_full(&bytes).unwrap();
        assert_eq!(toc.audio().last().unwrap().1, 56_400);
    }

    #[test]
    fn missing_a2_with_invalid_session_gap_fallback_is_rejected_without_underflow() {
        // Session 1 audio track 2 starts at 02:15:25 (10,000), session 2 data
        // track starts at 03:22:00 (15,000). 15,000 - 11,400 = 3,600 < 10,000!
        let bytes = full_toc_bytes(&[
            (1, 0x10, 0xA0, 1, 0, 0),
            (1, 0x10, 0xA1, 2, 0, 0),
            // Session 1 0xA2 intentionally missing
            (1, 0x10, 1, 0, 2, 0),
            (1, 0x10, 2, 2, 15, 25),
            (2, 0x14, 0xA1, 3, 0, 0),
            (2, 0x14, 0xA2, 5, 0, 0),
            (2, 0x14, 3, 3, 22, 0),
        ]);
        assert!(DiscToc::from_full(&bytes).is_none());

        // Also reject when data.start < SESSION_GAP.
        let tiny = full_toc_bytes(&[
            (1, 0x10, 0xA1, 1, 0, 0),
            (1, 0x10, 1, 0, 2, 0),
            (2, 0x14, 0xA1, 2, 0, 0),
            (2, 0x14, 0xA2, 2, 0, 0),
            (2, 0x14, 2, 1, 0, 0),
        ]);
        assert!(DiscToc::from_full(&tiny).is_none());
    }

    #[test]
    fn invalid_msf_and_interleaved_data_between_audio_are_rejected() {
        // Invalid second == 60
        let bad_sec = full_toc_bytes(&[
            (1, 0x10, 0xA1, 1, 0, 0),
            (1, 0x10, 0xA2, 5, 60, 0),
            (1, 0x10, 1, 0, 2, 0),
        ]);
        assert!(DiscToc::from_full(&bad_sec).is_none());

        // Invalid frame == 75
        let bad_frame = full_toc_bytes(&[
            (1, 0x10, 0xA1, 1, 0, 0),
            (1, 0x10, 0xA2, 5, 0, 75),
            (1, 0x10, 1, 0, 2, 0),
        ]);
        assert!(DiscToc::from_full(&bad_frame).is_none());

        // Interleaved audio -> data -> audio
        let interleaved = DiscToc::checked(
            vec![
                entry(1, 0, false),
                entry(2, 1000, true),
                entry(3, 2000, false),
            ],
            3000,
        );
        assert!(interleaved.is_none());
    }

    #[test]
    fn accurate_rip_id_leaves_the_data_track_out_but_not_its_end() {
        let plain = DiscToc::checked(vec![entry(1, 0, false), entry(2, 1000, false)], 3000);
        assert_eq!(
            plain.unwrap().accurate_rip(),
            // cddb: the digits of seconds 2 and 15, 40 seconds, 2 tracks.
            AccurateRipId {
                tracks: 2,
                id1: 4000,
                id2: 1 + 2000 + 9000,
                cddb: (8 << 24) | (40 << 8) | 2,
            }
        );
        let enhanced = DiscToc::checked(vec![entry(1, 0, false), entry(2, 20_000, true)], 30_000);
        let id = enhanced.unwrap().accurate_rip();
        assert_eq!((id.tracks, id.id1, id.id2), (1, 30_000, 60_001));
        assert_eq!(id.cddb & 0xFF, 2);
    }

    #[test]
    fn data_track_first_leaves_the_audio_whole_and_matches_musicbrainz_submit_url() {
        let toc = DiscToc::checked(
            vec![
                entry(1, 0, true),
                entry(2, 5000, false),
                entry(3, 15_000, false),
            ],
            25_000,
        )
        .unwrap();
        assert_eq!(
            toc.audio(),
            [
                (entry(2, 5000, false), 15_000),
                (entry(3, 15_000, false), 25_000)
            ]
        );
        assert_eq!(toc.hidden_sectors(), 0);
        // MusicBrainz Disc ID includes Session 1 leading data Track 1 and matches
        // `album::musicbrainz_submit_url`!
        let id = toc.musicbrainz().unwrap();
        let expected = layout::Toc {
            starts: vec![0, 5000, 15_000],
            lead_out: 25_000,
        }
        .disc_id()
        .unwrap();
        assert_eq!(id, expected);
        let url = crate::album::musicbrainz_submit_url(&toc).unwrap();
        assert!(url.contains(&format!("id={id}&tracks=3&toc=1+3+25150+150+5150+15150")));
    }

    #[test]
    fn table_out_of_order_is_refused() {
        assert!(DiscToc::checked(vec![entry(1, 10, false), entry(2, 5, false)], 20).is_none());
        assert!(DiscToc::checked(vec![entry(1, 10, false)], 10).is_none());
        assert!(DiscToc::checked(vec![], 10).is_none());
        assert!(DiscToc::from_full(&[0, 200, 1]).is_none());
    }

    #[test]
    fn sha1_matches_nist_vectors_and_ctdb_id_is_28_chars() {
        let hex = |d: [u8; 20]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );

        let toc = DiscToc::checked(vec![entry(1, 0, false), entry(2, 400, false)], 803).unwrap();
        let id = toc.ctdb_id().unwrap();
        assert_eq!(id.len(), 28);
        assert!(id.ends_with('-'));
        assert!(
            id.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        );
    }
}
