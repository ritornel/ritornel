//! AccurateRip: checksums of other people's rips of the same disc.
//!
//! Two sums are in use. The first (v1) loses the high bits of its products,
//! so an error in them can pass; the second (v2) folds them back in. The
//! database keeps both kinds in one field and does not say which one an entry
//! is, so a rip is compared by both.
//!
//! The same album is often pressed more than once, with its audio shifted by
//! some samples. Each entry also carries a short sum of one sector (the
//! probe), which finds the shift without summing every track at every one.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::toc::{AccurateRipId, SECTOR_SAMPLES};

/// The sectors at each end of a disc that no sum covers, since many drives
/// cannot read them.
const EDGE: usize = 5 * SECTOR_SAMPLES;
/// The sector of each track that the probe is of.
const PROBE_SECTOR: usize = 450;
/// The furthest shift looked for, and the furthest a drive can be off and still
/// be checked: just under what the ends leave out.
pub const REACH: usize = EDGE - 1;

/// Parsed AccurateRip database reply: one [`Pressing`] per block.
pub type Reply = Vec<Pressing>;

/// What the database holds for one track of one pressing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// How many people's rips gave this sum.
    pub confidence: u8,
    pub sum: u32,
    pub probe: u32,
}

/// One pressing the database knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pressing {
    pub tracks: Vec<Entry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sums {
    pub v1: u32,
    pub v2: u32,
}

/// A track found in the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Match {
    /// Combined matching confidence (deduplicated when v1 and v2 hashes coincide).
    pub confidence: u32,
    /// Highest sum version that agreed (2 if v2 matched, otherwise 1).
    pub version: u8,
    /// How many samples this disc's audio is behind the pressing's: 0 for the
    /// same pressing, or one with the same shift.
    pub shift: i32,
    /// Confidence of entries matching the v1 sum.
    pub v1_confidence: u32,
    /// Confidence of entries matching the v2 sum.
    pub v2_confidence: u32,
    /// Total confidence across all pressings in the DB reply for this track.
    pub total_submissions: u32,
    /// Whether the v1 checksum matched.
    pub matched_v1: bool,
    /// Whether the v2 checksum matched.
    pub matched_v2: bool,
    /// The actual checksum that matched (at `shift` for cross-pressing).
    pub matched_crc: u32,
}

/// Where a track lies on its disc, which decides what its sums leave out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub first: bool,
    pub last: bool,
}

/// Where the database keeps a disc.
pub fn url(id: AccurateRipId) -> String {
    format!(
        "https://www.accuraterip.com/accuraterip/{:x}/{:x}/{:x}/dBAR-{:03}-{:08x}-{:08x}-{:08x}.bin",
        id.id1 & 15,
        (id.id1 >> 4) & 15,
        (id.id1 >> 8) & 15,
        id.tracks,
        id.id1,
        id.id2,
        id.cddb
    )
}

/// Reads a reply: one block for each pressing. A block for another disc, or
/// one cut short, ends it.
pub fn parse(reply: &[u8], id: AccurateRipId) -> Reply {
    let mut pressings = Vec::new();
    let mut rest = reply;
    while let Some((head, body)) = rest.split_first_chunk::<13>() {
        let word = |at: usize| word(head, at);
        if head[0] != id.tracks || word(1) != id.id1 || word(5) != id.id2 || word(9) != id.cddb {
            break;
        }
        let length = usize::from(id.tracks) * 9;
        let Some((entries, next)) = body.split_at_checked(length) else {
            break;
        };
        pressings.push(Pressing {
            tracks: entries
                .as_chunks::<9>()
                .0
                .iter()
                .map(|entry| Entry {
                    confidence: entry[0],
                    sum: self::word(entry, 1),
                    probe: self::word(entry, 5),
                })
                .collect(),
        });
        rest = next;
    }
    pressings
}

fn word(bytes: &[u8], at: usize) -> u32 {
    bytes
        .get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map_or(0, u32::from_le_bytes)
}

/// Both sums of a track, taken as its samples come: each sample, left and
/// right as one number of 32 bits, times its place in the track counted from 1.
#[derive(Debug)]
pub struct Summing {
    from: usize,
    to: usize,
    at: usize,
    low: u32,
    high: u32,
}

/// The part of a track of this many samples that its sums cover.
pub fn covered(length: usize, place: Place) -> Range<usize> {
    let from = if place.first { EDGE - 1 } else { 0 };
    let to = length.saturating_sub(if place.last { EDGE } else { 0 });
    from.min(to)..to
}

