//! The CUETools database: plain CRC-32s of other people's rips of the same
//! disc, and parity that can put a damaged rip right.
//!
//! The parity is a Reed-Solomon code over the whole disc. The audio is laid
//! out in rows of [`ROW_WORDS`] words of 16 bits, ten sectors, and each column
//! has 16 checks (8 in older entries). A burst of damage is spread over many
//! columns, so 16 checks a column can put back up to 160 lost sectors, or half
//! as many if the drive never said which they were.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::gf::{Field, Times};
use crate::toc::DiscToc;

/// The most checks a column of the parity is known to have.
const MOST_CHECKS: usize = 16;
/// Words in a row of the parity's layout: ten sectors of left and right.
pub const ROW_WORDS: usize = ROW_SAMPLES * 2;
const ROW_SAMPLES: usize = 10 * crate::toc::SECTOR_SAMPLES;

/// One rip, or many that agree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    /// How many people's rips gave these sums.
    pub confidence: u32,
    pub disc: u32,
    pub tracks: Vec<u32>,
    /// Checks in each column of its parity.
    pub checks: usize,
    /// Where its parity is, if it has any.
    pub parity: Option<String>,
}

/// Summary of one CTDB database entry preserved on the completed rip for logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtdbEntrySummary {
    pub entry_id: String,
    pub confidence: u32,
    pub disc_crc: u32,
    pub has_parity: bool,
    pub matched_tracks: u32,
}

/// The lookup for a disc, of entries with exactly its table of contents.
pub fn url(toc: &DiscToc) -> String {
    format!(
        "http://db.cuetools.net/lookup2.php?version=3&ctdb=1&fuzzy=0&metadata=none&toc={}",
        toc.ctdb()
    )
}

/// Reads a reply. An entry for another table, or one whose track CRC count
/// disagrees with the audio track count, or one that does not make sense, is
/// left out.
pub fn parse(reply: &str, toc: &DiscToc) -> Result<Vec<Entry>, roxmltree::Error> {
    let document = roxmltree::Document::parse(reply)?;
    let own = toc.ctdb();
    let expected_tracks = toc.audio().len();
    let mut entries: Vec<Entry> = document
        .descendants()
        .filter(|node| node.has_tag_name("entry") || node.tag_name().name() == "entry")
        .filter(|node| node.attribute("toc") == Some(own.as_str()))
        .filter_map(|node| {
            let hex = |text: &str| u32::from_str_radix(text, 16).ok();
            let tracks: Vec<u32> = node
                .attribute("trackcrcs")?
                .split_whitespace()
                .map(hex)
                .collect::<Option<_>>()?;
            if tracks.len() != expected_tracks {
                return None;
            }
            // Only the one row length is known to exist.
            let usable = node.attribute("stride") == Some("5880");
            Some(Entry {
                id: node.attribute("id")?.to_owned(),
                confidence: node.attribute("confidence")?.parse().ok()?,
                disc: hex(node.attribute("crc32")?)?,
                tracks,
                checks: node.attribute("npar")?.parse().ok()?,
                parity: node
                    .attribute("hasparity")
                    .filter(|url| usable && of_the_service(url))
                    .map(str::to_owned),
            })
        })
        .collect();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.confidence));
    Ok(entries)
}

/// Whether an address is one of the service's own, which nothing it says is
/// fetched from elsewhere. It answers no HTTPS.
fn of_the_service(url: &str) -> bool {
    let host = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split('/').next());
    host.is_some_and(|host| host == "cuetools.net" || host.ends_with(".cuetools.net"))
}

/// How many people's rips of a track gave this sum.
pub fn confidence(entries: &[Entry], track: usize, sum: u32) -> u32 {
    entries
        .iter()
        .filter(|entry| entry.tracks.get(track) == Some(&sum))
        .fold(0, |sum, entry| sum.saturating_add(entry.confidence))
}

/// The checks of every column, all columns of the first check first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checks {
    count: usize,
    words: Vec<u16>,
}

