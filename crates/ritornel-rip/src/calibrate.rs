//! Drive characterization: cache size, Accurate Stream, C2 validation, and
//! key-disc offset calibration.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::accuraterip::{self, Place, Reply, Summing};
use crate::drive::{Drive, Extras, Fault};
use crate::spool::Spool;
use crate::toc::{DiscToc, SECTOR_BYTES, SECTOR_SAMPLES};

/// Conservative fallback cache size in sectors (~4 MiB) used whenever cache
/// measurement is inconclusive.
pub const DEFAULT_FALLBACK_CACHE_SECTORS: u32 = 1800;

/// Probe distances (in sectors) tested when measuring drive read cache size.
const CACHE_PROBE_DISTANCES: [u32; 6] = [128, 256, 512, 1024, 2048, 4096];

/// Chunk size (in sectors) used for plain-audio calibration reads.
const PROBE_CHUNK: u32 = 24;

/// Empirical classification of a drive's audio read cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheProfile {
    /// Immediate re-reads are not served from a cache.
    NoCache,
    /// Anchor span was evicted after reading this many sectors elsewhere.
    Measured(u32),
    /// Timing was inconclusive or the disc was too short to measure safely.
    Unknown,
}

impl CacheProfile {
    /// Number of sectors to read elsewhere to defeat the cache during secure
    /// rereads. Falls back conservatively to [`DEFAULT_FALLBACK_CACHE_SECTORS`]
    /// when [`Self::Unknown`].
    pub fn eviction_sectors(self) -> u32 {
        match self {
            Self::NoCache => 0,
            Self::Measured(sectors) => sectors,
            Self::Unknown => DEFAULT_FALLBACK_CACHE_SECTORS,
        }
    }
}

/// Result of testing whether overlapping reads align bit-for-bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccurateStreamResult {
    /// Overlapping non-silent reads aligned bit-for-bit (`jitter == 0`).
    Accurate {
        /// Whether the drive advertised Accurate Stream in MMC mode page 2Ah.
        advertised: Option<bool>,
    },
    /// Overlapping reads disagreed (jittered or unaligned stream).
    Jittered {
        /// Detected sample shift (`Some(delta)` when bounded jitter was found,
        /// `None` when unaligned).
        observed_jitter_samples: Option<i32>,
        /// Whether the drive advertised Accurate Stream in MMC mode page 2Ah.
        advertised: Option<bool>,
    },
    /// Overlap test could not decide (track too short or overlap all-silent).
    Inconclusive {
        /// Whether the drive advertised Accurate Stream in MMC mode page 2Ah.
        advertised: Option<bool>,
    },
}

impl AccurateStreamResult {
    pub fn is_accurate(self) -> bool {
        matches!(self, Self::Accurate { .. })
    }

    pub fn advertised(self) -> Option<bool> {
        match self {
            Self::Accurate { advertised }
            | Self::Jittered { advertised, .. }
            | Self::Inconclusive { advertised } => advertised,
        }
    }
}

/// User configuration for C2 error pointer usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum C2Mode {
    /// Use C2 pointers when offered by the drive, degrading automatically to
    /// blind agreement if zero-C2 reads ever disagree.
    #[default]
    Auto,
    /// Ignore C2 pointers and always use blind multi-read agreement.
    Off,
}

/// Empirical reliability status of C2 error pointers observed during a rip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum C2Status {
    /// C2 pointers flagged actual errors and never missed a PCM disagreement.
    Validated,
    /// Drive returned C2 pointers and no errors were observed to test them.
    AdvertisedUnobserved,
    /// Two zero-C2 reads of the same sector disagreed; downgraded to blind mode.
    UnreliableFallback,
    /// C2 pointers were explicitly disabled by [`C2Mode::Off`].
    Disabled,
    /// Drive does not offer C2 error pointers.
    #[default]
    NotOffered,
}

