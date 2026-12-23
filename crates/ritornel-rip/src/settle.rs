//! Deciding what a sector holds from several readings that disagree.

use std::collections::HashMap;

use crate::toc::SECTOR_BYTES;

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
        self.c2.as_ref().is_some_and(|c2| {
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

    fn clean(&self) -> bool {
        self.c2.as_ref().is_none_or(|c2| c2.iter().all(|b| *b == 0))
    }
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

    #[test]
    fn enough_clean_readings_that_agree_settle_it() {
        let audio = audio();
        let good = reading(&audio, &[], false);
        assert_eq!(
            settle(&vec![good.clone(); 3], 3),
            Outcome::Agreed(audio.clone())
        );
        assert!(matches!(settle(&vec![good; 2], 3), Outcome::Doubtful(..)));
    }

    #[test]
    fn readings_each_flagged_somewhere_else_settle_it_together() {
        let audio = audio();
        let readings: Vec<Reading> = (0..4)
            .map(|n| reading(&audio, &[n * 400, n * 400 + 1], true))
            .collect();
        assert_eq!(settle(&readings, 3), Outcome::Voted(audio));
    }

    #[test]
    fn unflagged_error_loses_to_twice_as_many() {
        let audio = audio();
        let good = reading(&audio, &[], false);
        let bad = reading(&audio, &[100], false);
        let mut readings = vec![bad.clone(), bad, good.clone(), good.clone(), good.clone()];
        assert!(matches!(settle(&readings, 3), Outcome::Doubtful(_, 1)));
        readings.push(good);
        assert_eq!(settle(&readings, 3), Outcome::Agreed(audio));
    }

    #[test]
    fn sample_flagged_every_time_stays_in_doubt() {
        let audio = audio();
        let readings = vec![reading(&audio, &[8], true); 10];
        let Outcome::Doubtful(best, 1) = settle(&readings, 3) else {
            panic!("a sample no reading was sure of was settled");
        };
        assert_eq!(best[12..], audio[12..]);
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
    }
}