impl Checks {
    /// Reads a parity file, which holds the checks of the right audio.
    /// Rejects odd-byte files instead of silently ignoring a trailing byte.
    pub fn from_file(bytes: &[u8], count: usize) -> Option<Self> {
        if !bytes.len().is_multiple_of(2) || !(1..=MOST_CHECKS).contains(&count) {
            return None;
        }
        let expected_words = count.checked_mul(ROW_WORDS)?;
        if bytes.len() != expected_words.checked_mul(2)? {
            return None;
        }
        let words: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        Some(Self { count, words })
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// The parity file of these checks.
    #[cfg(test)]
    pub(crate) fn to_file(&self) -> Vec<u8> {
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
}

/// Works out a rip's own checks as its audio is fed in.
#[derive(Debug)]
pub struct Checking {
    count: usize,
    times: Vec<Times>,
    words: Vec<u16>,
}

impl Checking {
    pub fn new(field: &Field, count: usize) -> Self {
        Self {
            count,
            times: (0..count).map(|n| field.times(field.power(n))).collect(),
            words: vec![0; count * ROW_WORDS],
        }
    }

    /// Takes in whole rows.
    pub fn feed(&mut self, rows: &[u16]) {
        // Each check is a sum of its own, so each can have a thread.
        std::thread::scope(|scope| {
            let threads = std::thread::available_parallelism().map_or(1, usize::from);
            let each = self.count.div_ceil(threads.clamp(1, 8)).max(1);
            for (times, sums) in self
                .times
                .chunks(each)
                .zip(self.words.chunks_mut(each * ROW_WORDS))
            {
                scope.spawn(move || {
                    for (times, sums) in times.iter().zip(sums.as_chunks_mut::<ROW_WORDS>().0) {
                        for row in rows.as_chunks::<ROW_WORDS>().0 {
                            for (sum, word) in sums.iter_mut().zip(row) {
                                *sum = times.of(*sum) ^ word;
                            }
                        }
                    }
                });
            }
        });
    }

    pub fn checks(self) -> Checks {
        Checks {
            count: self.count,
            words: self.words,
        }
    }
}

/// The part of a disc of this many samples that the parity and the checksums
/// cover: a whole number of rows. What is over at the end of a disc
/// that is not ten sectors long some whole number of times is left out, beside
/// the ten at each end that always are.
pub fn covered(samples: usize) -> Range<usize> {
    let from = ROW_SAMPLES.min(samples);
    let rows = (samples - from).saturating_sub(ROW_SAMPLES) / ROW_SAMPLES;
    from..from + rows * ROW_SAMPLES
}

/// A word to put right: where it is on the disc, counted in words of 16 bits,
/// and what to XOR into it.
pub type Fix = (usize, u16);

/// Outcome of [`fixes_with_cancel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixOutcome {
    Fixed(Vec<Fix>),
    Unfixable,
    Cancelled,
}

/// Works out what is wrong with a rip of this many samples, from its own
/// checks and the right ones. `suspects` are the sectors, counted from the
/// start of the audio, that the drive had trouble with. `None` if any column
/// is beyond repair.
pub fn fixes(
    field: &Field,
    own: &Checks,
    right: &Checks,
    samples: usize,
    suspects: &[usize],
) -> Option<Vec<Fix>> {
    match fixes_with_cancel(field, own, right, samples, suspects, || false) {
        FixOutcome::Fixed(fixes) => Some(fixes),
        FixOutcome::Unfixable | FixOutcome::Cancelled => None,
    }
}

/// Like [`fixes`], checking `cancelled()` periodically and returning
/// [`FixOutcome::Cancelled`] if cancelled mid-repair.
pub fn fixes_with_cancel(
    field: &Field,
    own: &Checks,
    right: &Checks,
    samples: usize,
    suspects: &[usize],
    mut cancelled: impl FnMut() -> bool,
) -> FixOutcome {
    if own.count != right.count {
        return FixOutcome::Unfixable;
    }
    let covered = covered(samples);
    let rows = covered.len() / ROW_SAMPLES;
    let start = covered.start * 2;
    let sector_words = crate::toc::SECTOR_SAMPLES * 2;
    let mut fixes = Vec::new();
    for column in 0..ROW_WORDS {
        if column % 64 == 0 && cancelled() {
            return FixOutcome::Cancelled;
        }
        let of = |checks: &Checks| -> Vec<u16> {
            checks
                .words
                .iter()
                .skip(column)
                .step_by(ROW_WORDS)
                .copied()
                .collect()
        };
        let wrong: Vec<u16> = of(own).iter().zip(of(right)).map(|(a, b)| a ^ b).collect();
        if wrong.iter().all(|check| *check == 0) {
            continue;
        }
        // The suspects that cross this column. A place counts the words after
        // it, so the last row's is 0.
        let mut gaps: Vec<usize> = suspects
            .iter()
            .filter_map(|sector| {
                let from = (sector * sector_words).checked_sub(start)?;
                let row = from / ROW_WORDS;
                let within = from % ROW_WORDS..from % ROW_WORDS + sector_words;
                (within.contains(&column) && row < rows).then(|| rows - 1 - row)
            })
            .collect();
        gaps.sort_unstable();
        gaps.dedup();
        // With no suspects to spare a check for, the answer proves nothing
        // about itself; the disc's checksum does that afterwards.
        let Some(found) = field
            .correct(&wrong, &gaps, rows)
            .or_else(|| field.correct(&wrong, &[], rows))
        else {
            return FixOutcome::Unfixable;
        };
        fixes.extend(
            found
                .into_iter()
                .map(|(place, value)| (start + (rows - 1 - place) * ROW_WORDS + column, value)),
        );
    }
    FixOutcome::Fixed(fixes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toc::{Entry as TocEntry, SECTOR_SAMPLES};

    fn toc() -> DiscToc {
        let entry = |number, start| TocEntry {
            number,
            start,
            data: false,
            pre_emphasis: false,
        };
        DiscToc::checked(vec![entry(1, 0), entry(2, 400)], 803).unwrap()
    }

    fn words(count: usize) -> Vec<u16> {
        let mut x = 0x9E37_79B9_u32;
        (0..count)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u16
            })
            .collect()
    }