impl C2Status {
    /// Effective number of agreeing readings required to settle a sector.
    pub fn effective_agreement(self, agree: usize, agree_blind: usize) -> usize {
        match self {
            Self::Validated | Self::AdvertisedUnobserved => agree,
            Self::UnreliableFallback | Self::Disabled | Self::NotOffered => agree_blind,
        }
    }
}

/// Classifies empirical C2 behavior from observed extraction counters.
pub fn validate_c2_observations(
    mode: C2Mode,
    offered: bool,
    flagged_reads: u32,
    silent_disagreements: u32,
) -> C2Status {
    if mode == C2Mode::Off {
        return C2Status::Disabled;
    }
    if !offered {
        return C2Status::NotOffered;
    }
    if silent_disagreements > 0 {
        return C2Status::UnreliableFallback;
    }
    if flagged_reads > 0 {
        C2Status::Validated
    } else {
        C2Status::AdvertisedUnobserved
    }
}

/// Result of calibrating a drive's read offset against one key disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibratedOffset {
    pub samples: i16,
    pub matching_tracks: usize,
    pub total_tracks: usize,
    pub disc_id: String,
    /// True when multiple distinct offsets matched or fewer than two tracks
    /// corroborated the offset on a multi-track disc.
    pub ambiguous: bool,
}

/// Outcome of [`calibrate_offset`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OffsetCalibration {
    Found(CalibratedOffset),
    NotKeyDisc,
    NoMatch,
    DriveError(String),
}

/// Corroborates a permanent drive offset across at least two independent,
/// unambiguous key-disc calibrations.
pub fn corroborate_calibration(observations: &[CalibratedOffset]) -> Option<i16> {
    let mut discs: BTreeSet<&str> = BTreeSet::new();
    let mut agreed: Option<i16> = None;
    for obs in observations {
        if obs.ambiguous || obs.disc_id.is_empty() {
            return None;
        }
        if let Some(prev) = agreed {
            if prev != obs.samples {
                return None;
            }
        } else {
            agreed = Some(obs.samples);
        }
        discs.insert(obs.disc_id.as_str());
    }
    (discs.len() >= 2).then_some(agreed?)
}

/// Empirically measures how many sectors must be read elsewhere to evict a
/// drive's audio cache.
pub fn analyze_cache(drive: &mut dyn Drive, toc: &DiscToc) -> Result<CacheProfile, Fault> {
    let audio = toc.audio();
    let (Some((first, _)), Some((_, end))) = (audio.first().copied(), audio.last().copied()) else {
        return Err(Fault::Refused("the disc holds no audio".to_owned()));
    };
    const SPAN: u32 = 16;
    if end.saturating_sub(first.start) < SPAN * 2 {
        return Ok(CacheProfile::Unknown);
    }
    let anchor = first.start;

    // Cold read followed by immediate warm re-read of the anchor span.
    let _ = drive.read(anchor, SPAN, Extras::default())?;
    let warm_start = Instant::now();
    let _ = drive.read(anchor, SPAN, Extras::default())?;
    let warm_ns = warm_start.elapsed().as_nanos();

    // Simulated drives (where RAM reads have no physical seek timing) can
    // report their configured cache size deterministically after verifying the
    // anchor read succeeded.
    if let Some(hint) = drive.measure_cache_hint() {
        return Ok(if hint == 0 {
            CacheProfile::NoCache
        } else {
            CacheProfile::Measured(hint)
        });
    }

    // Measure a fresh distant read as our uncached baseline.
    let far = end.saturating_sub(SPAN);
    let cold_start = Instant::now();
    let _ = drive.read(far, SPAN, Extras::default())?;
    let baseline_ns = cold_start.elapsed().as_nanos();

    // Sub-0.5ms baseline means timing cannot distinguish hardware seek from RAM.
    if baseline_ns < 500_000 {
        return Ok(CacheProfile::Unknown);
    }
    if warm_ns.saturating_mul(2) >= baseline_ns {
        return Ok(CacheProfile::NoCache);
    }

    let available = end.saturating_sub(anchor + SPAN);
    for distance in CACHE_PROBE_DISTANCES {
        if distance > available {
            break;
        }
        // Prime anchor into cache.
        let _ = drive.read(anchor, SPAN, Extras::default())?;
        // Read `distance` sectors past the anchor in chunks.
        let mut cursor = anchor + SPAN;
        let target = anchor + SPAN + distance;
        while cursor < target {
            let count = PROBE_CHUNK.min(target - cursor);
            let _ = drive.read(cursor, count, Extras::default())?;
            cursor += count;
        }
        let check_start = Instant::now();
        let _ = drive.read(anchor, SPAN, Extras::default())?;
        let check_ns = check_start.elapsed().as_nanos();
        if check_ns.saturating_mul(2) >= baseline_ns {
            return Ok(CacheProfile::Measured(distance));
        }
    }

    Ok(CacheProfile::Unknown)
}