impl Summing {
    pub fn new(length: usize, place: Place) -> Self {
        let covered = covered(length, place);
        Self {
            from: covered.start,
            to: covered.end,
            at: 0,
            low: 0,
            high: 0,
        }
    }

    pub fn feed(&mut self, samples: &[u32]) {
        let skip = self.from.saturating_sub(self.at);
        let take = self.to.saturating_sub(self.at);
        for (place, sample) in (self.at as u64 + 1..).zip(samples).take(take).skip(skip) {
            let product = u64::from(*sample) * place;
            self.low = self.low.wrapping_add(product as u32);
            self.high = self.high.wrapping_add((product >> 32) as u32);
        }
        self.at += samples.len();
    }

    pub fn sums(&self) -> Sums {
        Sums {
            v1: self.low,
            v2: self.low.wrapping_add(self.high),
        }
    }
}

/// The shifts at which this track's probe is one the database holds. `track`
/// carries [`REACH`] more samples at each end than the track has.
pub fn shifts(track: &[u32], number: usize, pressings: &[Pressing]) -> Vec<i32> {
    let probes: Vec<u32> = pressings
        .iter()
        .filter_map(|pressing| pressing.tracks.get(number))
        .filter(|entry| entry.confidence > 0 && entry.probe != 0)
        .map(|entry| entry.probe)
        .collect();
    let start = PROBE_SECTOR * SECTOR_SAMPLES;
    // A track too short to hold the probe's sector has none.
    let Some(window) = track
        .get(start..start + 2 * REACH + SECTOR_SAMPLES)
        .filter(|_| track.len() >= start + SECTOR_SAMPLES + 2 * REACH && !probes.is_empty())
    else {
        return Vec::new();
    };
    let sum = |sector: &[u32]| {
        (1_u32..).zip(sector).fold(0_u32, |sum, (at, sample)| {
            sum.wrapping_add(sample.wrapping_mul(at))
        })
    };
    window
        .windows(SECTOR_SAMPLES)
        .zip(-(REACH as i32)..)
        .filter(|(sector, _)| probes.contains(&sum(sector)))
        .map(|(_, shift)| shift)
        .collect()
}