    fn checks(field: &Field, disc: &[u16], count: usize) -> Checks {
        let covered = covered(disc.len() / 2);
        let mut checking = Checking::new(field, count);
        for rows in disc[covered.start * 2..covered.end * 2].chunks(ROW_WORDS * 7) {
            checking.feed(rows);
        }
        checking.checks()
    }

    #[test]
    fn reply_is_read_most_confident_first_and_mismatched_track_counts_rejected() {
        let reply = r#"<ctdb xmlns="http://db.cuetools.net/ns/mmd-1.0#">
            <entry confidence="2" crc32="0000000a" id="1" npar="8" parity="AA=="
                   stride="5880" toc="0:400:803" trackcrcs="1 2"/>
            <entry confidence="90" crc32="0000000b" id="2"
                   hasparity="http://p.cuetools.net/2" npar="16"
                   stride="5880" toc="0:400:803" trackcrcs="1 3"/>
            <entry confidence="99" crc32="0000000c" id="3" npar="16"
                   stride="5880" toc="0:401:803" trackcrcs="1 3"/>
            <entry confidence="50" crc32="0000000d" id="4" npar="16"
                   stride="5880" toc="0:400:803" trackcrcs="1 2 3"/>
        </ctdb>"#;
        let entries = parse(reply, &toc()).unwrap();
        assert_eq!(
            entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["2", "1"]
        );
        assert_eq!(
            entries[0].parity.as_deref(),
            Some("http://p.cuetools.net/2")
        );
        assert_eq!(entries[1].parity, None);
        assert_eq!(confidence(&entries, 0, 1), 92);
        assert_eq!(confidence(&entries, 1, 3), 90);
        assert_eq!(confidence(&entries, 1, 4), 0);
    }

    #[test]
    fn odd_byte_parity_file_is_rejected() {
        let mut valid = vec![0_u8; 8 * ROW_WORDS * 2];
        assert!(Checks::from_file(&valid, 8).is_some());
        valid.push(0xFF);
        assert!(Checks::from_file(&valid, 8).is_none());
    }

    #[test]
    fn lost_stretch_is_put_back() {
        let field = Field::default();
        let disc = words(803 * SECTOR_SAMPLES * 2);
        let right = checks(&field, &disc, 16);

        // 160 sectors in a row, all of them known to be gone, spend every
        // check.
        let mut damaged = disc.clone();
        let suspects: Vec<usize> = (300..460).collect();
        damaged[300 * SECTOR_SAMPLES * 2..460 * SECTOR_SAMPLES * 2].fill(0);
        let own = checks(&field, &damaged, 16);
        let samples = disc.len() / 2;
        for (at, value) in fixes(&field, &own, &right, samples, &suspects).unwrap() {
            damaged[at] ^= value;
        }
        assert_eq!(damaged, disc);
    }

    #[test]
    fn errors_the_drive_never_mentioned_are_put_right() {
        let field = Field::default();
        let disc = words(803 * SECTOR_SAMPLES * 2);
        let right = checks(&field, &disc, 16);
        let mut damaged = disc.clone();
        damaged[500 * SECTOR_SAMPLES * 2..580 * SECTOR_SAMPLES * 2]
            .iter_mut()
            .for_each(|word| *word = !*word);
        let own = checks(&field, &damaged, 16);
        for (at, value) in fixes(&field, &own, &right, disc.len() / 2, &[]).unwrap() {
            damaged[at] ^= value;
        }
        assert_eq!(damaged, disc);
        // Ten sectors more and every column has nine errors.
        damaged[500 * SECTOR_SAMPLES * 2..590 * SECTOR_SAMPLES * 2]
            .iter_mut()
            .for_each(|word| *word = !*word);
        let own = checks(&field, &damaged, 16);
        assert_eq!(fixes(&field, &own, &right, disc.len() / 2, &[]), None);
    }

    #[test]
    fn covered_part_is_whole_rows() {
        let samples = 803 * SECTOR_SAMPLES;
        let covered = covered(samples);
        assert_eq!(covered.start, ROW_SAMPLES);
        assert_eq!(covered.len() % ROW_SAMPLES, 0);
        assert!(samples - covered.end >= ROW_SAMPLES);
    }

    #[test]
    fn parity_is_fetched_from_the_service_alone() {
        assert!(of_the_service("http://p.cuetools.net/7"));
        for url in [
            "http://cuetools.net.example/7",
            "http://evilcuetools.net/7",
            "http://127.0.0.1/p.cuetools.net/7",
            "file:///p.cuetools.net/7",
        ] {
            assert!(!of_the_service(url), "{url}");
        }
    }

    #[test]
    fn parity_with_an_impossible_number_of_checks_is_refused() {
        for count in [0, MOST_CHECKS + 1, 1 << 60] {
            assert_eq!(Checks::from_file(&[], count), None);
        }
    }

    #[test]
    fn counts_of_rips_do_not_run_over() {
        let entry = Entry {
            id: String::new(),
            confidence: u32::MAX,
            disc: 0,
            tracks: vec![1],
            checks: 16,
            parity: None,
        };
        assert_eq!(confidence(&[entry.clone(), entry], 0, 1), u32::MAX);
    }
}