/// Checks whether overlapping reads at shifted LBAs align bit-for-bit.
pub fn check_accurate_stream(
    drive: &mut dyn Drive,
    toc: &DiscToc,
) -> Result<AccurateStreamResult, Fault> {
    let advertised = drive.capabilities().map(|caps| caps.accurate_stream);
    let audio = toc.audio();
    if audio.is_empty() {
        return Err(Fault::Refused("the disc holds no audio".to_owned()));
    }
    const WINDOW: u32 = 8;
    const STEP: u32 = 2;
    const NEED: u32 = WINDOW + STEP;

    let overlap_byte_start = STEP as usize * SECTOR_BYTES;
    let overlap_byte_end = WINDOW as usize * SECTOR_BYTES;

    // Locate a candidate stretch whose overlap region is non-silent so all-zero
    // silence cannot hide stream jitter.
    let mut chosen = None;
    for &(entry, end) in &audio {
        if end.saturating_sub(entry.start) < NEED {
            continue;
        }
        let positions = [
            entry.start + (end - entry.start) / 3,
            entry.start + (end - entry.start) / 2,
            entry.start,
        ];
        for pos in positions {
            if pos + NEED > end {
                continue;
            }
            let block = drive.read(pos, WINDOW, Extras::default())?;
            let overlap = block
                .bytes
                .get(overlap_byte_start..overlap_byte_end)
                .unwrap_or_default();
            if overlap.iter().any(|b| *b != 0) {
                chosen = Some((pos, block.bytes));
                break;
            }
        }
        if chosen.is_some() {
            break;
        }
    }

    let Some((pos, first_bytes)) = chosen else {
        return Ok(AccurateStreamResult::Inconclusive { advertised });
    };

    let second_bytes = drive.read(pos + STEP, WINDOW, Extras::default())?.bytes;
    let first_samples = bytes_to_samples(&first_bytes);
    let second_samples = bytes_to_samples(&second_bytes);

    let overlap_start = STEP as usize * SECTOR_SAMPLES;
    let overlap_len = (WINDOW - STEP) as usize * SECTOR_SAMPLES;
    let a = first_samples
        .get(overlap_start..overlap_start + overlap_len)
        .unwrap_or_default();
    let b = second_samples.get(..overlap_len).unwrap_or_default();
    if a.is_empty() || a.iter().all(|s| *s == 0) {
        return Ok(AccurateStreamResult::Inconclusive { advertised });
    }

    if a == b {
        return Ok(AccurateStreamResult::Accurate { advertised });
    }

    // Search for bounded sample jitter delta in [-64, +64].
    const MAX_JITTER: i32 = 64;
    const MARGIN: usize = 64;
    let mut detected = None;
    if overlap_len > MARGIN * 2 {
        let probe_len = overlap_len - MARGIN * 2;
        let target = a.get(MARGIN..MARGIN + probe_len).unwrap_or_default();
        for delta in -MAX_JITTER..=MAX_JITTER {
            if delta == 0 {
                continue;
            }
            let b_start = (MARGIN as i32 - delta) as usize;
            if let Some(candidate) = second_samples.get(b_start..b_start + probe_len)
                && candidate == target
            {
                detected = Some(delta);
                break;
            }
        }
    }

    Ok(AccurateStreamResult::Jittered {
        observed_jitter_samples: detected,
        advertised,
    })
}