/// The best match of a track's sums, taken at one shift, among the pressings.
/// Entries with the same sum are the same audio, and their counts add up.
pub fn find(sums: Sums, number: usize, shift: i32, pressings: &[Pressing]) -> Option<Match> {
    // A silent track sums to 0, which is also what an empty entry holds.
    if sums.v1 == 0 && sums.v2 == 0 {
        return None;
    }
    let of = |sum: u32| -> u32 {
        pressings
            .iter()
            .filter_map(|pressing| pressing.tracks.get(number))
            .filter(|entry| entry.sum == sum)
            .fold(0_u32, |acc, entry| {
                acc.saturating_add(u32::from(entry.confidence))
            })
    };
    let total_submissions = pressings
        .iter()
        .filter_map(|pressing| pressing.tracks.get(number))
        .fold(0_u32, |acc, entry| {
            acc.saturating_add(u32::from(entry.confidence))
        });
    let (v1_confidence, v2_confidence) = (of(sums.v1), of(sums.v2));
    let matched_v1 = v1_confidence > 0;
    let matched_v2 = v2_confidence > 0;
    if !matched_v1 && !matched_v2 {
        return None;
    }
    let confidence = if sums.v1 == sums.v2 {
        v1_confidence
    } else {
        v1_confidence.saturating_add(v2_confidence)
    };
    let (version, matched_crc) = if matched_v2 {
        (2, sums.v2)
    } else {
        (1, sums.v1)
    };
    Some(Match {
        confidence,
        version,
        shift,
        v1_confidence,
        v2_confidence,
        total_submissions,
        matched_v1,
        matched_v2,
        matched_crc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Samples that repeat nowhere within a track.
    fn noise(length: usize) -> Vec<u32> {
        let mut x = 0x2545_F491_u32;
        (0..length)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x
            })
            .collect()
    }

    const MIDDLE: Place = Place {
        first: false,
        last: false,
    };

    /// A track's sums, fed in uneven pieces.
    fn sums(track: &[u32], place: Place) -> Sums {
        let mut summing = Summing::new(track.len(), place);
        for piece in track.chunks(1000) {
            summing.feed(piece);
        }
        summing.sums()
    }

    #[test]
    fn sums_follow_their_definition() {
        let sums = sums(&[0xFFFF_FFFF, 2, 0x8000_0000], MIDDLE);
        // 0xFFFFFFFF×1 + 2×2 + 0x80000000×3, whose last product carries 1.
        assert_eq!(sums.v1, 0x8000_0003);
        assert_eq!(sums.v2, 0x8000_0004);
    }

    #[test]
    fn ends_of_the_disc_are_left_out() {
        let track = noise(20 * SECTOR_SAMPLES);
        let place = Place {
            first: true,
            last: true,
        };
        let whole = sums(&track, place);
        let mut damaged = track.clone();
        damaged[EDGE - 2] ^= 1;
        let end = damaged.len() - EDGE;
        damaged[end] ^= 1;
        assert_eq!(sums(&damaged, place), whole);
        damaged[EDGE - 1] ^= 1;
        assert_ne!(sums(&damaged, place), whole);
    }

    #[test]
    fn shifted_pressing_is_found() {
        let length = 500 * SECTOR_SAMPLES;
        let around = noise(length + 2 * REACH);
        let shift = -667_i32;
        let from = (REACH as i32 + shift) as usize;
        let other = &around[from..from + length];
        let probe = &other[PROBE_SECTOR * SECTOR_SAMPLES..][..SECTOR_SAMPLES];
        let other_sums = sums(other, MIDDLE);
        let entry = Entry {
            confidence: 7,
            sum: other_sums.v2,
            probe: sums(probe, MIDDLE).v1,
        };
        let pressings = [Pressing {
            tracks: vec![entry],
        }];
        assert_eq!(shifts(&around, 0, &pressings), [shift]);
        let own = sums(&around[REACH..REACH + length], MIDDLE);
        assert_eq!(find(own, 0, 0, &pressings), None);
        assert_eq!(
            find(other_sums, 0, shift, &pressings),
            Some(Match {
                confidence: 7,
                version: 2,
                shift,
                v1_confidence: 0,
                v2_confidence: 7,
                total_submissions: 7,
                matched_v1: false,
                matched_v2: true,
                matched_crc: other_sums.v2,
            })
        );
    }

    #[test]
    fn separated_v1_and_v2_confidence_and_no_double_counting_when_equal() {
        let pressings = [
            Pressing {
                tracks: vec![Entry {
                    confidence: 5,
                    sum: 0x1111_1111,
                    probe: 1,
                }],
            },
            Pressing {
                tracks: vec![Entry {
                    confidence: 12,
                    sum: 0x2222_2222,
                    probe: 1,
                }],
            },
            Pressing {
                tracks: vec![Entry {
                    confidence: 3,
                    sum: 0x9999_9999,
                    probe: 1,
                }],
            },
        ];
        let both = find(
            Sums {
                v1: 0x1111_1111,
                v2: 0x2222_2222,
            },
            0,
            0,
            &pressings,
        )
        .unwrap();
        assert_eq!(both.v1_confidence, 5);
        assert_eq!(both.v2_confidence, 12);
        assert_eq!(both.confidence, 17);
        assert_eq!(both.total_submissions, 20);
        assert!(both.matched_v1 && both.matched_v2);
        assert_eq!(both.version, 2);
        assert_eq!(both.matched_crc, 0x2222_2222);

        // When v1 == v2, confidence must NOT be double-counted.
        let equal = find(
            Sums {
                v1: 0x1111_1111,
                v2: 0x1111_1111,
            },
            0,
            0,
            &pressings,
        )
        .unwrap();
        assert_eq!(equal.confidence, 5);
        assert_eq!(equal.v1_confidence, 5);
        assert_eq!(equal.v2_confidence, 5);
    }

    #[test]
    fn reply_is_read_until_another_disc() {
        let id = AccurateRipId {
            tracks: 1,
            id1: 1,
            id2: 2,
            cddb: 3,
        };
        let block = |id1: u32| {
            let mut block = vec![1];
            block.extend(id1.to_le_bytes());
            block.extend([2, 0, 0, 0, 3, 0, 0, 0]);
            block.extend([9, 0xAA, 0, 0, 0, 0xBB, 0, 0, 0]);
            block
        };
        let mut reply = block(1);
        reply.extend(block(1));
        reply.extend(block(5));
        let pressings = parse(&reply, id);
        assert_eq!(pressings.len(), 2);
        assert_eq!(
            pressings[0].tracks,
            [Entry {
                confidence: 9,
                sum: 0xAA,
                probe: 0xBB
            }]
        );
        assert!(parse(&reply[..15], id).is_empty());
    }

    #[test]
    fn silent_track_matches_nothing() {
        let pressings = [Pressing {
            tracks: vec![Entry {
                confidence: 3,
                sum: 0,
                probe: 0,
            }],
        }];
        assert_eq!(find(Sums { v1: 0, v2: 0 }, 0, 0, &pressings), None);
    }
}
