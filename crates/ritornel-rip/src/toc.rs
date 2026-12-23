//! A disc's table of contents, and the IDs worked out from it.

use std::collections::BTreeMap;

use ritornel_domain::layout;
use serde::Serialize;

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

/// One entry of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub number: u8,
    /// Its first sector, counted from the end of the lead-in.
    pub start: u32,
    pub data: bool,
    /// The treble was boosted in mastering, and a player is asked to cut it.
    pub pre_emphasis: bool,
    pub copy_permitted: bool,
}

/// What a disc says it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscToc {
    /// Every track, data tracks too, in order.
    pub entries: Vec<Entry>,
    /// The lead-out of the last session.
    pub lead_out: u32,
    /// Where the audio ends, if a session of data comes after its own.
    pub audio_end: Option<u32>,
}

/// The three numbers AccurateRip files a disc under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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
        let length = usize::from(u16::from_be_bytes([*bytes.first()?, *bytes.get(1)?])) + 2;
        let points = bytes.get(4..length.min(bytes.len()))?;
        let mut entries: Vec<(u8, Entry)> = Vec::new();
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
            let at = (u32::from(minute) * 60 + u32::from(second)) * SECTORS_PER_SECOND
                + u32::from(frame);
            match number {
                1..=99 => entries.push((
                    session,
                    Entry {
                        number,
                        start: at.checked_sub(LEAD_IN)?,
                        data: flags & 0b0100 != 0,
                        pre_emphasis: flags & 0b0101 == 0b0001,
                        copy_permitted: flags & 0b0010 != 0,
                    },
                )),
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
        let audio_end = entries.windows(2).rev().find_map(|pair| match pair {
            [(own, audio), (other, data)] if own != other && !audio.data && data.data => {
                let end = lead_outs.get(own).copied();
                end.filter(|end| (audio.start + 1..=data.start).contains(end))
                    .or(data.start.checked_sub(SESSION_GAP))
            }
            _ => None,
        });
        let (_, lead_out) = lead_outs.pop_last()?;
        let entries = entries.into_iter().map(|(_, entry)| entry).collect();
        let toc = Self::checked(entries, lead_out).filter(|_| whole)?;
        Some(Self { audio_end, ..toc })
    }

    /// A table a disc can have: at least one track, each after the last.
    pub fn checked(entries: Vec<Entry>, lead_out: u32) -> Option<Self> {
        let rising = entries
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if a.start < b.start && a.number < b.number));
        let ends = entries.last().is_some_and(|last| last.start < lead_out);
        (rising && ends).then_some(Self {
            entries,
            lead_out,
            audio_end: None,
        })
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

    /// The MusicBrainz disc ID, which is of the audio session alone. Its end is
    /// taken to be a session's gap before the data, wherever it is.
    pub fn musicbrainz(&self) -> Option<String> {
        let audio = self.audio();
        let (last, end) = audio.last()?;
        let data = self.entries.iter().find(|entry| entry.number > last.number);
        let end = match data.filter(|_| self.audio_end.is_some()) {
            Some(data) => data.start.checked_sub(SESSION_GAP)?,
            None => *end,
        };
        layout::Toc {
            starts: audio.iter().map(|(e, _)| u64::from(e.start)).collect(),
            lead_out: u64::from(end),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(number: u8, start: u32, data: bool) -> Entry {
        Entry {
            number,
            start,
            data,
            pre_emphasis: false,
            copy_permitted: false,
        }
    }

    #[test]
    fn full_table_gives_tracks_flags_and_the_last_lead_out() {
        let mut bytes = vec![0, 0, 1, 2];
        for (session, flags, number, m, s, f) in [
            (1, 0x10, 0xA0, 1, 0, 0),
            (1, 0x10, 0xA1, 2, 0, 0),
            (1, 0x10, 0xA2, 10, 2, 0),
            (1, 0x11, 1, 0, 2, 0),
            (1, 0x12, 2, 5, 2, 10),
            (2, 0x50, 0xB0, 9, 9, 9),
            (2, 0x14, 0xA1, 3, 0, 0),
            (2, 0x14, 0xA2, 20, 2, 0),
            (2, 0x14, 3, 12, 34, 0),
        ] {
            bytes.extend([session, flags, 0, number, 0, 0, 0, 0, m, s, f]);
        }
        let length = (bytes.len() - 2) as u16;
        bytes[..2].copy_from_slice(&length.to_be_bytes());

        let toc = DiscToc::from_full(&bytes).unwrap();
        assert_eq!(toc.lead_out, 90_000);
        assert_eq!(
            toc.entries.iter().map(|e| e.start).collect::<Vec<_>>(),
            [0, 22_510, 56_400]
        );
        assert!(toc.entries[0].pre_emphasis);
        assert!(toc.entries[1].copy_permitted && !toc.entries[1].pre_emphasis);
        assert!(toc.entries[2].data && !toc.entries[2].pre_emphasis);
        // The audio ends where the first session does.
        assert_eq!(toc.audio().last().unwrap().1, 45_000);
        assert_eq!(toc.ctdb(), "0:22510:-56400:90000");

        // Without its last track, it is not the whole table.
        assert!(DiscToc::from_full(&bytes[..bytes.len() - 11]).is_none());
        // In one session, the audio runs up to the data.
        for point in bytes[4..].chunks_mut(11) {
            point[0] = 1;
        }
        let toc = DiscToc::from_full(&bytes).unwrap();
        assert_eq!(toc.audio().last().unwrap().1, 56_400);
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
    fn data_track_first_leaves_the_audio_whole() {
        let toc = DiscToc::checked(vec![entry(1, 0, true), entry(2, 5000, false)], 9000).unwrap();
        assert_eq!(toc.audio(), [(entry(2, 5000, false), 9000)]);
        assert_eq!(toc.hidden_sectors(), 0);
    }

    #[test]
    fn table_out_of_order_is_refused() {
        assert!(DiscToc::checked(vec![entry(1, 10, false), entry(2, 5, false)], 20).is_none());
        assert!(DiscToc::checked(vec![entry(1, 10, false)], 10).is_none());
        assert!(DiscToc::checked(vec![], 10).is_none());
        assert!(DiscToc::from_full(&[0, 200, 1]).is_none());
    }
}