/// Calibrates a drive's read sample offset across `±2,939` samples using
/// AccurateRip's sector-450 probe followed by full-track AccurateRip
/// verification across all audio tracks of a key disc.
pub fn calibrate_offset(
    drive: &mut dyn Drive,
    toc: &DiscToc,
    ar_reply: &Reply,
) -> OffsetCalibration {
    if ar_reply.is_empty() {
        return OffsetCalibration::NotKeyDisc;
    }
    let audio = toc.audio();
    let (Some((first, _)), Some((_, end))) = (audio.first().copied(), audio.last().copied()) else {
        return OffsetCalibration::NotKeyDisc;
    };
    let disc_id = toc.musicbrainz().unwrap_or_else(|| toc.ctdb());

    // Read the entire audio program into a temporary spool at offset 0 so both
    // probe scanning and full-track verification read the disc once.
    let mut spool = match Spool::new(first.start..end, 0) {
        Ok(spool) => spool,
        Err(err) => return OffsetCalibration::DriveError(err.to_string()),
    };
    let mut cursor = first.start;
    while cursor < end {
        let count = PROBE_CHUNK.min(end - cursor);
        match drive.read(cursor, count, Extras::default()) {
            Ok(block) => {
                for (sector, sec) in (cursor..cursor + count).zip(block.sectors()) {
                    if let Err(err) = spool.write(sector, sec.audio) {
                        return OffsetCalibration::DriveError(err.to_string());
                    }
                }
            }
            Err(err) => return OffsetCalibration::DriveError(err.to_string()),
        }
        cursor += count;
    }

    // 1. Collect candidate offsets via AccurateRip sector-450 probes.
    let reach = accuraterip::REACH as i64;
    let mut candidate_votes: BTreeMap<i32, usize> = BTreeMap::new();
    for (track_idx, &(entry, track_end)) in audio.iter().enumerate() {
        let start = i64::from(entry.start) * SECTOR_SAMPLES as i64;
        let len = i64::from(track_end - entry.start) * SECTOR_SAMPLES as i64;
        let count = (len + 2 * reach).min(451 * SECTOR_SAMPLES as i64 + 2 * reach) as usize;
        let around = match spool.samples(start - reach, count) {
            Ok(samples) => samples,
            Err(err) => return OffsetCalibration::DriveError(err.to_string()),
        };
        for shift in accuraterip::shifts(&around, track_idx, ar_reply) {
            *candidate_votes.entry(shift).or_default() += 1;
        }
    }
    // Always include 0 in case tracks are shorter than sector 450.
    candidate_votes.entry(0).or_insert(0);

    let mut candidates: Vec<(i32, usize)> = candidate_votes.into_iter().collect();
    candidates.sort_by_key(|(shift, votes)| (std::cmp::Reverse(*votes), shift.abs()));

    // 2. Verify full tracks at each candidate offset.
    let total_tracks = audio.len();
    let mut verified: Vec<(i16, usize)> = Vec::new();
    for (shift, _) in candidates.into_iter().take(32) {
        let Ok(samples_i16) = i16::try_from(shift) else {
            continue;
        };
        let mut matched = 0;
        for (track_idx, &(entry, track_end)) in audio.iter().enumerate() {
            let start = i64::from(entry.start) * SECTOR_SAMPLES as i64;
            let len = (track_end - entry.start) as usize * SECTOR_SAMPLES;
            let place = Place {
                first: track_idx == 0,
                last: track_idx + 1 == total_tracks,
            };
            let mut summing = Summing::new(len, place);
            let mut at = 0;
            while at < len {
                let chunk = (1 << 18).min(len - at);
                let piece = match spool.samples(start + at as i64 + i64::from(shift), chunk) {
                    Ok(piece) => piece,
                    Err(err) => return OffsetCalibration::DriveError(err.to_string()),
                };
                summing.feed(&piece);
                at += chunk;
            }
            if accuraterip::find(summing.sums(), track_idx, shift, ar_reply).is_some() {
                matched += 1;
            }
        }
        if matched > 0 {
            verified.push((samples_i16, matched));
        }
    }

    verified.sort_by_key(|(off, matched)| (std::cmp::Reverse(*matched), off.unsigned_abs()));
    let Some(&(best_offset, best_matches)) = verified.first() else {
        return OffsetCalibration::NoMatch;
    };
    let second_matches = verified.get(1).map_or(0, |(_, m)| *m);
    let min_unambiguous = total_tracks.min(2);
    let ambiguous = best_matches < min_unambiguous || second_matches >= min_unambiguous;

    OffsetCalibration::Found(CalibratedOffset {
        samples: best_offset,
        matching_tracks: best_matches,
        total_tracks,
        disc_id,
        ambiguous,
    })
}

