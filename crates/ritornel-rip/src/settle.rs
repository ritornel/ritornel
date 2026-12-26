//! Deciding what a sector holds from several readings that disagree.

use std::collections::HashMap;

use crate::toc::{SECTOR_BYTES, SECTOR_SAMPLES};

/// One reading of a sector that did not settle at once.
#[derive(Debug, Clone)]
pub struct Reading {
    pub audio: Vec<u8>,
    /// The drive's error pointers. `None` if it gives none.
    pub c2: Option<Vec<u8>>,
}

impl Reading {
    /// Whether the drive says this sample, of four bytes, is wrong.
    fn flagged(&self, sample: usize) -> bool {
        sample_flagged(self.c2.as_deref(), sample)
    }

    fn clean(&self) -> bool {
        c2_is_clean(self.c2.as_deref())
    }
}

fn sample_flagged(c2: Option<&[u8]>, sample: usize) -> bool {
    c2.is_some_and(|c2| {
        c2.get(sample / 2).is_some_and(|byte| {
            let bits = if sample.is_multiple_of(2) {
                byte >> 4
            } else {
                byte & 15
            };
            bits != 0
        })
    })
}

fn c2_is_clean(c2: Option<&[u8]>) -> bool {
    c2.is_none_or(|c2| c2.iter().all(|b| *b == 0))
}

fn hash128(bytes: &[u8]) -> [u8; 16] {
    let digest = blake3::hash(bytes);
    digest
        .as_bytes()
        .first_chunk::<16>()
        .copied()
        .unwrap_or([0; 16])
}

/// How sure the readings of a sector make it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every sample was read the same often enough, and a whole reading with
    /// no error flagged says the same.
    Agreed(Vec<u8>),
    /// Every sample was, though never all of them at once.
    Voted(Vec<u8>),
    /// The best that can be made of it, and how many samples are in doubt.
    Doubtful(Vec<u8>, usize),
}

/// Exact vote histogram for one 4-byte stereo sample.
///
/// Inline for 0 or 1 distinct value (zero heap allocations for every agreeing
/// sample) and exact `Vec` for multiple distinct values, eliminating all
/// eviction error inside the bounded 16-sector active batch.
#[derive(Debug, Clone, Default)]
enum ExactHist {
    #[default]
    Empty,
    One([u8; 4], u16),
    Many(Vec<([u8; 4], u16)>),
}

impl ExactHist {
    fn add(&mut self, value: [u8; 4]) {
        match self {
            Self::Empty => *self = Self::One(value, 1),
            Self::One(prev, count) => {
                if *prev == value {
                    *count = count.saturating_add(1);
                } else {
                    *self = Self::Many(vec![(*prev, *count), (value, 1)]);
                }
            }
            Self::Many(entries) => {
                for (entry_val, count) in entries.iter_mut() {
                    if *entry_val == value {
                        *count = count.saturating_add(1);
                        return;
                    }
                }
                entries.push((value, 1));
            }
        }
    }

    fn best(&self) -> Option<([u8; 4], usize, usize)> {
        match self {
            Self::Empty => None,
            Self::One(value, count) => Some((*value, usize::from(*count), 0)),
            Self::Many(entries) => {
                let mut best: Option<([u8; 4], u16)> = None;
                let mut second: u16 = 0;
                for &(val, count) in entries {
                    let better = match best {
                        None => true,
                        Some((b_val, b_cnt)) => count > b_cnt || (count == b_cnt && val < b_val),
                    };
                    if better {
                        if let Some((_, prev_cnt)) = best {
                            second = second.max(prev_cnt);
                        }
                        best = Some((val, count));
                    } else {
                        second = second.max(count);
                    }
                }
                best.map(|(val, first)| (val, usize::from(first), usize::from(second)))
            }
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::Empty | Self::One(..) => 0,
            Self::Many(entries) => entries.capacity() * std::mem::size_of::<([u8; 4], u16)>(),
        }
    }
}

/// Exact incremental per-sample voting accumulator for one sector.
///
/// Within a bounded active window (`<= 16` sectors, `<= 62` total readings),
/// every sample stores exact counts with zero eviction error while keeping
/// worst-case memory strictly under 10 MiB even if every sample disagrees on
/// every pass.
#[derive(Debug, Clone)]
pub struct SectorAccumulator {
    unflagged: Vec<ExactHist>,
    flagged: Vec<ExactHist>,
    /// Distinct BLAKE3-128 hashes of clean (zero-C2 or blind) readings.
    clean_hashes: Vec<[u8; 16]>,
    /// First hash observed where C2 was explicitly present and all-zero.
    c2_zero_first: Option<[u8; 16]>,
    /// True once two explicitly zero-C2 readings of this sector disagreed.
    c2_silent_conflict: bool,
    readings: u32,
}