fn bytes_to_samples(bytes: &[u8]) -> Vec<u32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| u32::from_le_bytes(*chunk))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accuraterip::{Entry as ArEntry, Pressing};
    use crate::sim::{SimDrive, table};

    fn noise(seed: u32, len: usize) -> Vec<u32> {
        let mut x = seed;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x
            })
            .collect()
    }

    fn ar_reply_for(disc: &[u32], starts: &[u32], lead_out: u32) -> Reply {
        let n = starts.len();
        let tracks = (0..n)
            .map(|i| {
                let s = starts[i] as usize * SECTOR_SAMPLES;
                let e = *starts.get(i + 1).unwrap_or(&lead_out) as usize * SECTOR_SAMPLES;
                let slice = &disc[s..e];
                let mut sum = Summing::new(
                    slice.len(),
                    Place {
                        first: i == 0,
                        last: i + 1 == n,
                    },
                );
                sum.feed(slice);
                let mut probe = Summing::new(
                    SECTOR_SAMPLES,
                    Place {
                        first: false,
                        last: false,
                    },
                );
                probe.feed(&slice[450 * SECTOR_SAMPLES..451 * SECTOR_SAMPLES]);
                ArEntry {
                    confidence: 15,
                    sum: sum.sums().v2,
                    probe: probe.sums().v1,
                }
            })
            .collect();
        vec![Pressing { tracks }]
    }

    #[test]
    fn cache_analysis_reports_no_cache_measured_and_unknown_fallback() {
        let toc = table(&[0, 600, 1200]).unwrap();
        let audio = noise(1, 1200 * SECTOR_SAMPLES);

        let mut no_cache = SimDrive::new(toc.clone(), audio.clone(), 0, Extras::default());
        no_cache.cache = 0;
        assert_eq!(
            analyze_cache(&mut no_cache, &toc).unwrap(),
            CacheProfile::NoCache
        );
        assert_eq!(CacheProfile::NoCache.eviction_sectors(), 0);

        let mut cached = SimDrive::new(toc.clone(), audio, 0, Extras::default());
        cached.cache = 256;
        assert_eq!(
            analyze_cache(&mut cached, &toc).unwrap(),
            CacheProfile::Measured(256)
        );
        assert_eq!(CacheProfile::Measured(256).eviction_sectors(), 256);
        assert_eq!(
            CacheProfile::Unknown.eviction_sectors(),
            DEFAULT_FALLBACK_CACHE_SECTORS
        );
    }

    #[test]
    fn accurate_stream_check_detects_aligned_jittered_and_inconclusive() {
        let toc = table(&[0, 600, 1200]).unwrap();
        let audio = noise(7, 1200 * SECTOR_SAMPLES);

        let mut good = SimDrive::new(toc.clone(), audio.clone(), 0, Extras::default());
        let ok = check_accurate_stream(&mut good, &toc).unwrap();
        assert_eq!(ok, AccurateStreamResult::Accurate { advertised: None });

        let mut jittery = SimDrive::new(toc.clone(), audio, 0, Extras::default());
        jittery.jitter = 12;
        let bad = check_accurate_stream(&mut jittery, &toc).unwrap();
        assert_eq!(
            bad,
            AccurateStreamResult::Jittered {
                observed_jitter_samples: Some(12),
                advertised: None,
            }
        );

        // Short track (< 10 sectors) -> Inconclusive (never Accurate!).
        let short_toc = table(&[0, 5]).unwrap();
        let short_audio = noise(9, 5 * SECTOR_SAMPLES);
        let mut short_drive = SimDrive::new(short_toc.clone(), short_audio, 0, Extras::default());
        assert_eq!(
            check_accurate_stream(&mut short_drive, &short_toc).unwrap(),
            AccurateStreamResult::Inconclusive { advertised: None }
        );

        // All-silent disc -> Inconclusive (never Accurate!).
        let silent_audio = vec![0_u32; 1200 * SECTOR_SAMPLES];
        let mut silent_drive = SimDrive::new(toc.clone(), silent_audio, 0, Extras::default());
        assert_eq!(
            check_accurate_stream(&mut silent_drive, &toc).unwrap(),
            AccurateStreamResult::Inconclusive { advertised: None }
        );
    }

    #[test]
    fn c2_validation_tracks_all_states_and_upgrades_agreement_when_unreliable() {
        assert_eq!(
            validate_c2_observations(C2Mode::Off, true, 5, 0),
            C2Status::Disabled
        );
        assert_eq!(
            validate_c2_observations(C2Mode::Auto, false, 0, 0),
            C2Status::NotOffered
        );
        assert_eq!(
            validate_c2_observations(C2Mode::Auto, true, 0, 0),
            C2Status::AdvertisedUnobserved
        );
        assert_eq!(
            validate_c2_observations(C2Mode::Auto, true, 4, 0),
            C2Status::Validated
        );
        let fallback = validate_c2_observations(C2Mode::Auto, true, 4, 1);
        assert_eq!(fallback, C2Status::UnreliableFallback);
        assert_eq!(C2Status::Validated.effective_agreement(3, 5), 3);
        assert_eq!(fallback.effective_agreement(3, 5), 5);
    }

    #[test]
    fn offset_calibration_finds_positive_and_negative_offsets_and_requires_two_discs() {
        let starts = [0, 600, 1200];
        let lead_out = 1803;
        let toc = table(&[0, 600, 1200, lead_out]).unwrap();
        let disc = noise(42, lead_out as usize * SECTOR_SAMPLES);
        let reply = ar_reply_for(&disc, &starts, lead_out);

        for expected in [6_i32, 667, -30] {
            let mut drive = SimDrive::new(toc.clone(), disc.clone(), expected, Extras::default());
            let OffsetCalibration::Found(cal) = calibrate_offset(&mut drive, &toc, &reply) else {
                panic!("expected calibration match for offset {expected}");
            };
            assert_eq!(cal.samples, expected as i16);
            assert_eq!(cal.matching_tracks, 3);
            assert_eq!(cal.total_tracks, 3);
            assert!(!cal.ambiguous);
        }

        // Single disc is never enough to corroborate permanent calibration.
        let obs1 = CalibratedOffset {
            samples: 6,
            matching_tracks: 3,
            total_tracks: 3,
            disc_id: "disc-a".to_owned(),
            ambiguous: false,
        };
        assert_eq!(corroborate_calibration(std::slice::from_ref(&obs1)), None);

        // Two distinct discs with identical unambiguous offset corroborate it.
        let obs2 = CalibratedOffset {
            disc_id: "disc-b".to_owned(),
            ..obs1.clone()
        };
        assert_eq!(corroborate_calibration(&[obs1.clone(), obs2]), Some(6));

        // Disagreeing offsets or ambiguous observation fail corroboration.
        let obs_diff = CalibratedOffset {
            samples: 12,
            disc_id: "disc-c".to_owned(),
            ..obs1.clone()
        };
        assert_eq!(corroborate_calibration(&[obs1, obs_diff]), None);
    }
}