impl Default for SectorAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl SectorAccumulator {
    pub fn new() -> Self {
        Self {
            unflagged: vec![ExactHist::Empty; SECTOR_SAMPLES],
            flagged: vec![ExactHist::Empty; SECTOR_SAMPLES],
            clean_hashes: Vec::new(),
            c2_zero_first: None,
            c2_silent_conflict: false,
            readings: 0,
        }
    }

    /// Feeds one independent reading into the accumulator. Returns `true` if
    /// this reading revealed a silent C2 disagreement (two zero-C2 readings of
    /// the same sector with differing PCM bytes).
    pub fn add_reading(&mut self, audio: &[u8], c2: Option<&[u8]>) -> bool {
        if audio.len() != SECTOR_BYTES {
            return false;
        }
        self.readings = self.readings.saturating_add(1);
        let mut silent_c2_conflict = false;
        if c2_is_clean(c2) {
            let digest = hash128(audio);
            if !self.clean_hashes.contains(&digest) {
                self.clean_hashes.push(digest);
            }
            if c2.is_some() {
                match self.c2_zero_first {
                    None => self.c2_zero_first = Some(digest),
                    Some(first) if first != digest => {
                        self.c2_silent_conflict = true;
                        silent_c2_conflict = true;
                    }
                    Some(_) => {}
                }
            }
        }
        for (sample, chunk) in audio.as_chunks::<4>().0.iter().enumerate() {
            if sample_flagged(c2, sample) {
                if let Some(hist) = self.flagged.get_mut(sample) {
                    hist.add(*chunk);
                }
            } else if let Some(hist) = self.unflagged.get_mut(sample) {
                hist.add(*chunk);
            }
        }
        silent_c2_conflict
    }

    pub fn readings(&self) -> u32 {
        self.readings
    }

    pub fn has_silent_c2_disagreement(&self) -> bool {
        self.c2_silent_conflict
    }

    /// Approximate heap + struct memory footprint in bytes.
    pub fn memory_bytes(&self) -> usize {
        let hist_heap: usize = self
            .unflagged
            .iter()
            .chain(&self.flagged)
            .map(ExactHist::heap_bytes)
            .sum();
        std::mem::size_of::<Self>()
            + (self.unflagged.capacity() + self.flagged.capacity())
                * std::mem::size_of::<ExactHist>()
            + hist_heap
            + self.clean_hashes.capacity() * std::mem::size_of::<[u8; 16]>()
    }

    /// Evaluates the current consensus outcome with the required `enough` votes.
    pub fn outcome(&self, enough: usize) -> Outcome {
        let mut audio = Vec::with_capacity(SECTOR_BYTES);
        let mut doubtful = 0;
        for sample in 0..SECTOR_SAMPLES {
            let unflagged = self.unflagged.get(sample).and_then(ExactHist::best);
            let (best, sure) = match unflagged {
                Some((best, first, second)) => (best, wins(first, second, enough)),
                None => (
                    self.flagged
                        .get(sample)
                        .and_then(ExactHist::best)
                        .map_or([0; 4], |(best, ..)| best),
                    false,
                ),
            };
            audio.extend_from_slice(&best);
            doubtful += usize::from(!sure);
        }
        if doubtful > 0 {
            return Outcome::Doubtful(audio, doubtful);
        }
        let digest = hash128(&audio);
        if self.clean_hashes.contains(&digest) {
            Outcome::Agreed(audio)
        } else {
            Outcome::Voted(audio)
        }
    }
}

/// Whether a count wins: it is enough, and at least twice the next.
fn wins(first: usize, second: usize, enough: usize) -> bool {
    first >= enough && first >= second * 2
}

/// The commonest value and how often it and the next commonest came.
fn count<T: Eq + std::hash::Hash + Ord + Copy>(
    values: impl Iterator<Item = T>,
) -> Option<(T, usize, usize)> {
    let mut counts: HashMap<T, usize> = HashMap::new();
    for value in values {
        *counts.entry(value).or_default() += 1;
    }
    let mut counts: Vec<(T, usize)> = counts.into_iter().collect();
    // By count, and among equals by value, so the answer is always the same.
    counts.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let (value, first) = *counts.first()?;
    Some((value, first, counts.get(1).map_or(0, |(_, n)| *n)))
}

/// Settles a sector. `enough` is how many readings must agree.
pub fn settle(readings: &[Reading], enough: usize) -> Outcome {
    // A sample is taken only from readings that do not flag it, if there are
    // any: a flagged one holds whatever the drive made up to hide the gap.
    let mut audio = Vec::with_capacity(SECTOR_BYTES);
    let mut doubtful = 0;
    for sample in 0..SECTOR_BYTES / 4 {
        let value = |r: &Reading| -> Option<[u8; 4]> {
            r.audio.get(sample * 4..sample * 4 + 4)?.try_into().ok()
        };
        let good = readings.iter().filter(|r| !r.flagged(sample));
        let (best, sure) = match count(good.filter_map(value)) {
            Some((best, first, second)) => (best, wins(first, second, enough)),
            None => (
                count(readings.iter().filter_map(value)).map_or([0; 4], |(best, ..)| best),
                false,
            ),
        };
        audio.extend(best);
        doubtful += usize::from(!sure);
    }
    if doubtful > 0 {
        return Outcome::Doubtful(audio, doubtful);
    }
    if readings.iter().any(|r| r.clean() && r.audio == audio) {
        Outcome::Agreed(audio)
    } else {
        Outcome::Voted(audio)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::C2_BYTES;

    fn reading(audio: &[u8], wrong: &[usize], flag: bool) -> Reading {
        let mut reading = Reading {
            audio: audio.to_vec(),
            c2: Some(vec![0; C2_BYTES]),
        };
        for byte in wrong {
            reading.audio[*byte] ^= 0x5A;
            if flag {
                reading.c2.as_mut().unwrap()[byte / 8] |= 0x80 >> (byte % 8);
            }
        }
        reading
    }

    fn audio() -> Vec<u8> {
        (0..SECTOR_BYTES).map(|n| (n * 7) as u8).collect()
    }

    fn accumulate(readings: &[Reading], enough: usize) -> Outcome {
        let mut acc = SectorAccumulator::new();
        for r in readings {
            acc.add_reading(&r.audio, r.c2.as_deref());
        }
        acc.outcome(enough)
    }

    #[test]
    fn enough_clean_readings_that_agree_settle_it() {
        let audio = audio();
        let good = reading(&audio, &[], false);
        assert_eq!(
            settle(&vec![good.clone(); 3], 3),
            Outcome::Agreed(audio.clone())
        );
        assert_eq!(
            accumulate(&vec![good.clone(); 3], 3),
            Outcome::Agreed(audio.clone())
        );
        assert!(matches!(
            settle(&vec![good.clone(); 2], 3),
            Outcome::Doubtful(..)
        ));
        assert!(matches!(
            accumulate(&vec![good; 2], 3),
            Outcome::Doubtful(..)
        ));
    }

    #[test]
    fn readings_each_flagged_somewhere_else_settle_it_together() {
        let audio = audio();
        let readings: Vec<Reading> = (0..4)
            .map(|n| reading(&audio, &[n * 400, n * 400 + 1], true))
            .collect();
        assert_eq!(settle(&readings, 3), Outcome::Voted(audio.clone()));
        assert_eq!(accumulate(&readings, 3), Outcome::Voted(audio));
    }

    #[test]
    fn unflagged_error_loses_to_twice_as_many() {
        let audio = audio();
        let good = reading(&audio, &[], false);
        let bad = reading(&audio, &[100], false);
        let mut readings = vec![bad.clone(), bad, good.clone(), good.clone(), good.clone()];
        assert!(matches!(settle(&readings, 3), Outcome::Doubtful(_, 1)));
        assert!(matches!(accumulate(&readings, 3), Outcome::Doubtful(_, 1)));
        readings.push(good);
        assert_eq!(settle(&readings, 3), Outcome::Agreed(audio.clone()));
        assert_eq!(accumulate(&readings, 3), Outcome::Agreed(audio));
    }

    #[test]
    fn sample_flagged_every_time_stays_in_doubt() {
        let audio = audio();
        let readings = vec![reading(&audio, &[8], true); 10];
        let Outcome::Doubtful(best, 1) = settle(&readings, 3) else {
            panic!("a sample no reading was sure of was settled");
        };
        assert_eq!(best[12..], audio[12..]);
        assert_eq!(accumulate(&readings, 3), Outcome::Doubtful(best, 1));
    }

    #[test]
    fn whole_sector_read_wrong_often_does_not_outvote_its_samples() {
        let wrong = reading(&[42; SECTOR_BYTES], &[], false);
        let mut readings = vec![wrong; 5];
        // Each is wrong in a place of its own, and right in all others.
        readings.extend((0..8).map(|at| reading(&[0; SECTOR_BYTES], &[at * 4], false)));
        let Outcome::Doubtful(audio, _) = settle(&readings, 5) else {
            panic!("it was settled");
        };
        assert_eq!(audio, [0; SECTOR_BYTES]);
        let Outcome::Doubtful(acc_audio, _) = accumulate(&readings, 5) else {
            panic!("accumulator settled");
        };
        assert_eq!(acc_audio, [0; SECTOR_BYTES]);
    }

    #[test]
    fn accumulator_detects_silent_c2_conflict_and_bounds_memory() {
        let audio = audio();
        let mut acc = SectorAccumulator::new();
        let r1 = reading(&audio, &[], false);
        let r2 = reading(&audio, &[16], false);
        assert!(!acc.add_reading(&r1.audio, r1.c2.as_deref()));
        assert!(acc.add_reading(&r2.audio, r2.c2.as_deref()));
        assert!(acc.has_silent_c2_disagreement());

        // Feeding 42 completely noisy readings across a sector keeps memory
        // strictly bounded well under 256 KiB per sector (< 16 MiB across 64).
        for i in 0..42_u32 {
            let mut noisy = audio.clone();
            noisy[0..4].copy_from_slice(&i.to_le_bytes());
            acc.add_reading(&noisy, None);
        }
        assert!(acc.memory_bytes() < 64 * 1024);
    }

    #[test]
    fn exact_voting_never_certifies_minority_under_crowded_candidates() {
        // Counterexample: ABCDEF + 6x GA + BBBB (A=7, G=6, B=5, enough=5).
        // Must stay Doubtful with A as best sample — NEVER certifying B!
        let base = audio();
        let sample_with = |tag: u8| -> Reading {
            let mut buf = base.clone();
            buf[0..4].copy_from_slice(&[tag, 0, 0, 0]);
            Reading {
                audio: buf,
                c2: None,
            }
        };
        let mut sequence = Vec::new();
        for tag in *b"ABCDEF" {
            sequence.push(sample_with(tag));
        }
        for _ in 0..6 {
            sequence.push(sample_with(b'G'));
            sequence.push(sample_with(b'A'));
        }
        for _ in 0..4 {
            sequence.push(sample_with(b'B'));
        }
        let expected_settle = settle(&sequence, 5);
        let acc_outcome = accumulate(&sequence, 5);
        assert_eq!(acc_outcome, expected_settle);
        let Outcome::Doubtful(best, doubtful) = acc_outcome else {
            panic!("expected Doubtful, got {acc_outcome:?}");
        };
        assert_eq!(doubtful, 1);
        assert_eq!(&best[0..4], &[b'A', 0, 0, 0]);
    }

    #[test]
    fn worst_case_active_window_stays_strictly_under_ten_mib() {
        const ACTIVE_SECTORS: usize = crate::extract::MAX_ACTIVE_SUSPECT_SECTORS;
        const READINGS: u32 = crate::extract::MAX_REREADS + 2;
        const LIMIT: usize = 10 * 1024 * 1024;
        assert_eq!(ACTIVE_SECTORS, 16);
        assert_eq!(READINGS, 62);

        let mut accs = vec![SectorAccumulator::new(); ACTIVE_SECTORS];
        let mut buf = vec![0_u8; SECTOR_BYTES];
        for r in 0..READINGS {
            for s in 0..SECTOR_SAMPLES {
                let val = (r << 16) | (s as u32);
                buf[s * 4..s * 4 + 4].copy_from_slice(&val.to_le_bytes());
            }
            for acc in &mut accs {
                acc.add_reading(&buf, None);
            }
        }

        let exact_total: usize = std::mem::size_of_val(&accs)
            + accs.capacity() * std::mem::size_of::<SectorAccumulator>()
            + accs
                .iter()
                .map(|acc| {
                    let hist_heap: usize = acc
                        .unflagged
                        .iter()
                        .chain(&acc.flagged)
                        .map(|h| match h {
                            ExactHist::Empty | ExactHist::One(..) => 0,
                            ExactHist::Many(entries) => {
                                entries.capacity() * std::mem::size_of::<([u8; 4], u16)>()
                            }
                        })
                        .sum();
                    (acc.unflagged.capacity() + acc.flagged.capacity())
                        * std::mem::size_of::<ExactHist>()
                        + hist_heap
                        + acc.clean_hashes.capacity() * std::mem::size_of::<[u8; 16]>()
                })
                .sum::<usize>();
        let reported_total: usize = accs.iter().map(SectorAccumulator::memory_bytes).sum();
        assert!(
            exact_total < LIMIT,
            "worst-case 16x62 active window used {exact_total} bytes (limit {LIMIT})"
        );
        assert!(
            reported_total < LIMIT,
            "reported memory_bytes {reported_total} exceeded {LIMIT}"
        );
    }
}
