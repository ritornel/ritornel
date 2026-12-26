//! Reading a whole disc and being sure of it.
//!
//! The disc is read once, fast, with the drive's error pointers and the
//! subchannel beside the audio. A track whose checksum other people's rips
//! share is done: nothing read twice proves as much. Only what is left is
//! worked on, each step costing more than the one before:
//!
//! 1. A track no database knows is read again whole, and each sector that
//!    comes back the same with no error flagged is settled.
//! 2. A sector that did not is read again and again in bounded memory batches,
//!    slower as it goes on, until enough readings agree on every sample (see
//!    [`crate::settle`]).
//! 3. A track still in doubt is put right from CTDB's parity, if it has any.
//!
//! The few samples at each end of the disc that no database covers are always
//! read twice.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::io;
use std::ops::{Deref, DerefMut, Range};

use serde::{Deserialize, Serialize};

use crate::accuraterip::{self, Match, Place, Pressing, Sums};
use crate::calibrate::{self, C2Mode, C2Status};
use crate::ctdb::{self, Checking, Checks, CtdbEntrySummary};
use crate::drive::{Block, C2_BYTES, Drive, Extras, Fault, Sector};
use crate::gf::Field;
use crate::settle::{Outcome, Reading, SectorAccumulator};
use crate::spool::Spool;
use crate::subcode::{FlagSource, Notes};
use crate::toc::{DiscToc, Entry, SECTOR_SAMPLES};

/// Current serialized checkpoint evidence format version.
pub const CHECKPOINT_VERSION: u32 = 1;
/// Maximum suspect sectors held in active voting accumulators at one time,
/// keeping worst-case voting memory strictly under 10 MiB (~5.1 MiB at 61
/// distinct readings across all 588 samples) even on a wholly damaged disc.
pub const MAX_ACTIVE_SUSPECT_SECTORS: usize = 16;
/// Maximum allowed reread passes per suspect sector (`<= 62` total readings
/// including Pass 1 and Pass 2, preventing `u16` vote saturation and bounding
/// per-sample histogram memory).
pub const MAX_REREADS: u32 = 60;

/// The most bytes asked for at a time.
const CHUNK_BYTES: u32 = ritornel_cdrom::MOST_BYTES;
/// Times a drive may go away over the same sectors before they are taken for
/// what drives it away.
const LOSSES: u32 = 3;
/// Sectors read before the one that matters, so that the drive is on course.
const RUN_UP: u32 = 3;
/// Sectors stepped through on the way past the end of the disc.
const STEPS: u32 = 10;
/// What fewer rips than this say is not trusted against the disc in hand: not
/// to repair it from, nor to call a track wrong.
const TRUSTED: u32 = 2;
/// Linux udev grace retries before permanent `Fault::Denied` aborts reconnect.
const RECONNECT_DENIED_GRACE: u32 = 5;
/// Maximum pass-1 C2 seed bitmaps cached before falling back to reread.
const MAX_SEED_C2: usize = 2048;
/// Maximum pass-2 disagreeing readings cached before falling back to reread.
const MAX_SEED_SECOND: usize = 1024;
/// Maximum contiguous sector ranges kept per list on a track or HTOA report.
const MAX_SECTOR_RANGES: usize = 4096;

/// Extraction strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RipMode {
    /// Verify-first secure ripper with cache-defeated rereads and voting.
    #[default]
    Secure,
    /// Two full cache-defeated independent passes over every track, recording
    /// separate Test and Copy CRCs.
    TestAndCopy,
    /// Single fast pass with AR/CTDB verification only; never claims locally
    /// settled secure confidence for unverified tracks.
    Burst,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Options {
    /// Samples the drive reads late.
    pub offset: i32,
    /// Sectors the drive may hold in its cache: what must be read elsewhere
    /// before a sector is truly read again.
    pub cache: u32,
    /// The most times a sector is read again.
    pub rereads: u32,
    /// Readings that must agree when the drive flags its errors, and when it
    /// does not.
    pub agree: usize,
    pub agree_blind: usize,
    /// Extraction mode (`Secure`, `TestAndCopy`, or `Burst`).
    #[serde(default)]
    pub mode: RipMode,
    /// Whether to use C2 error pointers automatically or disable them.
    #[serde(default)]
    pub c2_mode: C2Mode,
    /// Request C2 even after an inconclusive probe, unless explicitly disabled.
    #[serde(default)]
    pub c2_force: bool,
    /// Permit offset correction to read before sector zero.
    #[serde(default = "allow_overread")]
    pub overread_lead_in: bool,
    /// Permit offset correction to read beyond the audio program.
    #[serde(default = "allow_overread")]
    pub overread_lead_out: bool,
    /// Optional read speed cap as a multiple of 1x audio speed.
    #[serde(default)]
    pub max_speed: Option<u16>,
    /// Explicit 1-based track numbers to rip. `None` rips the whole disc.
    #[serde(default)]
    pub selected_tracks: Option<Vec<u8>>,
    /// If true, any unreachable lead-in/lead-out edge samples mark the affected
    /// track uncertain (`sure() == false`).
    #[serde(default)]
    pub strict_edges: bool,
}

fn allow_overread() -> bool {
    true
}

impl Default for Options {
    fn default() -> Self {
        Self {
            offset: 0,
            // 4 MiB, more than nearly any drive has.
            cache: 1800,
            rereads: 40,
            agree: 3,
            agree_blind: 5,
            mode: RipMode::Secure,
            c2_mode: C2Mode::Auto,
            c2_force: false,
            overread_lead_in: true,
            overread_lead_out: true,
            max_speed: None,
            selected_tracks: None,
            strict_edges: false,
        }
    }
}

/// What the databases know of the disc.
#[derive(Debug, Clone, Default)]
pub struct Known {
    pub pressings: Vec<Pressing>,
    pub entries: Vec<ctdb::Entry>,
}

/// Where one sector stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Unread,
    /// Read once.
    Read,
    /// The drive flagged it or could not read it, or two readings differ.
    Suspect,
    /// Enough readings agree.
    Settled,
    /// In a track whose checksum a database holds.
    Proven,
    /// Put right from parity.
    Repaired,
    /// Still in doubt after everything.
    Doubtful,
}

/// Detailed provenance of a sector's current evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum EvidenceState {
    #[default]
    Unread,
    SinglePass,
    TwoPassAgreed,
    SettledAgreed,
    SettledVoted,
    ProvenStrong,
    ProvenV1Only,
    Repaired,
    Doubtful,
    EdgeUnreachable,
}

/// Per-sector read provenance preserved across retries and checkpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SectorEvidence {
    /// Count of independent (non-cached) physical reads performed.
    pub reads: u8,
    pub state: EvidenceState,
    /// True if any read of this sector was C2-flagged or unreadable.
    pub had_error: bool,
    /// True if two independent reads of this sector disagreed on PCM bytes.
    #[serde(default)]
    pub had_disagreement: bool,
    /// True ONLY when two independent cache-defeated clean reads matched OR
    /// voting settled the sector cleanly.
    #[serde(default)]
    pub local_agreed: bool,
    /// True if pass-1's C2 mask was dropped due to seed cap (pass-1 audio
    /// must never be fed into voting as clean).
    #[serde(default)]
    pub seed_discarded: bool,
}

/// Contiguous sector interval `[start_sector, end_sector)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectorRange {
    pub start_sector: u32,
    pub end_sector: u32,
}

/// What is being done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Reading,
    ReadingAgain,
    Settling,
    Repairing,
}

#[derive(Debug)]
pub enum Event<'a> {
    Phase(Phase),
    /// Sectors from this one on now stand so.
    Sectors(u32, &'a [State]),
    /// A track's checksum is in a database.
    Proven(u8, Proof),
    /// The drive went away and is being waited for, or is back.
    Away(bool),
}

/// Told what happens; answers whether to go on.
pub trait Watch {
    fn on(&mut self, event: Event<'_>) -> bool;
}

/// What vouches for a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Proof {
    pub accurate_rip: Option<Match>,
    /// How many rips in CTDB have the same checksum.
    pub ctdb: u32,
}

impl Proof {
    pub fn found(&self) -> bool {
        self.accurate_rip.is_some() || self.ctdb > 0
    }

    /// True when corroborated by AccurateRip v2 or CTDB (not ARv1 alone).
    /// Required to vouch for sectors that experienced explicit C2 or read errors.
    pub fn strong(&self) -> bool {
        self.ctdb > 0 || self.accurate_rip.is_some_and(|m| m.matched_v2)
    }

    /// True when only AccurateRip v1 matched.
    pub fn v1_only(&self) -> bool {
        self.found() && !self.strong()
    }
}

/// Independent extraction report for a Hidden Track One Audio (HTOA) region
/// before Track 1 (`0..first_audio_start`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HiddenTrack {
    pub sectors: Range<u32>,
    /// Full CRC-32 of the HTOA PCM bytes.
    pub crc: u32,
    /// CRC-32 computed skipping stereo sample pairs `(0, 0)`.
    pub copy_crc_no_null: u32,
    /// Pass-1 Test CRC in [`RipMode::TestAndCopy`].
    pub test_crc: Option<u32>,
    /// Raw Pass-2 Copy CRC in [`RipMode::TestAndCopy`] (before recovery).
    #[serde(default)]
    pub copy_crc: Option<u32>,
    /// True in [`RipMode::TestAndCopy`] only when Pass 2 completed a full
    /// cache-defeated independent pass and `test_crc == copy_crc`.
    #[serde(default)]
    pub test_copy_verified: bool,
    /// True in [`RipMode::TestAndCopy`] when cache eviction or readability
    /// prevented an independent Pass 2 comparison.
    #[serde(default)]
    pub test_copy_inconclusive: bool,
    pub peak: f32,
    pub peak_left: f32,
    pub peak_right: f32,
    pub clipped_samples: u64,
    pub silent_samples: u64,
    pub reread: u32,
    pub voted: u32,
    pub repaired: u32,
    pub doubtful: u32,
    pub missing_edge_samples: u32,
    pub pre_emphasis: bool,
    pub pre_emphasis_source: FlagSource,
    pub doubtful_ranges: Vec<SectorRange>,
    pub repaired_ranges: Vec<SectorRange>,
    pub reread_ranges: Vec<SectorRange>,
    pub ranges_truncated: bool,
    pub burst_unverified: bool,
    pub edge_uncertain: bool,
}

impl HiddenTrack {
    /// Whether every sector of the hidden track was read cleanly and verified.
    pub fn sure(&self) -> bool {
        self.doubtful == 0 && !self.burst_unverified && !self.edge_uncertain
    }
}

/// Alias for [`HiddenTrack`] surfaced on [`Rip::htoa`].
pub type HtoaReport = HiddenTrack;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub entry: Entry,
    /// The sector after its last.
    pub end: u32,
    pub sums: Sums,
    /// CRC-32 of its audio, whole.
    pub crc: u32,
    /// CRC-32 skipping stereo sample pairs where `(left, right) == (0, 0)`.
    pub copy_crc_no_null: u32,
    /// Pass-1 Test CRC recorded in [`RipMode::TestAndCopy`].
    pub test_crc: Option<u32>,
    /// Raw Pass-2 Copy CRC recorded in [`RipMode::TestAndCopy`] (before recovery).
    #[serde(default)]
    pub copy_crc: Option<u32>,
    /// True in [`RipMode::TestAndCopy`] only when Pass 2 completed a full
    /// cache-defeated independent pass and `test_crc == copy_crc`.
    #[serde(default)]
    pub test_copy_verified: bool,
    /// True in [`RipMode::TestAndCopy`] when cache eviction or readability
    /// prevented an independent Pass 2 comparison.
    #[serde(default)]
    pub test_copy_inconclusive: bool,
    /// The loudest sample, as a share of the loudest there can be.
    pub peak: f32,
    pub peak_left: f32,
    pub peak_right: f32,
    /// Stereo sample frames hitting full-scale (`i16::MIN` or `i16::MAX`).
    pub clipped_samples: u64,
    /// Stereo sample frames where both channels are zero.
    pub silent_samples: u64,
    pub proof: Proof,
    /// Whether rips that are the same elsewhere on the disc differ in this
    /// track: a sign of an error that comes back the same every time.
    pub odd_one_out: bool,
    /// Sectors that took more than one reading to settle, those settled
    /// sample by sample among them, and those still in doubt.
    pub reread: u32,
    pub voted: u32,
    pub doubtful: u32,
    /// Samples put right from parity.
    pub repaired: u32,
    /// Unreachable edge samples intersecting this track's audio range.
    pub missing_edge_samples: u32,
    pub doubtful_ranges: Vec<SectorRange>,
    pub repaired_ranges: Vec<SectorRange>,
    pub reread_ranges: Vec<SectorRange>,
    pub ranges_truncated: bool,
    /// Where the gap before it begins.
    pub gap: Option<u32>,
    pub indexes: Vec<(u8, u32)>,
    pub isrc: Option<String>,
    pub pre_emphasis: bool,
    pub pre_emphasis_source: FlagSource,
    pub dcp: bool,
    pub dcp_source: FlagSource,
    pub four_channel: bool,
    pub four_channel_source: FlagSource,
    /// True in Burst mode when any sector of the track is not covered by
    /// database proof or local verification.
    pub burst_unverified: bool,
    /// True when `strict_edges` is enabled and edge samples were unreachable.
    pub edge_uncertain: bool,
}

impl Track {
    /// Whether every sample is vouched for, and nothing speaks against it. A
    /// database's word covers only part of the disc's first and last track.
    pub fn sure(&self) -> bool {
        self.doubtful == 0
            && !self.burst_unverified
            && !self.edge_uncertain
            && (self.proof.found() || !self.odd_one_out)
    }
}

#[derive(Debug)]
pub struct Rip {
    pub toc: DiscToc,
    pub options: Options,
    pub extras: Extras,
    pub tracks: Vec<Track>,
    /// Sectors before track 1 that hold audio or uncertain/unreadable data.
    pub hidden: Option<Range<u32>>,
    /// Independent report for HTOA whenever present or unreadable.
    pub htoa: Option<HtoaReport>,
    pub barcode: Option<String>,
    /// CRC-32 of the disc, as CTDB takes it.
    pub disc_crc: u32,
    /// The CTDB entry whose parity put it right.
    pub repaired_from: Option<String>,
    /// Exact count of deduplicated unreachable samples at the disc's edges.
    pub beyond_reach: u32,
    pub times_away: u32,
    pub first_sector: u32,
    pub states: Vec<State>,
    pub spool: Spool,
    /// Whether negative-LBA lead-in overread succeeded during this rip.
    pub overread_lead_in: bool,
    /// Whether lead-out overread succeeded during this rip.
    pub overread_lead_out: bool,
    /// Whether cache defeat succeeded whenever required.
    pub cache_defeated: bool,
    /// True when `options.selected_tracks` restricted the rip to a subset.
    pub partial: bool,
    /// Empirical C2 pointer status observed during this rip.
    pub c2_status: C2Status,
    /// CTDB TOCID computed from the TOC.
    pub ctdb_tocid: Option<String>,
    /// Summary of all CTDB entries from the lookup reply.
    pub ctdb_entries: Vec<CtdbEntrySummary>,
    /// Total CTDB submissions summed across all matching entries.
    pub ctdb_total_submissions: u32,
    /// Raw CD-Text bytes if returned by the drive.
    pub cd_text_raw: Option<Vec<u8>>,
    kept: Kept,
}

impl Rip {
    /// Whether every ripped track (and any HTOA) is certain.
    pub fn sure(&self) -> bool {
        self.tracks.iter().all(Track::sure) && self.htoa.as_ref().is_none_or(HiddenTrack::sure)
    }

    /// Another of the same, to go back to if reading on goes wrong.
    pub fn copy(&mut self) -> io::Result<Self> {
        Ok(Self {
            toc: self.toc.clone(),
            options: self.options.clone(),
            extras: self.extras,
            tracks: self.tracks.clone(),
            hidden: self.hidden.clone(),
            htoa: self.htoa.clone(),
            barcode: self.barcode.clone(),
            disc_crc: self.disc_crc,
            repaired_from: self.repaired_from.clone(),
            beyond_reach: self.beyond_reach,
            times_away: self.times_away,
            first_sector: self.first_sector,
            states: self.states.clone(),
            spool: self.spool.copy()?,
            overread_lead_in: self.overread_lead_in,
            overread_lead_out: self.overread_lead_out,
            cache_defeated: self.cache_defeated,
            partial: self.partial,
            c2_status: self.c2_status,
            ctdb_tocid: self.ctdb_tocid.clone(),
            ctdb_entries: self.ctdb_entries.clone(),
            ctdb_total_submissions: self.ctdb_total_submissions,
            cd_text_raw: self.cd_text_raw.clone(),
            kept: self.kept.clone(),
        })
    }

    /// Serializes all rip evidence into a versioned checkpoint payload so a
    /// held rip can be persisted alongside its spool file across restarts.
    pub fn export_checkpoint(&self) -> Result<Vec<u8>, io::Error> {
        let range = self.spool.sectors_signed();
        let (spool_blake3, spool_len) = self.spool.blake3_digest()?;
        let checkpoint = Checkpoint {
            version: CHECKPOINT_VERSION,
            toc: self.toc.clone(),
            options: self.options.clone(),
            extras: self.extras,
            tracks: self.tracks.clone(),
            hidden: self.hidden.clone(),
            htoa: self.htoa.clone(),
            barcode: self.barcode.clone(),
            disc_crc: self.disc_crc,
            repaired_from: self.repaired_from.clone(),
            beyond_reach: self.beyond_reach,
            times_away: self.times_away,
            first_sector: self.first_sector,
            spool_start: range.start,
            spool_end: range.end,
            spool_len,
            spool_blake3,
            states: self.states.clone(),
            overread_lead_in: self.overread_lead_in,
            overread_lead_out: self.overread_lead_out,
            cache_defeated: self.cache_defeated,
            partial: self.partial,
            c2_status: self.c2_status,
            ctdb_tocid: self.ctdb_tocid.clone(),
            ctdb_entries: self.ctdb_entries.clone(),
            ctdb_total_submissions: self.ctdb_total_submissions,
            cd_text_raw: self.cd_text_raw.clone(),
            kept: self.kept.clone(),
        };
        serde_json::to_vec(&checkpoint).map_err(io::Error::other)
    }

    /// Restores a held [`Rip`] from its persisted spool file and checkpoint
    /// evidence bytes, validating version, TOC, offset, bounds, and spool
    /// BLAKE3 integrity.
    pub fn from_checkpoint(spool_file: File, evidence_bytes: &[u8]) -> Result<Self, io::Error> {
        let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg);
        let checkpoint: Checkpoint = serde_json::from_slice(evidence_bytes)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if checkpoint.version != CHECKPOINT_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported checkpoint version {} (expected {CHECKPOINT_VERSION})",
                    checkpoint.version
                ),
            ));
        }
        validate_checkpoint_toc(&checkpoint.toc)?;
        if checkpoint.options.offset.unsigned_abs() > accuraterip::REACH as u32 {
            return Err(invalid("checkpoint read offset exceeds supported range"));
        }
        if checkpoint.options.rereads > MAX_REREADS {
            return Err(invalid("checkpoint rereads exceeds supported maximum"));
        }
        let (expected_start, expected_end) =
            expected_spool_bounds(&checkpoint.toc, checkpoint.options.offset)
                .ok_or_else(|| invalid("checkpoint spool bounds overflow LBA range"))?;
        if checkpoint.spool_start != expected_start
            || checkpoint.spool_end != expected_end
            || checkpoint.first_sector != expected_start.max(0) as u32
        {
            return Err(invalid(
                "checkpoint spool range does not match TOC and offset",
            ));
        }
        let mut spool = Spool::from_file(
            spool_file,
            checkpoint.spool_start..checkpoint.spool_end,
            checkpoint.options.offset,
        )?;
        let (actual_hash, actual_len) = spool.blake3_digest()?;
        if actual_len != checkpoint.spool_len || actual_hash != checkpoint.spool_blake3 {
            return Err(invalid("checkpoint spool BLAKE3 integrity mismatch"));
        }
        let total_sectors =
            (i64::from(checkpoint.spool_end) - i64::from(checkpoint.spool_start)) as usize;
        let neg_sectors = (0_i64 - i64::from(checkpoint.spool_start)).max(0) as usize;
        let nonneg_sectors =
            (i64::from(checkpoint.spool_end) - i64::from(checkpoint.first_sector)) as usize;
        if checkpoint.states.len() != nonneg_sectors
            || checkpoint.kept.lead_in_states.len() != neg_sectors
            || checkpoint.kept.prints.len() != total_sectors
            || checkpoint.kept.evidence.len() != total_sectors
        {
            return Err(invalid("checkpoint state arrays do not match spool bounds"));
        }
        let audio = checkpoint.toc.audio();
        let audio_len = audio.len();
        if checkpoint.kept.vouched.len() != audio_len
            || checkpoint.kept.test_crcs.len() != audio_len
            || checkpoint.kept.copy_crcs.len() != audio_len
            || checkpoint.kept.test_copy_inconclusive.len() != audio_len
        {
            return Err(invalid("checkpoint proof arrays do not match track count"));
        }
        let sector_range = checkpoint.spool_start..checkpoint.spool_end;
        if checkpoint
            .kept
            .doubtful_sectors
            .iter()
            .any(|s| !sector_range.contains(s))
            || checkpoint
                .kept
                .rereads
                .keys()
                .any(|s| !sector_range.contains(s))
            || checkpoint
                .kept
                .voted
                .iter()
                .any(|s| !sector_range.contains(s))
        {
            return Err(invalid("checkpoint sector index out of spool bounds"));
        }
        let disc_end = audio.last().map_or(0, |(_, end)| *end);
        let total_samples = u64::from(disc_end) * SECTOR_SAMPLES as u64;
        let total_audio_samples = i64::try_from(total_samples)
            .map_err(|_| invalid("checkpoint audio sample count overflow"))?;
        if checkpoint.kept.repairs.iter().any(|&sample| {
            sample < 0 || (sample as u64) >= total_samples || sample.checked_add(1).is_none()
        }) {
            return Err(invalid("checkpoint repair sample index out of bounds"));
        }
        if checkpoint
            .kept
            .unreachable_samples
            .iter()
            .any(|r| r.start > r.end || r.end > total_samples)
        {
            return Err(invalid("checkpoint unreachable sample range out of bounds"));
        }
        let valid_vouched_interval =
            |r: &Range<i64>| r.start >= 0 && r.start <= r.end && r.end <= total_audio_samples;
        if checkpoint.kept.vouched.iter().flatten().any(|v| {
            v.ar_samples
                .as_ref()
                .is_some_and(|r| !valid_vouched_interval(r))
                || v.ctdb_samples
                    .as_ref()
                    .is_some_and(|r| !valid_vouched_interval(r))
                || v.strong_samples.iter().any(|r| !valid_vouched_interval(r))
        }) {
            return Err(invalid("checkpoint vouched sample range out of bounds"));
        }
        let (expected_indices, expected_partial) =
            selected_track_indices(&audio, &checkpoint.options);
        if expected_indices.is_empty()
            || checkpoint.tracks.is_empty()
            || checkpoint.partial != expected_partial
            || checkpoint.tracks.len() != expected_indices.len()
            || checkpoint
                .tracks
                .iter()
                .zip(&expected_indices)
                .any(|(track, &idx)| {
                    audio
                        .get(idx)
                        .is_none_or(|&(entry, end)| track.entry != entry || track.end != end)
                })
        {
            return Err(invalid(
                "checkpoint tracks do not match expected TOC selection",
            ));
        }
        let hidden_len = checkpoint.toc.hidden_sectors();
        let htoa_selected = hidden_len > 0 && (!expected_partial || expected_indices.contains(&0));
        if !htoa_selected {
            if checkpoint.hidden.is_some() || checkpoint.htoa.is_some() {
                return Err(invalid(
                    "checkpoint carries HTOA without selected hidden pre-gap",
                ));
            }
        } else {
            match (&checkpoint.hidden, &checkpoint.htoa) {
                (Some(hidden_range), Some(htoa_report)) => {
                    if *hidden_range != (0..hidden_len) || htoa_report.sectors != (0..hidden_len) {
                        return Err(invalid("checkpoint HTOA range does not match TOC"));
                    }
                }
                (None, None) => {
                    let htoa_samples = 0..i64::from(hidden_len) * SECTOR_SAMPLES as i64;
                    let htoa_sectors = spool.sectors_of_signed(htoa_samples.clone());
                    let has_doubt = checkpoint
                        .kept
                        .doubtful_sectors
                        .iter()
                        .any(|s| htoa_sectors.contains(s))
                        || intersection_len(
                            &checkpoint.kept.unreachable_samples,
                            0..(u64::from(hidden_len) * SECTOR_SAMPLES as u64),
                        ) > 0;
                    if has_doubt || spool_has_audio(&mut spool, htoa_samples)? {
                        return Err(invalid(
                            "checkpoint omits HTOA despite hidden pre-gap audio or doubts",
                        ));
                    }
                }
                _ => {
                    return Err(invalid("checkpoint hidden range and HTOA report disagree"));
                }
            }
        }
        Ok(Self {
            toc: checkpoint.toc,
            options: checkpoint.options,
            extras: checkpoint.extras,
            tracks: checkpoint.tracks,
            hidden: checkpoint.hidden,
            htoa: checkpoint.htoa,
            barcode: checkpoint.barcode,
            disc_crc: checkpoint.disc_crc,
            repaired_from: checkpoint.repaired_from,
            beyond_reach: checkpoint.beyond_reach,
            times_away: checkpoint.times_away,
            first_sector: checkpoint.first_sector,
            states: checkpoint.states,
            spool,
            overread_lead_in: checkpoint.overread_lead_in,
            overread_lead_out: checkpoint.overread_lead_out,
            cache_defeated: checkpoint.cache_defeated,
            partial: checkpoint.partial,
            c2_status: checkpoint.c2_status,
            ctdb_tocid: checkpoint.ctdb_tocid,
            ctdb_entries: checkpoint.ctdb_entries,
            ctdb_total_submissions: checkpoint.ctdb_total_submissions,
            cd_text_raw: checkpoint.cd_text_raw,
            kept: checkpoint.kept,
        })
    }
}

fn validate_checkpoint_toc(toc: &DiscToc) -> Result<(), io::Error> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg);
    if DiscToc::checked(toc.entries.clone(), toc.lead_out).is_none() {
        return Err(invalid("checkpoint contains invalid TOC"));
    }
    let audio = toc.audio();
    let Some((last_audio, _)) = audio.last().copied() else {
        return Err(invalid("checkpoint TOC contains no audio tracks"));
    };
    if let Some(audio_end) = toc.audio_end {
        let Some(trailing_data) = toc
            .entries
            .iter()
            .find(|e| e.number > last_audio.number && e.data)
        else {
            return Err(invalid("checkpoint audio_end has no trailing data track"));
        };
        if audio_end <= last_audio.start
            || audio_end > trailing_data.start
            || audio_end > toc.lead_out
        {
            return Err(invalid("checkpoint audio_end is out of bounds"));
        }
    }
    Ok(())
}

fn expected_spool_bounds(toc: &DiscToc, offset: i32) -> Option<(i32, i32)> {
    let audio = toc.audio();
    let (first, _) = audio.first().copied()?;
    let (_, end) = audio.last().copied()?;
    let start = if toc.hidden_sectors() > 0 {
        0
    } else {
        first.start
    };
    let sector = SECTOR_SAMPLES as i32;
    let from_signed = i32::try_from(start)
        .ok()?
        .checked_add(offset.div_euclid(sector))?;
    let extra = offset.checked_add(sector - 1)?.div_euclid(sector);
    let to_signed = i32::try_from(end).ok()?.checked_add(extra)?;
    (from_signed <= to_signed).then_some((from_signed, to_signed))
}

/// Versioned serialized checkpoint of a rip's evidence and spool bounds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub version: u32,
    pub toc: DiscToc,
    pub options: Options,
    pub extras: Extras,
    pub tracks: Vec<Track>,
    pub hidden: Option<Range<u32>>,
    pub htoa: Option<HtoaReport>,
    pub barcode: Option<String>,
    pub disc_crc: u32,
    pub repaired_from: Option<String>,
    pub beyond_reach: u32,
    pub times_away: u32,
    pub first_sector: u32,
    pub spool_start: i32,
    pub spool_end: i32,
    pub spool_len: u64,
    pub spool_blake3: [u8; 32],
    pub states: Vec<State>,
    pub overread_lead_in: bool,
    pub overread_lead_out: bool,
    pub cache_defeated: bool,
    pub partial: bool,
    pub c2_status: C2Status,
    pub ctdb_tocid: Option<String>,
    pub ctdb_entries: Vec<CtdbEntrySummary>,
    pub ctdb_total_submissions: u32,
    pub cd_text_raw: Option<Vec<u8>>,
    kept: Kept,
}

/// What a rip keeps of its making, to go on from.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Kept {
    /// States for negative-LBA lead-in sectors `[spool_start..0)`.
    #[serde(default)]
    lead_in_states: Vec<State>,
    /// A checksum of each physical sector `[spool_start..spool_end)` as first read.
    prints: Vec<u32>,
    /// Per-sector read counts and provenance over `[spool_start..spool_end)`.
    #[serde(default)]
    evidence: Vec<SectorEvidence>,
    /// How many readings each sector that needed recovery took.
    rereads: BTreeMap<i32, u32>,
    voted: BTreeSet<i32>,
    notes: Notes,
    /// What a database says of each audio track (indexed by full disc audio index).
    vouched: Vec<Option<Vouched>>,
    /// The samples put right by parity.
    repairs: Vec<i64>,
    /// Deduplicated unreachable edge sample intervals `[start, end)`.
    #[serde(default)]
    unreachable_samples: Vec<Range<u64>>,
    /// Sectors still unsettled/doubtful at the end of a rip (restored on `again()`).
    #[serde(default)]
    doubtful_sectors: BTreeSet<i32>,
    #[serde(default)]
    c2_flagged_reads: u32,
    #[serde(default)]
    c2_silent_disagreements: u32,
    #[serde(default)]
    test_crcs: Vec<Option<u32>>,
    #[serde(default)]
    copy_crcs: Vec<Option<u32>>,
    #[serde(default)]
    test_copy_inconclusive: Vec<bool>,
    #[serde(default)]
    htoa_test_crc: Option<u32>,
    #[serde(default)]
    htoa_copy_crc: Option<u32>,
    #[serde(default)]
    htoa_test_copy_inconclusive: bool,
}

/// A database's word for a track, with exact covered sample intervals.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Vouched {
    proof: Proof,
    /// Exact sample interval covered by AccurateRip (including shift).
    #[serde(default)]
    ar_samples: Option<Range<i64>>,
    /// Exact sample interval covered by CTDB (shift 0).
    #[serde(default)]
    ctdb_samples: Option<Range<i64>>,
    /// Strictly strong-proof intervals (ONLY ARv2 and/or CTDB; never ARv1-only).
    #[serde(default)]
    strong_samples: Vec<Range<i64>>,
    /// The sums as they were found.
    sums: Sums,
    crc: u32,
}

impl Vouched {
    fn all_intervals(&self) -> Vec<Range<i64>> {
        let mut out = Vec::with_capacity(2);
        if let Some(r) = self.ar_samples.clone()
            && !r.is_empty()
        {
            out.push(r);
        }
        if let Some(r) = self.ctdb_samples.clone()
            && !r.is_empty()
        {
            out.push(r);
        }
        out
    }

    fn intersects(&self, range: &Range<i64>) -> bool {
        self.all_intervals()
            .iter()
            .any(|r| r.start < range.end && range.start < r.end)
    }
}

#[derive(Debug)]
pub enum Error {
    Drive(Fault),
    NoAudio,
    Stopped,
    File(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Drive(fault) => fault.fmt(f),
            Self::NoAudio => write!(f, "the disc holds no audio"),
            Self::Stopped => write!(f, "stopped"),
            Self::File(error) => write!(f, "cannot keep the disc's audio: {error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::File(error)
    }
}

/// Fetches the parity of an entry.
pub type FetchParity<'a> = dyn FnMut(&ctdb::Entry) -> Option<Vec<u8>> + 'a;

/// RAII guard restoring drive max speed on exit, error, or cancellation.
struct SpeedGuard<'a, 'b>(&'a mut (dyn Drive + 'b));

impl<'b> Deref for SpeedGuard<'_, 'b> {
    type Target = dyn Drive + 'b;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl<'b> DerefMut for SpeedGuard<'_, 'b> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut *self.0
    }
}

impl Drop for SpeedGuard<'_, '_> {
    fn drop(&mut self) {
        self.0.set_speed(None);
    }
}

fn effective_extras(raw: Extras, options: &Options) -> Extras {
    Extras {
        c2: (raw.c2 || options.c2_force) && options.c2_mode != C2Mode::Off,
        subcode: raw.subcode,
    }
}

fn selected_track_indices(audio: &[(Entry, u32)], options: &Options) -> (Vec<usize>, bool) {
    match &options.selected_tracks {
        Some(wanted) => {
            let indices = audio
                .iter()
                .enumerate()
                .filter(|(_, (entry, _))| wanted.contains(&entry.number))
                .map(|(idx, _)| idx)
                .collect();
            (indices, true)
        }
        None => ((0..audio.len()).collect(), false),
    }
}

/// Reads the whole of the disc (or selected tracks) with this table of contents.
pub fn rip(
    drive: &mut dyn Drive,
    toc: &DiscToc,
    options: Options,
    known: &Known,
    parity: &mut FetchParity<'_>,
    watch: &mut dyn Watch,
) -> Result<Rip, Error> {
    if options.offset.unsigned_abs() > accuraterip::REACH as u32 {
        return Err(Error::Drive(Fault::Refused(format!(
            "read offset {} exceeds supported range ±{}",
            options.offset,
            accuraterip::REACH
        ))));
    }
    if options.rereads > MAX_REREADS {
        return Err(Error::Drive(Fault::Refused(format!(
            "rereads {} exceeds supported maximum {MAX_REREADS}",
            options.rereads
        ))));
    }
    if drive.toc().map_err(Error::Drive)? != *toc {
        return Err(Error::Drive(Fault::AnotherDisc));
    }
    let audio = toc.audio();
    let (Some((first, _)), Some((_, end))) = (audio.first().copied(), audio.last().copied()) else {
        return Err(Error::NoAudio);
    };
    let (selected_tracks, partial) = selected_track_indices(&audio, &options);
    if selected_tracks.is_empty() {
        return Err(Error::NoAudio);
    }
    // What comes before track 1 is read too, unless it is a data track.
    let start = if toc.hidden_sectors() > 0 {
        0
    } else {
        first.start
    };
    let (from_signed, to_signed) = expected_spool_bounds(toc, options.offset)
        .ok_or_else(|| Error::Drive(Fault::Refused("disc outside signed LBA range".to_owned())))?;
    let from = from_signed.max(0) as u32;
    let to = to_signed.max(0) as u32;
    let raw_extras = drive.extras();
    let extras = effective_extras(raw_extras, &options);
    let cd_text_raw = drive.cd_text().ok().flatten();
    let state_len = (i64::from(to_signed) - i64::from(from_signed)) as usize;
    let offset = options.offset;
    let mut ripper = Ripper {
        drive: SpeedGuard(drive),
        options,
        known,
        watch,
        extras,
        spool: Spool::new_signed(from_signed..to_signed, offset)?,
        states: vec![State::Unread; state_len],
        from_signed,
        to_signed,
        from,
        to,
        start,
        end,
        suspects: BTreeSet::new(),
        seed_c2: BTreeMap::new(),
        seed_second: BTreeMap::new(),
        kept: Kept {
            prints: vec![0; state_len],
            evidence: vec![SectorEvidence::default(); state_len],
            vouched: vec![None; audio.len()],
            test_crcs: vec![None; audio.len()],
            copy_crcs: vec![None; audio.len()],
            test_copy_inconclusive: vec![false; audio.len()],
            ..Kept::default()
        },
        selected_tracks,
        partial,
        audio,
        toc: toc.clone(),
        field: Field::default(),
        repaired_from: None,
        overread_lead_in: false,
        overread_lead_out: false,
        cache_defeated: true,
        times_away: 0,
        read_at: vec![0; state_len],
        loads: 0,
        filler: from,
        cd_text_raw,
        proofs_invalidated: false,
        retry_scope: None,
    };
    if ripper.partial {
        let ranges = ripper.selected_sector_ranges_signed();
        for range in ranges {
            ripper.read_once_signed(range)?;
        }
    } else {
        ripper.read_once_signed(ripper.from_signed..ripper.to_signed)?;
    }
    let tc_tracks = ripper.selected_tracks.clone();
    let tc_htoa =
        ripper.toc.hidden_sectors() > 0 && (!ripper.partial || ripper.selected_tracks.contains(&0));
    if ripper.options.mode == RipMode::TestAndCopy {
        ripper.record_test_crcs(&tc_tracks, tc_htoa)?;
    }
    ripper.go_on(parity, &tc_tracks, tc_htoa)
}

/// Reads again the tracks (or HTOA) of a rip that are not sure, such as once
/// the disc has been cleaned.
pub fn again(
    drive: &mut dyn Drive,
    rip: Rip,
    known: &Known,
    parity: &mut FetchParity<'_>,
    watch: &mut dyn Watch,
) -> Result<Rip, Error> {
    retry(drive, rip, known, parity, watch, None)
}

/// Retries uncertainty on the requested physical track numbers (zero for HTOA).
/// With no selection, retries the same tracks as [`again`].
pub fn again_tracks(
    drive: &mut dyn Drive,
    rip: Rip,
    known: &Known,
    parity: &mut FetchParity<'_>,
    watch: &mut dyn Watch,
    only_tracks: Option<&[u8]>,
) -> Result<Rip, Fault> {
    retry(drive, rip, known, parity, watch, only_tracks).map_err(|error| match error {
        Error::Drive(fault) => fault,
        other => Fault::Refused(other.to_string()),
    })
}

fn retry(
    drive: &mut dyn Drive,
    rip: Rip,
    known: &Known,
    parity: &mut FetchParity<'_>,
    watch: &mut dyn Watch,
    only_tracks: Option<&[u8]>,
) -> Result<Rip, Error> {
    if rip.options.rereads > MAX_REREADS {
        return Err(Error::Drive(Fault::Refused(format!(
            "rereads {} exceeds supported maximum {MAX_REREADS}",
            rip.options.rereads
        ))));
    }
    if drive.toc().map_err(Error::Drive)? != rip.toc {
        return Err(Error::Drive(Fault::AnotherDisc));
    }
    let audio = rip.toc.audio();
    let (selected_tracks, partial) = selected_track_indices(&audio, &rip.options);
    let unsure_tracks: Vec<usize> = rip
        .tracks
        .iter()
        .filter(|track| {
            !track.sure() && only_tracks.is_none_or(|s| s.contains(&track.entry.number))
        })
        .filter_map(|track| {
            audio
                .iter()
                .position(|(e, _)| e.number == track.entry.number)
        })
        .collect();
    let retry_htoa =
        only_tracks.is_none_or(|s| s.contains(&0)) && rip.htoa.as_ref().is_some_and(|h| !h.sure());
    if only_tracks.is_some() && unsure_tracks.is_empty() && !retry_htoa {
        return Ok(rip);
    }
    let start = if rip.toc.hidden_sectors() > 0 {
        0
    } else {
        audio.first().map_or(0, |(e, _)| e.start)
    };
    let end = audio.last().map_or(0, |(_, end)| *end);
    let spool_range = rip.spool.sectors_signed();
    let raw_extras = drive.extras();
    let extras = effective_extras(raw_extras, &rip.options);
    let total_sectors = (i64::from(spool_range.end) - i64::from(spool_range.start)) as usize;
    let neg_sectors = (0_i64 - i64::from(spool_range.start)).max(0) as usize;
    let mut kept = rip.kept;
    if kept.evidence.len() != total_sectors {
        kept.evidence = vec![SectorEvidence::default(); total_sectors];
    }
    if kept.prints.len() != total_sectors {
        kept.prints = vec![0; total_sectors];
    }
    if kept.test_crcs.len() != audio.len() {
        kept.test_crcs = vec![None; audio.len()];
    }
    if kept.copy_crcs.len() != audio.len() {
        kept.copy_crcs = vec![None; audio.len()];
    }
    if kept.test_copy_inconclusive.len() != audio.len() {
        kept.test_copy_inconclusive = vec![false; audio.len()];
    }
    let mut states = Vec::with_capacity(total_sectors);
    if kept.lead_in_states.len() == neg_sectors {
        states.extend_from_slice(&kept.lead_in_states);
    } else {
        states.resize(neg_sectors, State::Unread);
    }
    states.extend_from_slice(&rip.states);
    states.resize(total_sectors, State::Unread);
    let initial_suspects = kept.doubtful_sectors.clone();
    let mut ripper = Ripper {
        drive: SpeedGuard(drive),
        options: rip.options,
        known,
        watch,
        extras,
        from_signed: spool_range.start,
        to_signed: spool_range.end,
        from: rip.first_sector,
        to: spool_range.end.max(0) as u32,
        start,
        end,
        spool: rip.spool,
        suspects: initial_suspects,
        seed_c2: BTreeMap::new(),
        seed_second: BTreeMap::new(),
        selected_tracks,
        partial,
        audio,
        toc: rip.toc,
        field: Field::default(),
        kept,
        repaired_from: rip.repaired_from,
        overread_lead_in: rip.overread_lead_in,
        overread_lead_out: rip.overread_lead_out,
        cache_defeated: rip.cache_defeated,
        times_away: rip.times_away,
        read_at: vec![0; total_sectors],
        loads: 0,
        filler: rip.first_sector,
        states,
        cd_text_raw: rip.cd_text_raw,
        proofs_invalidated: false,
        retry_scope: None,
    };

    let mut retried_sectors: Vec<Range<i32>> = Vec::new();
    if retry_htoa {
        let hidden = ripper.toc.hidden_sectors();
        let samples = 0..i64::from(hidden) * SECTOR_SAMPLES as i64;
        retried_sectors.push(ripper.spool.sectors_of_signed(samples));
    }
    for &track in &unsure_tracks {
        let samples = ripper.samples_of(track);
        retried_sectors.push(ripper.spool.sectors_of_signed(samples));
    }
    if only_tracks.is_some() {
        ripper.selected_tracks.clone_from(&unsure_tracks);
        ripper.restrict_retry(&retried_sectors, retry_htoa);
        let anchors = ripper.continuity_anchors(&[])?;
        ripper.verify_reconnect_continuity(&anchors)?;
        ripper.retry_uncertain(&rip.tracks)?;
    } else {
        let anchors = ripper.continuity_anchors(&retried_sectors)?;
        ripper.verify_reconnect_continuity(&anchors)?;

        if retry_htoa {
            let hidden = ripper.toc.hidden_sectors();
            let samples = 0..i64::from(hidden) * SECTOR_SAMPLES as i64;
            ripper.prepare_retry_range(samples.clone(), &[])?;
            let sectors = ripper.spool.sectors_of_signed(samples);
            ripper.read_once_signed(sectors)?;
        }

        for &track in &unsure_tracks {
            let samples = ripper.samples_of(track);
            let track_num = ripper.audio.get(track).map_or(0, |(e, _)| e.number);
            ripper.prepare_retry_range(samples.clone(), &[track_num])?;
            let sectors = ripper.spool.sectors_of_signed(samples);
            ripper.read_once_signed(sectors)?;
        }
    }
    if ripper.options.mode == RipMode::TestAndCopy {
        ripper.record_test_crcs(&unsure_tracks, retry_htoa)?;
    } else {
        let tracks_to_check = ripper.selected_tracks.clone();
        ripper.check_unproven(tracks_to_check)?;
    }
    let mut result = ripper.go_on(parity, &unsure_tracks, retry_htoa)?;
    if let Some(selection) = only_tracks {
        // The lookup reply and drive metadata may differ on a later attempt.
        // Keep the original reports for everything outside this retry.
        for (current, prior) in result.tracks.iter_mut().zip(rip.tracks) {
            if prior.sure() || !selection.contains(&prior.entry.number) {
                *current = prior;
            }
        }
        if !retry_htoa {
            result.htoa = rip.htoa;
            result.hidden = rip.hidden;
        }
    }
    Ok(result)
}

/// What is done with each signed sector read, or that could not be.
type TakeSigned<'a, R> = dyn FnMut(&mut R, i32, Option<Sector<'_>>) -> Result<(), Error> + 'a;

struct Ripper<'a, 'b> {
    drive: SpeedGuard<'a, 'b>,
    options: Options,
    known: &'a Known,
    watch: &'a mut dyn Watch,
    toc: DiscToc,
    audio: Vec<(Entry, u32)>,
    selected_tracks: Vec<usize>,
    partial: bool,
    extras: Extras,
    spool: Spool,
    /// Signed physical sector bounds `[from_signed..to_signed)` (covering
    /// negative lead-in sectors when `offset < 0`), non-negative display range
    /// `from..to`, and disc audio `start..end`.
    from_signed: i32,
    to_signed: i32,
    from: u32,
    to: u32,
    start: u32,
    end: u32,
    states: Vec<State>,
    /// Unsettled suspect sectors (signed LBAs; active accumulators are bounded).
    suspects: BTreeSet<i32>,
    /// Capped pass-1 C2 error bitmaps for suspect sectors before settling.
    seed_c2: BTreeMap<i32, Vec<u8>>,
    /// Capped pass-2 disagreeing readings before settling.
    seed_second: BTreeMap<i32, Reading>,
    kept: Kept,
    field: Field,
    repaired_from: Option<String>,
    overread_lead_in: bool,
    overread_lead_out: bool,
    cache_defeated: bool,
    times_away: u32,
    /// How many sectors the drive has read into its cache, and how many it
    /// had when it last gave each sector. 0 is one it never gave.
    loads: u64,
    read_at: Vec<u64>,
    /// The next sector to read only to turn the cache over.
    filler: u32,
    cd_text_raw: Option<Vec<u8>>,
    proofs_invalidated: bool,
    /// Physical sectors owned by a scoped retry. A sector shared with an
    /// unselected track retains its original bytes and evidence.
    retry_scope: Option<Vec<bool>>,
}

impl Ripper<'_, '_> {
    fn tell(&mut self, event: Event<'_>) -> Result<(), Error> {
        if self.watch.on(event) {
            Ok(())
        } else {
            Err(Error::Stopped)
        }
    }

    /// Side-effect-free cancellation poll inside long loops.
    fn check_cancelled(&mut self) -> Result<(), Error> {
        self.tell(Event::Sectors(self.to, &[]))
    }

    fn apply_speed(&mut self, requested: Option<u16>) {
        let speed = match (requested, self.options.max_speed) {
            (Some(req), Some(cap)) => Some(req.min(cap)),
            (Some(req), None) => Some(req),
            (None, Some(cap)) => Some(cap),
            (None, None) => None,
        };
        self.drive.set_speed(speed);
    }

    fn current_c2_status(&self) -> C2Status {
        calibrate::validate_c2_observations(
            self.options.c2_mode,
            self.extras.c2,
            self.kept.c2_flagged_reads,
            self.kept.c2_silent_disagreements,
        )
    }

    fn effective_enough(&self) -> usize {
        self.current_c2_status()
            .effective_agreement(self.options.agree, self.options.agree_blind)
    }

    fn idx(&self, sector: i32) -> Option<usize> {
        if sector < self.from_signed || sector >= self.to_signed {
            None
        } else {
            Some((i64::from(sector) - i64::from(self.from_signed)) as usize)
        }
    }

    fn state_signed(&self, sector: i32) -> State {
        self.idx(sector)
            .and_then(|at| self.states.get(at).copied())
            .unwrap_or(State::Unread)
    }

    fn set_state_signed(&mut self, sector: i32, state: State) {
        if let Some(at) = self.idx(sector)
            && let Some(slot) = self.states.get_mut(at)
        {
            *slot = state;
        }
    }

    fn evidence_at_signed(&self, sector: i32) -> SectorEvidence {
        self.idx(sector)
            .and_then(|at| self.kept.evidence.get(at).copied())
            .unwrap_or_default()
    }

    fn set_evidence_state_signed(&mut self, sector: i32, state: EvidenceState) {
        if let Some(at) = self.idx(sector)
            && let Some(ev) = self.kept.evidence.get_mut(at)
        {
            ev.state = state;
        }
    }

    fn set_local_agreed_signed(&mut self, sector: i32, state: EvidenceState) {
        if let Some(at) = self.idx(sector)
            && let Some(ev) = self.kept.evidence.get_mut(at)
        {
            ev.local_agreed = true;
            ev.state = state;
        }
    }

    fn record_independent_read_signed(&mut self, sector: i32, had_error: bool) {
        if let Some(at) = self.idx(sector)
            && let Some(ev) = self.kept.evidence.get_mut(at)
        {
            ev.reads = ev.reads.saturating_add(1);
            if had_error {
                ev.had_error = true;
            }
        }
    }

    fn mark_signed(&mut self, sectors: Range<i32>, state: State) -> Result<(), Error> {
        if let (Some(start), Some(end)) = (
            self.idx(sectors.start),
            self.idx(sectors.end - 1).map(|i| i + 1),
        ) && start <= end
            && let Some(states) = self.states.get_mut(start..end)
        {
            states.fill(state);
        }
        self.show_signed(sectors)
    }

    /// Tells how these sectors stand (clipping display events to non-negative LBAs).
    fn show_signed(&mut self, sectors: Range<i32>) -> Result<(), Error> {
        let start = sectors.start.max(0);
        let end = sectors.end.max(start);
        if start >= end {
            return Ok(());
        }
        let (Some(lo), Some(hi)) = (self.idx(start), self.idx(end - 1).map(|i| i + 1)) else {
            return Ok(());
        };
        let states = self.states.get(lo..hi).unwrap_or_default().to_vec();
        self.tell(Event::Sectors(start as u32, &states))
    }

    fn in_scope(&self, sector: i32) -> bool {
        self.retry_scope.as_ref().is_none_or(|mask| {
            self.idx(sector)
                .and_then(|i| mask.get(i))
                .copied()
                .unwrap_or(false)
        })
    }

    fn restrict_retry(&mut self, ranges: &[Range<i32>], retry_htoa: bool) {
        let mut mask = vec![false; self.states.len()];
        let mut set = |range: Range<i32>, value| {
            for sector in range {
                if let Some(i) = self.idx(sector)
                    && let Some(slot) = mask.get_mut(i)
                {
                    *slot = value;
                }
            }
        };
        for range in ranges {
            set(range.clone(), true);
        }
        // The drive offset can put samples of two tracks in one physical
        // sector. Shifted pressing proofs can reach into a neighbor too.
        for track in 0..self.audio.len() {
            if !self.selected_tracks.contains(&track) {
                set(self.spool.sectors_of_signed(self.samples_of(track)), false);
                if let Some(Some(v)) = self.kept.vouched.get(track) {
                    for interval in v.all_intervals() {
                        set(self.spool.sectors_of_signed(interval), false);
                    }
                }
            }
        }
        if !retry_htoa {
            let end = i64::from(self.toc.hidden_sectors()) * SECTOR_SAMPLES as i64;
            set(self.spool.sectors_of_signed(0..end), false);
        }
        self.retry_scope = Some(mask);
    }

    fn retry_uncertain(&mut self, tracks: &[Track]) -> Result<(), Error> {
        // A track-level mismatch has no sector diagnosis. Test and Copy
        // likewise needs two complete passes to make a CRC comparison.
        let whole: Vec<_> = tracks
            .iter()
            .filter(|t| t.odd_one_out && t.doubtful == 0)
            .map(|t| {
                self.spool.sectors_of_signed(
                    i64::from(t.entry.start) * SECTOR_SAMPLES as i64
                        ..i64::from(t.end) * SECTOR_SAMPLES as i64,
                )
            })
            .collect();
        let wanted: Vec<_> = (self.from_signed..self.to_signed)
            .filter(|&s| {
                self.in_scope(s)
                    && (self.options.mode == RipMode::TestAndCopy
                        || self.suspects.contains(&s)
                        || self.state_signed(s) == State::Read
                        || self.evidence_at_signed(s).state == EvidenceState::EdgeUnreachable
                        || whole.iter().any(|range| range.contains(&s)))
            })
            .collect();
        for run in runs_signed(&wanted, 0, u32::MAX) {
            let samples =
                self.samples_in_signed(run.start).start..self.samples_in_signed(run.end).start;
            self.prepare_retry_range(samples, &[])?;
            self.read_once_signed(run)?;
        }
        Ok(())
    }

    fn selected_sector_ranges_signed(&self) -> Vec<Range<i32>> {
        let mut ranges: Vec<Range<i32>> = Vec::new();
        for &track in &self.selected_tracks {
            let mut samples = self.samples_of(track);
            if track == 0 && self.toc.hidden_sectors() > 0 {
                samples.start = 0;
            }
            let sectors = self.spool.sectors_of_signed(samples);
            if let Some(last) = ranges.last_mut()
                && sectors.start <= last.end
            {
                last.end = last.end.max(sectors.end);
            } else if !sectors.is_empty() {
                ranges.push(sectors);
            }
        }
        ranges
    }

    /// Clears stale proofs, repairs, Q notes, and edge accounting before
    /// re-reading `samples` during `again()`.
    fn prepare_retry_range(&mut self, samples: Range<i64>, track_nums: &[u8]) -> Result<(), Error> {
        let sectors = self.spool.sectors_of_signed(samples.clone());
        self.forget_signed(sectors.clone())?;
        for sector in sectors.clone() {
            self.kept.rereads.remove(&sector);
            self.kept.voted.remove(&sector);
            self.suspects.remove(&sector);
            self.seed_c2.remove(&sector);
            self.seed_second.remove(&sector);
        }
        self.kept.repairs.retain(|s| !samples.contains(s));
        if self.kept.repairs.is_empty() {
            self.repaired_from = None;
        }
        let nonneg_sectors = sectors.start.max(0) as u32..sectors.end.max(0) as u32;
        if self.retry_scope.is_none() {
            self.kept.notes.clear_range(nonneg_sectors, track_nums);
        }
        // Clear any previously recorded unreachable edge intervals inside the retried samples.
        let clip_start = samples.start.max(0) as u64;
        let clip_end = samples.end.max(0) as u64;
        remove_interval(&mut self.kept.unreachable_samples, clip_start..clip_end);
        for sector in sectors.clone() {
            if let Some(at) = self.idx(sector)
                && let Some(ev) = self.kept.evidence.get_mut(at)
            {
                *ev = SectorEvidence::default();
            }
        }
        self.mark_signed(sectors, State::Unread)
    }

    /// Records the exact mastered audio sample interval belonging to an
    /// unreachable lead-in or lead-out sector, merged without double-counting.
    fn record_unreachable_sector(&mut self, sector: i32) {
        let sec_start = self.spool.sample_of_signed(sector);
        let sec_end = sec_start + SECTOR_SAMPLES as i64;
        let disc_start = i64::from(self.start) * SECTOR_SAMPLES as i64;
        let disc_end = i64::from(self.end) * SECTOR_SAMPLES as i64;
        let clipped_start = sec_start.max(disc_start);
        let clipped_end = sec_end.min(disc_end);
        if clipped_start < clipped_end {
            insert_interval(
                &mut self.kept.unreachable_samples,
                clipped_start as u64..clipped_end as u64,
            );
        }
    }

    /// Reads some signed sectors, waiting for the drive if it goes away.
    /// `None` if they cannot be read.
    fn read_signed_internal(
        &mut self,
        sector: i32,
        count: u32,
        extras: Extras,
    ) -> Result<Option<Block>, Error> {
        for lost in 0.. {
            let mut request = extras;
            request.c2 &= self.extras.c2;
            request.subcode &= self.extras.subcode;
            let mut result = self.drive.read_signed(sector, count, request);
            if matches!(result, Err(Fault::Unsupported)) && request.c2 && self.options.c2_force {
                self.extras.c2 = false;
                request.c2 = false;
                result = self.drive.read_signed(sector, count, request);
            }
            match result {
                Ok(block) => {
                    for s in sector..sector.saturating_add(count as i32) {
                        // One it still held pushes no other out.
                        self.loads += u64::from(!self.held_signed(s));
                        let loads = self.loads;
                        if let Some(at) = self.idx(s)
                            && let Some(last) = self.read_at.get_mut(at)
                        {
                            *last = loads;
                        }
                    }
                    return Ok(Some(block));
                }
                Err(Fault::Unreadable | Fault::Unsupported) => return Ok(None),
                Err(Fault::Gone) => {
                    self.wait_for_drive()?;
                    // Some damage makes a drive start itself again each time.
                    if lost >= LOSSES {
                        return Ok(None);
                    }
                }
                Err(fault) => return Err(Error::Drive(fault)),
            }
        }
        Ok(None)
    }

    /// Whether the drive can still hold a sector in its cache.
    fn held_signed(&self, sector: i32) -> bool {
        let last = self
            .idx(sector)
            .and_then(|at| self.read_at.get(at).copied())
            .unwrap_or(0);
        last > 0 && self.loads - last < u64::from(self.options.cache)
    }

    /// Makes sure of the disc after a while in which nothing was read, when
    /// another could have been put in unnoticed.
    fn same_disc(&mut self) -> Result<(), Error> {
        if self.drive.toc().ok().as_ref() == Some(&self.toc) {
            return Ok(());
        }
        self.wait_for_drive()
    }

    /// Scans across all cleanly read/settled/proven non-negative sectors to
    /// pick up to 3 distributed non-silent anchor sectors for reconnect
    /// continuity verification.
    fn reconnect_anchors(&mut self) -> Result<Vec<(u32, u32)>, Error> {
        self.continuity_anchors(&[])
    }

    /// Scans across retained cleanly read/settled/proven non-negative sectors
    /// outside `excluded` to pick up to 3 distributed non-silent anchor sectors
    /// for pressing continuity verification.
    fn continuity_anchors(&mut self, excluded: &[Range<i32>]) -> Result<Vec<(u32, u32)>, Error> {
        let candidates: Vec<u32> = (self.from..self.end.min(self.to))
            .filter(|&sector| {
                let s = sector as i32;
                if !self.in_scope(s) || excluded.iter().any(|r| r.contains(&s)) {
                    return false;
                }
                let ev = self.evidence_at_signed(s);
                ev.reads >= 1
                    && !ev.had_error
                    && !ev.had_disagreement
                    && matches!(
                        self.state_signed(s),
                        State::Read | State::Settled | State::Proven
                    )
            })
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let mut check_non_silent = |sector: u32| -> Result<Option<(u32, u32)>, Error> {
            let audio = self.spool.read(sector)?;
            Ok(audio
                .iter()
                .any(|b| *b != 0)
                .then(|| (sector, crc32fast::hash(&audio))))
        };
        let mut anchors = Vec::with_capacity(3);
        // 1. Scan forward from the beginning for the first non-silent sector.
        let mut first_idx = None;
        for (idx, &sector) in candidates.iter().enumerate() {
            if let Some(anchor) = check_non_silent(sector)? {
                anchors.push(anchor);
                first_idx = Some(idx);
                break;
            }
        }
        let Some(first_idx) = first_idx else {
            return Ok(anchors);
        };
        // 2. Scan backward from the end for the last non-silent sector.
        let mut last_idx = None;
        for (idx, &sector) in candidates.iter().enumerate().skip(first_idx + 1).rev() {
            if let Some(anchor) = check_non_silent(sector)? {
                anchors.push(anchor);
                last_idx = Some(idx);
                break;
            }
        }
        // 3. Scan outward from the midpoint between first and last for a third anchor.
        if let Some(last_idx) = last_idx
            && last_idx > first_idx + 1
        {
            let mid = first_idx + (last_idx - first_idx) / 2;
            let max_delta = (mid - first_idx).max(last_idx - mid);
            for delta in 0..max_delta {
                let probes = [mid.checked_add(delta), mid.checked_sub(delta)];
                for probe in probes.into_iter().flatten() {
                    if probe > first_idx
                        && probe < last_idx
                        && let Some(&sector) = candidates.get(probe)
                        && let Some(anchor) = check_non_silent(sector)?
                    {
                        anchors.push(anchor);
                        return Ok(anchors);
                    }
                }
            }
        }
        Ok(anchors)
    }

    /// Verifies that the reconnected disc has matching audio at anchor sectors.
    /// When non-silent clean audio was previously read, requires at least one
    /// readable anchor to match and aborts on any mismatch or if all anchors
    /// are unreadable.
    fn verify_reconnect_continuity(&mut self, anchors: &[(u32, u32)]) -> Result<(), Error> {
        if anchors.is_empty() {
            return Ok(());
        }
        let mut matched = 0_usize;
        for &(sector, expected_crc) in anchors {
            match self.drive.read(sector, 1, Extras::default()) {
                Ok(block) => {
                    if let Some(sec) = block.sectors().next() {
                        if crc32fast::hash(sec.audio) != expected_crc {
                            return Err(Error::Drive(Fault::AnotherDisc));
                        }
                        matched += 1;
                    }
                }
                Err(Fault::Unreadable) => {}
                Err(fault) => return Err(Error::Drive(fault)),
            }
        }
        if matched == 0 {
            return Err(Error::Drive(Fault::Gone));
        }
        Ok(())
    }

    /// Waits until the drive is back with the same disc, or stops on permanent
    /// errors (`Denied` past grace window, `Unsupported`, `Refused`, `InUse`)
    /// or audio continuity mismatch.
    fn wait_for_drive(&mut self) -> Result<(), Error> {
        let anchors = self.reconnect_anchors()?;
        self.times_away += 1;
        self.tell(Event::Away(true))?;
        let mut denied_streak = 0_u32;
        loop {
            match self.drive.reopen() {
                Ok(()) => match self.drive.toc() {
                    Ok(toc) if toc == self.toc => {
                        // Re-verify extras and check audio continuity!
                        let raw_extras = self.drive.extras();
                        self.extras = effective_extras(raw_extras, &self.options);
                        self.verify_reconnect_continuity(&anchors)?;
                        self.apply_speed(None);
                        return self.tell(Event::Away(false));
                    }
                    Ok(_) | Err(Fault::Gone | Fault::Unreadable | Fault::AnotherDisc) => {
                        denied_streak = 0;
                    }
                    Err(Fault::Denied) => {
                        denied_streak += 1;
                        if denied_streak >= RECONNECT_DENIED_GRACE {
                            return Err(Error::Drive(Fault::Denied));
                        }
                    }
                    Err(fault) => return Err(Error::Drive(fault)),
                },
                Err(Fault::Gone | Fault::Unreadable | Fault::AnotherDisc) => {
                    denied_streak = 0;
                }
                Err(Fault::Denied) => {
                    denied_streak += 1;
                    if denied_streak >= RECONNECT_DENIED_GRACE {
                        return Err(Error::Drive(Fault::Denied));
                    }
                }
                Err(fault) => return Err(Error::Drive(fault)),
            }
            self.drive.wait();
            self.tell(Event::Away(true))?;
        }
    }

    /// Reads signed sectors and hands each over, or `None` for one that cannot
    /// be read: a stretch that fails is read again sector by sector.
    ///
    /// Negative lead-in sectors (`< 0`) are read one sector at a time with
    /// `Extras::default()`. Lead-out sectors (`>= self.end`) walk sequentially
    /// through `end - STEPS .. target` and then one sector at a time across
    /// `sectors`.
    fn each_sector_signed(
        &mut self,
        sectors: Range<i32>,
        extras: Extras,
        take: &mut TakeSigned<'_, Self>,
    ) -> Result<(), Error> {
        let count = (i64::from(sectors.end) - i64::from(sectors.start)).max(0) as u32;
        if count == 0 {
            return Ok(());
        }
        if (sectors.start < 0 && !self.options.overread_lead_in)
            || (sectors.start >= self.end as i32 && !self.options.overread_lead_out)
        {
            for sector in sectors {
                take(self, sector, None)?;
            }
            return Ok(());
        }
        if sectors.start < 0 {
            for sector in sectors {
                self.check_cancelled()?;
                if let Some(block) = self.read_signed_internal(sector, 1, Extras::default())? {
                    self.overread_lead_in = true;
                    take(self, sector, block.sectors().next())?;
                } else {
                    take(self, sector, None)?;
                }
            }
            return Ok(());
        }
        let end_signed = self.end as i32;
        if sectors.start >= end_signed {
            // Sequential walk-up from inside the program through every
            // intermediate lead-out sector up to `sectors.start`.
            let walk_from = self.end.saturating_sub(STEPS).max(self.from) as i32;
            for sector in walk_from..sectors.start {
                self.check_cancelled()?;
                self.read_signed_internal(sector, 1, Extras::default())?;
            }
            for sector in sectors {
                self.check_cancelled()?;
                if let Some(block) = self.read_signed_internal(sector, 1, Extras::default())? {
                    self.overread_lead_out = true;
                    take(self, sector, block.sectors().next())?;
                } else {
                    take(self, sector, None)?;
                }
            }
            return Ok(());
        }
        if let Some(block) = self.read_signed_internal(sectors.start, count, extras)? {
            for (sector, read) in sectors.zip(block.sectors()) {
                take(self, sector, Some(read))?;
            }
        } else if count == 1 {
            take(self, sectors.start, None)?;
        } else {
            for sector in sectors {
                self.check_cancelled()?;
                self.each_sector_signed(sector..sector + 1, extras, take)?;
            }
        }
        Ok(())
    }

    /// What to ask for beside the audio: outside `[0..end)`, nothing.
    fn extras_at_signed(&self, sector: i32, subcode: bool) -> Extras {
        if sector >= 0 && sector < self.end as i32 {
            Extras {
                subcode: subcode && self.extras.subcode,
                ..self.extras
            }
        } else {
            Extras::default()
        }
    }

    /// Signed sectors gathered into stretches to read at once, never crossing
    /// `0` or `self.end`.
    fn stretches_signed(&self, sectors: &[i32], gap: i32, most: u32) -> Vec<Range<i32>> {
        let end_signed = self.end as i32;
        let mut lead_in = Vec::new();
        let mut within = Vec::new();
        let mut past = Vec::new();
        for &sector in sectors {
            if sector < 0 {
                lead_in.push(sector);
            } else if sector < end_signed {
                within.push(sector);
            } else {
                past.push(sector);
            }
        }
        let mut stretches = runs_signed(&lead_in, gap, most);
        stretches.extend(runs_signed(&within, gap, most));
        stretches.extend(runs_signed(&past, gap, most));
        stretches
    }

    /// Everything after the first reading.
    fn go_on(
        mut self,
        parity: &mut FetchParity<'_>,
        tc_tracks: &[usize],
        tc_htoa: bool,
    ) -> Result<Rip, Error> {
        self.look_for_other_pressings()?;
        match self.options.mode {
            RipMode::Burst => {
                for sector in self.suspects.iter().copied().collect::<Vec<_>>() {
                    if !self.in_scope(sector) {
                        continue;
                    }
                    self.set_evidence_state_signed(sector, EvidenceState::Doubtful);
                    self.mark_signed(sector..sector + 1, State::Doubtful)?;
                }
            }
            RipMode::TestAndCopy => {
                self.read_again_all(tc_tracks, tc_htoa)?;
                self.settle_suspects()?;
                if !self.partial {
                    self.repair(parity)?;
                }
            }
            RipMode::Secure => {
                self.read_again()?;
                self.settle_suspects()?;
                // If settling mutated a boundary sector and invalidated a
                // one-pass neighbor's proof, re-read its newly uncovered
                // single-pass sectors (bounded to 2 follow-up rounds).
                for _ in 0..2 {
                    if !self.proofs_invalidated {
                        break;
                    }
                    self.proofs_invalidated = false;
                    self.read_again()?;
                    self.settle_suspects()?;
                }
                if !self.partial {
                    self.repair(parity)?;
                }
            }
        }
        self.finish()
    }

    /// Records Pass-1 Test CRCs in [`RipMode::TestAndCopy`] strictly from Pass 1 PCM.
    fn record_test_crcs(&mut self, tracks: &[usize], include_htoa: bool) -> Result<(), Error> {
        let hidden = self.toc.hidden_sectors();
        if include_htoa && hidden > 0 {
            let stats = self.measure(0..i64::from(hidden) * SECTOR_SAMPLES as i64)?;
            self.kept.htoa_test_crc = Some(stats.crc);
            self.kept.htoa_copy_crc = None;
            self.kept.htoa_test_copy_inconclusive = false;
        }
        for &track in tracks {
            let samples = self.samples_of(track);
            let stats = self.measure(samples)?;
            if let Some(slot) = self.kept.test_crcs.get_mut(track) {
                *slot = Some(stats.crc);
            }
            if let Some(slot) = self.kept.copy_crcs.get_mut(track) {
                *slot = None;
            }
            if let Some(slot) = self.kept.test_copy_inconclusive.get_mut(track) {
                *slot = false;
            }
        }
        Ok(())
    }

    /// The first reading of signed sectors (including negative lead-in overread).
    fn read_once_signed(&mut self, sectors: Range<i32>) -> Result<(), Error> {
        if sectors.is_empty() {
            return Ok(());
        }
        self.tell(Event::Phase(Phase::Reading))?;
        self.apply_speed(None);
        let mut at = sectors.start;
        let mut checked = (0..self.audio.len())
            .find(|track| {
                self.selected_tracks.contains(track)
                    && self.spool.sectors_of_signed(self.samples_of(*track)).end > at
            })
            .unwrap_or(self.audio.len());
        let end_signed = self.end as i32;
        while at < sectors.end {
            self.check_cancelled()?;
            // Never mix lead-in (< 0), program (0..end), and lead-out (>= end).
            let limit = if at < 0 {
                0.min(sectors.end)
            } else if at < end_signed {
                end_signed.min(sectors.end)
            } else {
                sectors.end
            };
            let extras = self.extras_at_signed(at, self.retry_scope.is_none());
            let next = at.saturating_add(chunk(extras) as i32).min(limit);
            self.each_sector_signed(at..next, extras, &mut |rip, sector, read| {
                rip.take_first_signed(sector, read)
            })?;
            self.show_signed(at..next)?;
            at = next;
            while self.retry_scope.is_none() && checked < self.audio.len() {
                if !self.selected_tracks.contains(&checked) {
                    checked += 1;
                    continue;
                }
                let Some((_, end)) = self.audio.get(checked).copied() else {
                    break;
                };
                let last = i64::from(end) * SECTOR_SAMPLES as i64;
                if self.spool.sectors_of_signed(last - 1..last).end > at && at < sectors.end {
                    break;
                }
                if self.options.mode != RipMode::TestAndCopy {
                    self.check(checked, 0)?;
                }
                checked += 1;
            }
        }
        Ok(())
    }

    fn take_first_signed(&mut self, sector: i32, read: Option<Sector<'_>>) -> Result<(), Error> {
        let end_signed = self.end as i32;
        let state = match read {
            Some(read) => {
                self.spool.write_signed(sector, read.audio)?;
                if let Some(at) = self.idx(sector)
                    && let Some(print) = self.kept.prints.get_mut(at)
                {
                    *print = crc32fast::hash(read.audio);
                }
                if sector >= 0
                    && let Some(subcode) = read.subcode
                {
                    self.kept.notes.note(sector as u32, subcode);
                }
                let flagged = read.flagged();
                if flagged {
                    self.kept.c2_flagged_reads = self.kept.c2_flagged_reads.saturating_add(1);
                    self.record_independent_read_signed(sector, true);
                    self.suspects.insert(sector);
                    if let Some(c2) = read.c2
                        && self.seed_c2.len() < MAX_SEED_C2
                    {
                        self.seed_c2.insert(sector, c2.to_vec());
                    } else if let Some(at) = self.idx(sector)
                        && let Some(ev) = self.kept.evidence.get_mut(at)
                    {
                        // C2 mask discarded due to seed budget: NEVER feed pass-1
                        // audio into voting as clean!
                        ev.seed_discarded = true;
                    }
                    self.set_evidence_state_signed(sector, EvidenceState::SinglePass);
                    State::Suspect
                } else {
                    self.record_independent_read_signed(sector, false);
                    self.set_evidence_state_signed(sector, EvidenceState::SinglePass);
                    State::Read
                }
            }
            // Before sector 0 or past the end of the disc there is only what the
            // offset asks for: record the exact clipped unreachable sample interval.
            None if sector < 0 || sector >= end_signed => {
                self.spool
                    .write_signed(sector, &[0; crate::toc::SECTOR_BYTES])?;
                self.record_unreachable_sector(sector);
                self.set_evidence_state_signed(sector, EvidenceState::EdgeUnreachable);
                State::Settled
            }
            None => {
                if let Some(at) = self.idx(sector)
                    && let Some(ev) = self.kept.evidence.get_mut(at)
                {
                    ev.had_error = true;
                    ev.seed_discarded = true;
                }
                self.suspects.insert(sector);
                State::Suspect
            }
        };
        self.set_state_signed(sector, state);
        Ok(())
    }

    fn samples_of(&self, track: usize) -> Range<i64> {
        self.audio.get(track).map_or(0..0, |(entry, end)| {
            i64::from(entry.start) * SECTOR_SAMPLES as i64..i64::from(*end) * SECTOR_SAMPLES as i64
        })
    }

    /// The part of the disc that CTDB's sums and parity cover.
    fn covered(&self) -> Range<i64> {
        let start = self.samples_of(0).start;
        let end = self.samples_of(self.audio.len() - 1).end;
        let covered = ctdb::covered((end - start) as usize);
        start + covered.start as i64..start + covered.end as i64
    }

    /// The part of a track that is in it.
    fn covered_of(&self, track: usize) -> Range<i64> {
        let (samples, covered) = (self.samples_of(track), self.covered());
        let start = samples.start.max(covered.start).min(samples.end);
        start..samples.end.min(covered.end).max(start)
    }

    fn place(&self, track: usize) -> Place {
        Place {
            first: track == 0,
            last: track + 1 == self.audio.len(),
        }
    }

    /// Both databases' sums of a track, taken this many samples later.
    fn sum(&mut self, track: usize, shift: i32) -> Result<(Sums, u32), Error> {
        let samples = self.samples_of(track);
        let place = self.place(track);
        let length = (samples.end - samples.start) as usize;
        let mut accurate = accuraterip::Summing::new(length, place);
        let mut crc = crc32fast::Hasher::new();
        let covered = self.covered_of(track);
        let kept = (covered.start - samples.start) as usize..(covered.end - samples.start) as usize;
        let mut at = 0;
        while at < length {
            self.check_cancelled()?;
            let count = (1 << 18).min(length - at);
            let piece = self
                .spool
                .samples(samples.start + at as i64 + i64::from(shift), count)?;
            accurate.feed(&piece);
            let from = kept.start.saturating_sub(at).min(count);
            let to = kept.end.saturating_sub(at).min(count);
            crc.update(&bytes(piece.get(from..to).unwrap_or_default()));
            at += count;
        }
        Ok((accurate.sums(), crc.finalize()))
    }

    /// Exact sample range covered by an AccurateRip proof at `shift`.
    fn ar_covered_range(&self, track: usize, shift: i32) -> Range<i64> {
        let samples = self.samples_of(track);
        let length = (samples.end - samples.start) as usize;
        let covered = accuraterip::covered(length, self.place(track));
        (samples.start + covered.start as i64 + i64::from(shift))
            ..(samples.start + covered.end as i64 + i64::from(shift))
    }

    /// Builds a [`Vouched`] record keeping strong-proof intervals (ARv2 and/or
    /// CTDB) strictly separate from ARv1-only coverage.
    fn build_vouched(&self, track: usize, proof: Proof, sums: Sums, crc: u32) -> Option<Vouched> {
        if !proof.found() {
            return None;
        }
        let ar_samples = proof
            .accurate_rip
            .map(|m| self.ar_covered_range(track, m.shift));
        let ctdb_samples = (proof.ctdb > 0).then(|| self.covered_of(track));
        let mut strong_samples = Vec::new();
        if proof.accurate_rip.is_some_and(|m| m.matched_v2)
            && let Some(range) = ar_samples.clone()
            && !range.is_empty()
        {
            strong_samples.push(range);
        }
        if proof.ctdb > 0
            && let Some(range) = ctdb_samples.clone()
            && !range.is_empty()
        {
            strong_samples.push(range);
        }
        Some(Vouched {
            proof,
            ar_samples,
            ctdb_samples,
            strong_samples,
            sums,
            crc,
        })
    }

    /// Looks a track up in what the databases gave, taken this many samples
    /// later than its table of contents says.
    fn check(&mut self, track: usize, shift: i32) -> Result<bool, Error> {
        let (sums, crc) = self.sum(track, shift)?;
        let ar = accuraterip::find(sums, track, shift, &self.known.pressings);
        // CTDB track CRCs are always at shift 0.
        let ctdb_conf = if shift == 0 {
            ctdb::confidence(&self.known.entries, track, crc)
        } else {
            0
        };
        let proof = Proof {
            accurate_rip: ar,
            ctdb: ctdb_conf,
        };
        let Some(vouched) = self.build_vouched(track, proof, sums, crc) else {
            return Ok(false);
        };
        let intervals = vouched.all_intervals();
        if let Some(slot) = self.kept.vouched.get_mut(track) {
            *slot = Some(vouched);
        }
        for interval in intervals {
            let sectors = self.spool.sectors_of_signed(interval);
            for sector in sectors.clone() {
                // Only mark Proven (and remove from recovery) when every sample in
                // the sector is vouched, AND for C2/unreadable/disagreeing sectors
                // require strong coverage (ARv2 or CTDB, NEVER ARv1 alone!).
                if self.in_scope(sector) && self.vouched_for_sector_signed(sector) {
                    self.set_state_signed(sector, State::Proven);
                    let ev_state = if self.vouched_for(self.samples_in_signed(sector), true) {
                        EvidenceState::ProvenStrong
                    } else {
                        EvidenceState::ProvenV1Only
                    };
                    self.set_evidence_state_signed(sector, ev_state);
                    self.suspects.remove(&sector);
                    self.seed_c2.remove(&sector);
                    self.seed_second.remove(&sector);
                }
            }
            self.show_signed(sectors)?;
        }
        let number = self.audio.get(track).map_or(0, |(entry, _)| entry.number);
        self.tell(Event::Proven(number, proof))?;
        Ok(true)
    }

    fn proven(&self, track: usize) -> bool {
        matches!(self.kept.vouched.get(track), Some(Some(_)))
    }

    /// The samples of a signed sector as the drive counts them.
    fn samples_in_signed(&self, sector: i32) -> Range<i64> {
        let first = self.spool.sample_of_signed(sector);
        first..first + SECTOR_SAMPLES as i64
    }

    /// Whether the databases' sums cover all of these samples between them.
    /// When `require_strong` is true, ONLY ARv2 and CTDB intervals count
    /// (never ARv1-only intervals).
    fn vouched_for(&self, samples: Range<i64>, require_strong: bool) -> bool {
        if samples.is_empty() {
            return true;
        }
        let mut intervals: Vec<Range<i64>> = Vec::new();
        for v in self.kept.vouched.iter().flatten() {
            if require_strong {
                intervals.extend(v.strong_samples.iter().cloned());
            } else {
                intervals.extend(v.all_intervals());
            }
        }
        intervals.sort_by_key(|r| r.start);
        let mut at = samples.start;
        for interval in intervals {
            if interval.start <= at {
                at = at.max(interval.end);
            }
        }
        at >= samples.end
    }

    /// Whether `sector` is completely vouched, requiring strong coverage
    /// (ARv2 or CTDB) if the sector experienced C2, unreadable, or disagreeing
    /// reads, or is currently suspect/doubtful.
    fn vouched_for_sector_signed(&self, sector: i32) -> bool {
        let ev = self.evidence_at_signed(sector);
        let require_strong = ev.had_error
            || ev.had_disagreement
            || self.suspects.contains(&sector)
            || matches!(self.state_signed(sector), State::Suspect | State::Doubtful);
        self.vouched_for(self.samples_in_signed(sector), require_strong)
    }

    /// Whether a signed sector is in doubt within `samples`.
    ///
    /// Any unresolved suspect/doubtful sector (whether from C2, read error,
    /// disagreement, or cache-eviction failure) can only be excluded by strong
    /// database coverage (`ARv2` or `CTDB`), never by ARv1-only coverage.
    fn doubts_signed(&self, sector: i32, samples: &Range<i64>) -> bool {
        let own = self.samples_in_signed(sector);
        let shared = own.start.max(samples.start)..own.end.min(samples.end);
        if !self.suspects.contains(&sector) || shared.is_empty() {
            return false;
        }
        !self.vouched_for(shared, true)
    }

    /// Whether `sector` is verified for all samples it shares with `samples`:
    /// either an unreachable edge (governed by `strict_edges`), locally agreed
    /// without unresolved suspicion, or covered by database proofs (requiring
    /// strong ARv2/CTDB coverage whenever the sector had errors, disagreement,
    /// or unresolved suspicion).
    fn sector_verified_for_samples(&self, sector: i32, samples: &Range<i64>) -> bool {
        let ev = self.evidence_at_signed(sector);
        if ev.state == EvidenceState::EdgeUnreachable {
            return true;
        }
        let own = self.samples_in_signed(sector);
        let shared = own.start.max(samples.start)..own.end.min(samples.end);
        if shared.is_empty() {
            return true;
        }
        let suspect = self.suspects.contains(&sector)
            || matches!(self.state_signed(sector), State::Suspect | State::Doubtful);
        if ev.local_agreed && !suspect {
            return true;
        }
        let require_strong = ev.had_error || ev.had_disagreement || suspect;
        self.vouched_for(shared, require_strong)
    }

    /// Reconciles one `State::Proven` sector after a proof withdrawal or
    /// downgrade, never manufacturing `TwoPassAgreed` from `reads >= 2` when
    /// `!ev.local_agreed`.
    fn reconcile_proven_sector(&mut self, sector: i32, final_pass: bool) -> bool {
        if !self.in_scope(sector) || self.state_signed(sector) != State::Proven {
            return false;
        }
        if self.vouched_for_sector_signed(sector) {
            let ev_state = if self.vouched_for(self.samples_in_signed(sector), true) {
                EvidenceState::ProvenStrong
            } else {
                EvidenceState::ProvenV1Only
            };
            self.set_evidence_state_signed(sector, ev_state);
            return false;
        }
        let ev = self.evidence_at_signed(sector);
        let (new_state, new_ev) = if ev.local_agreed {
            let settled_ev = if self.kept.voted.contains(&sector) {
                EvidenceState::SettledVoted
            } else if ev.had_error || ev.had_disagreement {
                EvidenceState::SettledAgreed
            } else {
                EvidenceState::TwoPassAgreed
            };
            (State::Settled, settled_ev)
        } else if final_pass {
            self.suspects.insert(sector);
            (State::Doubtful, EvidenceState::Doubtful)
        } else if ev.had_error || ev.had_disagreement {
            self.suspects.insert(sector);
            (State::Suspect, EvidenceState::SinglePass)
        } else if ev.reads >= 1 {
            (State::Read, EvidenceState::SinglePass)
        } else {
            (State::Unread, EvidenceState::Unread)
        };
        self.set_state_signed(sector, new_state);
        self.set_evidence_state_signed(sector, new_ev);
        true
    }

    /// Invalidates every track proof whose covered sample interval intersects
    /// `changed_samples`, reconciling uncovered sectors strictly from
    /// `local_agreed` and `had_error`/`had_disagreement`.
    fn invalidate_vouched_intersecting(
        &mut self,
        changed_samples: Range<i64>,
    ) -> Result<(), Error> {
        if changed_samples.is_empty() {
            return Ok(());
        }
        let mut invalidated_ranges = Vec::new();
        for track in 0..self.audio.len() {
            let Some(slot) = self.kept.vouched.get_mut(track) else {
                continue;
            };
            let matches = slot
                .as_ref()
                .is_some_and(|v| v.intersects(&changed_samples));
            if matches {
                if let Some(old) = slot.take() {
                    invalidated_ranges.extend(old.all_intervals());
                }
                self.proofs_invalidated = true;
            }
        }
        for covered in invalidated_ranges {
            let sectors = self.spool.sectors_of_signed(covered);
            for sector in sectors.clone() {
                self.reconcile_proven_sector(sector, false);
            }
            self.show_signed(sectors)?;
        }
        Ok(())
    }

    /// Takes back every sum that covers any of these signed sectors, which are
    /// to be read again: a sector can hold the end of one track and the start
    /// of the next.
    fn forget_signed(&mut self, sectors: Range<i32>) -> Result<(), Error> {
        if sectors.is_empty() {
            return Ok(());
        }
        let samples =
            self.samples_in_signed(sectors.start).start..self.samples_in_signed(sectors.end).start;
        self.invalidate_vouched_intersecting(samples)
    }

    /// Whether rips that are the same as this one in another track differ in
    /// this one. A silent track is the same on any disc, and says nothing.
    fn odd_one_out(&self, track: usize) -> bool {
        let same = |of: &dyn Fn(usize, &Vouched) -> bool| {
            self.kept
                .vouched
                .iter()
                .enumerate()
                .any(|(track, vouched)| {
                    vouched.as_ref().is_some_and(|vouched| {
                        (vouched.sums.v1, vouched.sums.v2) != (0, 0) && of(track, vouched)
                    })
                })
        };
        let pressing = self.known.pressings.iter().any(|pressing| {
            let entry = |track: usize| pressing.tracks.get(track);
            entry(track).is_some_and(|entry| u32::from(entry.confidence) >= TRUSTED)
                && same(&|track, vouched| {
                    entry(track).is_some_and(|entry| {
                        entry.confidence > 0
                            && (entry.sum == vouched.sums.v1 || entry.sum == vouched.sums.v2)
                    })
                })
        });
        !self.proven(track)
            && (pressing
                || self.known.entries.iter().any(|entry| {
                    entry.confidence >= TRUSTED
                        && same(&|track, vouched| entry.tracks.get(track) == Some(&vouched.crc))
                }))
    }

    /// Searches AccurateRip shifted pressings for all currently unproven
    /// selected tracks.
    fn check_shifted_pressings(&mut self) -> Result<(), Error> {
        let mut shifts: BTreeMap<i32, u32> = BTreeMap::new();
        for track in self.selected_tracks.clone() {
            self.check_cancelled()?;
            if self.proven(track) {
                continue;
            }
            let samples = self.samples_of(track);
            let reach = accuraterip::REACH as i64;
            // Only what the probe can fall in.
            let count = (samples.end - samples.start + 2 * reach) as usize;
            let count = count.min(451 * SECTOR_SAMPLES + 2 * reach as usize);
            let around = self.spool.samples(samples.start - reach, count)?;
            for shift in accuraterip::shifts(&around, track, &self.known.pressings) {
                *shifts.entry(shift).or_default() += 1;
            }
        }
        shifts.remove(&0);
        // One pressing has one shift. The one most tracks point to is tried
        // first.
        let mut shifts: Vec<(i32, u32)> = shifts.into_iter().collect();
        shifts.sort_by_key(|(shift, tracks)| (std::cmp::Reverse(*tracks), shift.abs()));
        for (shift, _) in shifts.into_iter().take(16) {
            for track in self.selected_tracks.clone() {
                self.check_cancelled()?;
                if !self.proven(track) {
                    self.check(track, shift)?;
                }
            }
        }
        Ok(())
    }

    /// Whether the disc is one the databases know with its audio shifted.
    fn look_for_other_pressings(&mut self) -> Result<(), Error> {
        if self.options.mode == RipMode::TestAndCopy {
            // In TestAndCopy, wait until Pass 2 completes before checking proofs.
            return Ok(());
        }
        self.check_shifted_pressings()
    }

    /// Reads again what nothing vouches for yet (`State::Read`).
    fn read_again(&mut self) -> Result<(), Error> {
        let wanted: Vec<i32> = (self.from_signed..self.to_signed)
            .filter(|sector| self.in_scope(*sector) && self.state_signed(*sector) == State::Read)
            .collect();
        self.read_second_pass_signed(&wanted, None, None)
    }

    /// Pass 2 of [`RipMode::TestAndCopy`]: runs a full cache-defeated Pass 2
    /// over every requested track's audio range, computes raw Pass-2 `copy_crc`
    /// directly from Pass 2 bytes BEFORE retiring suspects or falling back to
    /// Pass 1 bytes, and marks tracks inconclusive whenever cache eviction fails.
    fn read_again_all(&mut self, tracks: &[usize], include_htoa: bool) -> Result<(), Error> {
        let mut wanted_set: BTreeSet<i32> = BTreeSet::new();
        let mut inconclusive_sectors: BTreeSet<i32> = BTreeSet::new();
        let hidden = self.toc.hidden_sectors();
        if include_htoa && hidden > 0 {
            let htoa_samples = 0..i64::from(hidden) * SECTOR_SAMPLES as i64;
            for sector in self.spool.sectors_of_signed(htoa_samples) {
                if self.evidence_at_signed(sector).state == EvidenceState::EdgeUnreachable {
                    inconclusive_sectors.insert(sector);
                } else {
                    wanted_set.insert(sector);
                }
            }
        }
        for &track in tracks {
            let samples = self.samples_of(track);
            for sector in self.spool.sectors_of_signed(samples) {
                if self.evidence_at_signed(sector).state == EvidenceState::EdgeUnreachable {
                    inconclusive_sectors.insert(sector);
                } else {
                    wanted_set.insert(sector);
                }
            }
        }
        let wanted: Vec<i32> = wanted_set.into_iter().collect();
        let mut pass2_spool = if !wanted.is_empty() {
            let mut spool =
                Spool::new_signed(self.from_signed..self.to_signed, self.options.offset)?;
            self.read_second_pass_signed(
                &wanted,
                Some(&mut spool),
                Some(&mut inconclusive_sectors),
            )?;
            Some(spool)
        } else {
            None
        };
        if include_htoa && hidden > 0 {
            let htoa_samples = 0..i64::from(hidden) * SECTOR_SAMPLES as i64;
            let htoa_sectors = self.spool.sectors_of_signed(htoa_samples.clone());
            let bad = htoa_sectors
                .clone()
                .any(|s| inconclusive_sectors.contains(&s));
            if bad || pass2_spool.is_none() {
                self.kept.htoa_test_crc = None;
                self.kept.htoa_copy_crc = None;
                self.kept.htoa_test_copy_inconclusive = true;
            } else if let Some(spool) = pass2_spool.as_mut() {
                let stats = measure_spool(spool, self.watch, self.to, htoa_samples)?;
                self.kept.htoa_copy_crc = Some(stats.crc);
                self.kept.htoa_test_copy_inconclusive = false;
            }
        }
        for &track in tracks {
            let samples = self.samples_of(track);
            let track_sectors = self.spool.sectors_of_signed(samples.clone());
            let bad = track_sectors
                .clone()
                .any(|s| inconclusive_sectors.contains(&s));
            if bad || pass2_spool.is_none() {
                if let Some(slot) = self.kept.test_crcs.get_mut(track) {
                    *slot = None;
                }
                if let Some(slot) = self.kept.copy_crcs.get_mut(track) {
                    *slot = None;
                }
                if let Some(slot) = self.kept.test_copy_inconclusive.get_mut(track) {
                    *slot = true;
                }
            } else if let Some(spool) = pass2_spool.as_mut() {
                let stats = measure_spool(spool, self.watch, self.to, samples)?;
                if let Some(slot) = self.kept.copy_crcs.get_mut(track) {
                    *slot = Some(stats.crc);
                }
                if let Some(slot) = self.kept.test_copy_inconclusive.get_mut(track) {
                    *slot = false;
                }
            }
        }
        let all_selected = self.selected_tracks.clone();
        self.check_unproven(all_selected)?;
        self.check_shifted_pressings()
    }

    fn read_second_pass_signed(
        &mut self,
        wanted: &[i32],
        mut pass2_spool: Option<&mut Spool>,
        mut inconclusive_sectors: Option<&mut BTreeSet<i32>>,
    ) -> Result<(), Error> {
        if wanted.is_empty() {
            return Ok(());
        }
        self.tell(Event::Phase(Phase::ReadingAgain))?;
        self.same_disc()?;
        self.apply_speed(None);
        for run in self.stretches_signed(wanted, 0, chunk(self.extras)) {
            self.check_cancelled()?;
            if !self.turn_cache_over_signed(&run)? {
                self.cache_defeated = false;
                for sector in run.clone() {
                    if self.in_scope(sector) {
                        self.suspects.insert(sector);
                        self.set_state_signed(sector, State::Suspect);
                    }
                    if let Some(inc) = inconclusive_sectors.as_deref_mut() {
                        inc.insert(sector);
                    }
                }
                self.show_signed(run)?;
                continue;
            }
            let extras = self.extras_at_signed(run.start, false);
            self.each_sector_signed(run.clone(), extras, &mut |rip, sector, read| {
                let ev_before = rip.evidence_at_signed(sector);
                let first = rip
                    .idx(sector)
                    .and_then(|at| rip.kept.prints.get(at).copied());
                let pass1_unreadable = ev_before.reads == 0;
                let pass2_unreadable = read.is_none();
                if (pass1_unreadable || pass2_unreadable)
                    && let Some(inc) = inconclusive_sectors.as_deref_mut()
                {
                    inc.insert(sector);
                }
                if !rip.in_scope(sector) {
                    // Boundary sector shared with an unselected neighbor during a
                    // scoped Test & Copy retry: copy Pass-2 bytes into pass2_spool
                    // for CRC comparison without mutating the neighbor's evidence.
                    if let Some(read) = read
                        && let Some(p2) = pass2_spool.as_deref_mut()
                    {
                        p2.write_signed(sector, read.audio)?;
                    }
                    return Ok(());
                }
                let had_clean_first = ev_before.reads >= 1 && !ev_before.had_error;
                let same = read.is_some_and(|read| {
                    had_clean_first && !read.flagged() && first == Some(crc32fast::hash(read.audio))
                });
                if let Some(read) = read {
                    if let Some(p2) = pass2_spool.as_deref_mut() {
                        p2.write_signed(sector, read.audio)?;
                    }
                    let flagged = read.flagged();
                    if flagged {
                        rip.kept.c2_flagged_reads = rip.kept.c2_flagged_reads.saturating_add(1);
                    }
                    rip.record_independent_read_signed(sector, flagged);
                    if !same {
                        let pcm_differs = ev_before.reads >= 1
                            && (first != Some(crc32fast::hash(read.audio))
                                || rip.spool.read_signed(sector)? != read.audio);
                        // Two zero-C2 reads of the same sector disagreed -> C2 unreliable!
                        if !flagged && read.c2.is_some() && had_clean_first && pcm_differs {
                            rip.kept.c2_silent_disagreements =
                                rip.kept.c2_silent_disagreements.saturating_add(1);
                        }
                        if pcm_differs
                            && let Some(at) = rip.idx(sector)
                            && let Some(ev) = rip.kept.evidence.get_mut(at)
                        {
                            ev.had_disagreement = true;
                        }
                        rip.suspects.insert(sector);
                        if rip.seed_second.len() < MAX_SEED_SECOND {
                            rip.seed_second.insert(
                                sector,
                                Reading {
                                    audio: read.audio.to_vec(),
                                    c2: read.c2.map(<[u8]>::to_vec),
                                },
                            );
                        }
                    } else {
                        rip.set_local_agreed_signed(sector, EvidenceState::TwoPassAgreed);
                    }
                } else {
                    if let Some(at) = rip.idx(sector)
                        && let Some(ev) = rip.kept.evidence.get_mut(at)
                    {
                        ev.had_error = true;
                    }
                    rip.suspects.insert(sector);
                }
                rip.set_state_signed(sector, if same { State::Settled } else { State::Suspect });
                Ok(())
            })?;
            self.show_signed(run)?;
        }
        Ok(())
    }

    /// Has the next read of these signed sectors come from the disc and not
    /// from the drive's cache, by reading others until it can hold them no
    /// longer. `false` if the disc has too few others.
    fn turn_cache_over_signed(&mut self, sectors: &Range<i32>) -> Result<bool, Error> {
        // A drive reads on past what it is asked for, as far as its cache goes.
        let near = (i64::from(sectors.start) - i64::from(self.options.cache))
            ..(i64::from(sectors.end) + i64::from(RUN_UP));
        let mut left = self.end.saturating_sub(self.from);
        while sectors.clone().any(|sector| self.held_signed(sector)) {
            self.check_cancelled()?;
            if left == 0 {
                return Ok(false);
            }
            if self.filler >= self.end {
                self.filler = self.from;
            }
            let next = (self.filler + chunk(Extras::default())).min(self.end);
            let stretch = self.filler..next;
            self.filler = next;
            left = left.saturating_sub(stretch.len() as u32);
            let apart =
                i64::from(stretch.end) <= near.start || near.end <= i64::from(stretch.start);
            let stretch_signed = stretch.start as i32..stretch.end as i32;
            // Damage takes long to read, and gives nothing. Filler reads are
            // discarded and never mutate spool/evidence, so any clean stretch
            // on the disc may flush the cache even during a scoped retry.
            if apart && self.suspects.range(stretch_signed.clone()).next().is_none() {
                self.read_signed_internal(
                    stretch_signed.start,
                    stretch.len() as u32,
                    Extras::default(),
                )?;
            }
        }
        Ok(true)
    }

    /// Reads suspect sectors in bounded batches (`<= MAX_ACTIVE_SUSPECT_SECTORS`)
    /// using exact incremental [`SectorAccumulator`] histograms so working
    /// memory stays strictly O(bounded) even if the entire disc is damaged.
    fn settle_suspects(&mut self) -> Result<(), Error> {
        if self.suspects.is_empty() {
            return Ok(());
        }
        self.tell(Event::Phase(Phase::Settling))?;
        self.same_disc()?;

        let mut pending: BTreeSet<i32> = self
            .suspects
            .iter()
            .copied()
            .filter(|&s| self.in_scope(s))
            .collect();
        let mut attempted: BTreeSet<i32> = BTreeSet::new();
        while !pending.is_empty() {
            self.check_cancelled()?;
            // Take the next batch of still-suspect sectors (some may have been
            // proven while earlier batches settled).
            let mut batch_sectors = Vec::with_capacity(MAX_ACTIVE_SUSPECT_SECTORS);
            while batch_sectors.len() < MAX_ACTIVE_SUSPECT_SECTORS {
                let Some(sector) = pending.pop_first() else {
                    break;
                };
                if self.suspects.contains(&sector) {
                    attempted.insert(sector);
                    batch_sectors.push(sector);
                }
            }
            if batch_sectors.is_empty() {
                continue;
            }

            // Build exact accumulators ONLY for this batch (<= 16 sectors).
            let mut active: BTreeMap<i32, SectorAccumulator> = BTreeMap::new();
            for &sector in &batch_sectors {
                let mut acc = SectorAccumulator::new();
                let ev = self.evidence_at_signed(sector);
                let saved_c2 = self.seed_c2.remove(&sector);
                if ev.reads >= 1 {
                    // If pass-1 had an error or its C2 mask was discarded by the
                    // seed budget, NEVER feed pass-1 audio as clean (`c2 = None`)!
                    if let Some(saved) = saved_c2 {
                        let audio = self.spool.read_signed(sector)?;
                        if acc.add_reading(&audio, Some(&saved)) {
                            self.kept.c2_silent_disagreements =
                                self.kept.c2_silent_disagreements.saturating_add(1);
                        }
                    } else if !ev.had_error && !ev.seed_discarded {
                        let audio = self.spool.read_signed(sector)?;
                        let c2 = if self.extras.c2 && sector >= 0 && sector < self.end as i32 {
                            Some(vec![0; C2_BYTES])
                        } else {
                            None
                        };
                        if acc.add_reading(&audio, c2.as_deref()) {
                            self.kept.c2_silent_disagreements =
                                self.kept.c2_silent_disagreements.saturating_add(1);
                        }
                    }
                }
                if let Some(second) = self.seed_second.remove(&sector)
                    && acc.add_reading(&second.audio, second.c2.as_deref())
                {
                    self.kept.c2_silent_disagreements =
                        self.kept.c2_silent_disagreements.saturating_add(1);
                }
                active.insert(sector, acc);
            }

            let invalidated_before = self.proofs_invalidated;
            for pass in 0..self.options.rereads {
                self.check_cancelled()?;
                match pass {
                    0 => self.apply_speed(None),
                    8 => self.apply_speed(Some(8)),
                    16 => self.apply_speed(Some(4)),
                    32 => self.apply_speed(None),
                    _ => {}
                }
                let wanted: Vec<i32> = active.keys().copied().collect();
                if wanted.is_empty() {
                    break;
                }
                let max_span = chunk(self.extras).saturating_sub(RUN_UP).max(1);
                for run in self.stretches_signed(&wanted, 2, max_span) {
                    self.check_cancelled()?;
                    if run.clone().all(|sector| !active.contains_key(&sector)) {
                        continue;
                    }
                    if !self.turn_cache_over_signed(&run)? {
                        self.cache_defeated = false;
                        continue;
                    }
                    let mut from = run.start;
                    if from >= 0 && from < self.end as i32 {
                        for _ in 0..RUN_UP {
                            if from <= self.from as i32 || !self.in_scope(from - 1) {
                                break;
                            }
                            from -= 1;
                        }
                    }
                    let extras = self.extras_at_signed(run.start, false);
                    let run_bounds = run.clone();
                    self.each_sector_signed(from..run.end, extras, &mut |rip, sector, read| {
                        // CRITICAL: NEVER count overlapping run-up sectors in
                        // `from..run.start` as independent votes!
                        if !run_bounds.contains(&sector) {
                            return Ok(());
                        }
                        let Some(acc) = active.get_mut(&sector) else {
                            return Ok(());
                        };
                        *rip.kept.rereads.entry(sector).or_default() += 1;
                        if let Some(read) = read {
                            let flagged = read.flagged();
                            if flagged {
                                rip.kept.c2_flagged_reads =
                                    rip.kept.c2_flagged_reads.saturating_add(1);
                            }
                            rip.record_independent_read_signed(sector, flagged);
                            if acc.add_reading(read.audio, read.c2) {
                                rip.kept.c2_silent_disagreements =
                                    rip.kept.c2_silent_disagreements.saturating_add(1);
                            }
                        } else if let Some(at) = rip.idx(sector)
                            && let Some(ev) = rip.kept.evidence.get_mut(at)
                        {
                            ev.had_error = true;
                        }
                        Ok(())
                    })?;
                    let enough = self.effective_enough();
                    for sector in run {
                        self.try_to_settle_active(sector, &mut active, enough)?;
                    }
                }
                // Re-check affected unproven tracks; if newly proven, retire
                // any newly-vouched sectors from both `active` and `suspects`.
                let affected: Vec<usize> = self
                    .selected_tracks
                    .iter()
                    .copied()
                    .filter(|&track| {
                        let own = self.spool.sectors_of_signed(self.samples_of(track));
                        wanted.iter().any(|sector| own.contains(sector))
                    })
                    .collect();
                self.check_unproven(affected)?;
                active.retain(|sector, _| self.suspects.contains(sector));
                if active.is_empty() {
                    break;
                }
            }

            // Finalize any still-doubtful sectors in this batch before dropping
            // the batch's accumulators.
            let enough = self.effective_enough();
            for (sector, acc) in active {
                if !self.suspects.contains(&sector) {
                    continue;
                }
                if acc.readings() > 0 {
                    let audio = match acc.outcome(enough) {
                        Outcome::Agreed(a) | Outcome::Voted(a) | Outcome::Doubtful(a, _) => a,
                    };
                    self.write_sector_and_invalidate(sector, &audio)?;
                }
                self.set_evidence_state_signed(sector, EvidenceState::Doubtful);
                self.mark_signed(sector..sector + 1, State::Doubtful)?;
            }
            // Enqueue any newly added suspects (O(N log N) only if proofs invalidated).
            if self.proofs_invalidated != invalidated_before {
                for &s in &self.suspects {
                    if self.in_scope(s) && !attempted.contains(&s) {
                        pending.insert(s);
                    }
                }
            }
        }
        self.apply_speed(None);
        Ok(())
    }

    /// Writes `audio` to signed `sector` and invalidates any track proof whose
    /// covered sample interval intersects samples that actually changed.
    fn write_sector_and_invalidate(&mut self, sector: i32, audio: &[u8]) -> Result<(), Error> {
        let prev = self.spool.read_signed(sector)?;
        if prev == audio {
            return Ok(());
        }
        self.spool.write_signed(sector, audio)?;
        let base = self.spool.sample_of_signed(sector);
        let mut first_diff = None;
        let mut last_diff = 0_i64;
        for (idx, (a, b)) in prev
            .as_chunks::<4>()
            .0
            .iter()
            .zip(audio.as_chunks::<4>().0.iter())
            .enumerate()
        {
            if a != b {
                let pos = base + idx as i64;
                if first_diff.is_none() {
                    first_diff = Some(pos);
                }
                last_diff = pos + 1;
            }
        }
        if let Some(start) = first_diff {
            self.invalidate_vouched_intersecting(start..last_diff)?;
        }
        Ok(())
    }

    fn try_to_settle_active(
        &mut self,
        sector: i32,
        active: &mut BTreeMap<i32, SectorAccumulator>,
        enough: usize,
    ) -> Result<(), Error> {
        let Some(acc) = active.get(&sector).filter(|a| a.readings() > 0) else {
            return Ok(());
        };
        let (audio, settled_ev) = match acc.outcome(enough) {
            Outcome::Agreed(audio) => (audio, Some(EvidenceState::SettledAgreed)),
            Outcome::Voted(audio) => {
                self.kept.voted.insert(sector);
                (audio, Some(EvidenceState::SettledVoted))
            }
            Outcome::Doubtful(audio, _) => (audio, None),
        };
        self.write_sector_and_invalidate(sector, &audio)?;
        if let Some(ev_state) = settled_ev {
            active.remove(&sector);
            self.suspects.remove(&sector);
            self.set_local_agreed_signed(sector, ev_state);
            self.mark_signed(sector..sector + 1, State::Settled)?;
        }
        Ok(())
    }

    /// Looks up each of these tracks that nothing vouches for, at every shift
    /// another track was found at.
    fn check_unproven(&mut self, tracks: Vec<usize>) -> Result<(), Error> {
        if self.known.pressings.is_empty() && self.known.entries.is_empty() {
            return Ok(());
        }
        let mut shifts = vec![0];
        shifts.extend(
            self.kept
                .vouched
                .iter()
                .flatten()
                .filter_map(|vouched| Some(vouched.proof.accurate_rip?.shift)),
        );
        shifts.sort_unstable();
        shifts.dedup();
        for track in tracks {
            self.check_cancelled()?;
            for shift in &shifts {
                if self.proven(track) || self.check(track, *shift)? {
                    break;
                }
            }
        }
        Ok(())
    }

    /// True when `track` did not match `entry` AND another non-silent track on
    /// this same disc actually matched this same trusted CTDB `entry`.
    fn track_odd_one_out_for_entry(
        &self,
        track: usize,
        entry: &ctdb::Entry,
        track_crcs: &[u32],
    ) -> bool {
        if entry.confidence < TRUSTED || entry.tracks.get(track) == track_crcs.get(track) {
            return false;
        }
        entry
            .tracks
            .iter()
            .zip(track_crcs)
            .enumerate()
            .any(|(idx, (a, b))| {
                idx != track
                    && a == b
                    && self.kept.vouched.get(idx).is_some_and(|v| {
                        v.as_ref().is_some_and(|v| (v.sums.v1, v.sums.v2) != (0, 0))
                    })
            })
    }

    /// Whether `track` has genuine damage, read errors, or odd-one-out
    /// evidence against `entry` making it eligible for CTDB parity repair.
    fn track_eligible_for_repair(
        &self,
        track: usize,
        entry: &ctdb::Entry,
        track_crcs: &[u32],
    ) -> bool {
        if self.proven(track) || !self.selected_tracks.contains(&track) {
            return false;
        }
        let samples = self.samples_of(track);
        let sectors = self.spool.sectors_of_signed(samples.clone());
        let has_doubtful = self
            .suspects
            .iter()
            .any(|s| self.doubts_signed(*s, &samples));
        if has_doubtful {
            return true;
        }
        let has_errors = sectors.clone().any(|s| {
            let ev = self.evidence_at_signed(s);
            ev.had_error
                || ev.had_disagreement
                || self.kept.rereads.contains_key(&s)
                || self.kept.voted.contains(&s)
        });
        if has_errors {
            return true;
        }
        self.track_odd_one_out_for_entry(track, entry, track_crcs)
    }

    /// Puts right what re-reading could not, from the parity of a rip that
    /// others share. Never alters independently settled audio of an alternate
    /// pressing.
    fn repair(&mut self, fetch: &mut FetchParity<'_>) -> Result<(), Error> {
        let known = self.known;
        let unproven = (0..self.audio.len()).filter(|t| !self.proven(*t)).count();
        if unproven == 0 {
            return Ok(());
        }
        let sums = (0..self.audio.len())
            .map(|track| Ok(self.sum(track, 0)?.1))
            .collect::<Result<Vec<u32>, Error>>()?;
        let doubtful = self.suspects.iter().copied().collect::<Vec<_>>();
        for entry in &known.entries {
            self.check_cancelled()?;
            // A rip that is sure of every sector and shares nothing with the
            // entry is of another pressing, not a damaged one.
            let shared = entry
                .tracks
                .iter()
                .zip(&sums)
                .filter(|(a, b)| a == b)
                .count();
            if entry.confidence < TRUSTED
                || (self.retry_scope.is_some()
                    && self
                        .repaired_from
                        .as_ref()
                        .is_some_and(|id| *id != entry.id))
                || entry.parity.is_none()
                || (doubtful.is_empty() && shared == 0)
            {
                continue;
            }
            // At least one track must actually be eligible for repair against this entry.
            if !(0..self.audio.len())
                .any(|track| self.track_eligible_for_repair(track, entry, &sums))
            {
                continue;
            }
            self.tell(Event::Phase(Phase::Repairing))?;
            let Some(right) = fetch(entry).and_then(|f| Checks::from_file(&f, entry.checks)) else {
                continue;
            };
            if self.repair_from(entry, &right, &doubtful, &sums)? {
                self.repaired_from = Some(entry.id.clone());
                return self.check_unproven(self.selected_tracks.clone());
            }
        }
        Ok(())
    }

    fn track_of_sample(&self, sample: i64) -> Option<usize> {
        (0..self.audio.len()).find(|&t| self.samples_of(t).contains(&sample))
    }

    fn repair_from(
        &mut self,
        entry: &ctdb::Entry,
        right: &Checks,
        doubtful: &[i32],
        track_crcs: &[u32],
    ) -> Result<bool, Error> {
        let start = self.samples_of(0).start;
        let samples = (self.samples_of(self.audio.len() - 1).end - start) as usize;
        let covered = ctdb::covered(samples);
        let mut own = Checking::new(&self.field, right.count());
        for from in covered.clone().step_by(ctdb::ROW_WORDS / 2 * 64) {
            self.check_cancelled()?;
            let count = (ctdb::ROW_WORDS / 2 * 64).min(covered.end - from);
            let piece = self.spool.samples(start + from as i64, count)?;
            let words: Vec<u16> = piece
                .iter()
                .flat_map(|sample| [*sample as u16, (sample >> 16) as u16])
                .collect();
            own.feed(&words);
        }
        // One sector as the drive counts them reaches into two as mastered.
        let mut suspects: Vec<usize> = doubtful
            .iter()
            .flat_map(|sector| {
                let from = self.spool.sample_of_signed(*sector) - start;
                let sector = SECTOR_SAMPLES as i64;
                [
                    from.div_euclid(sector),
                    (from + sector - 1).div_euclid(sector),
                ]
            })
            .filter_map(|sector| usize::try_from(sector).ok())
            .collect();
        suspects.dedup();
        let watch = &mut self.watch;
        let to_sector = self.to;
        let fixes = match ctdb::fixes_with_cancel(
            &self.field,
            &own.checks(),
            right,
            samples,
            &suspects,
            || !watch.on(Event::Sectors(to_sector, &[])),
        ) {
            ctdb::FixOutcome::Fixed(fixes) => fixes,
            ctdb::FixOutcome::Unfixable => return Ok(false),
            ctdb::FixOutcome::Cancelled => return Err(Error::Stopped),
        };
        let mut changes: BTreeMap<i64, u32> = BTreeMap::new();
        for (word, value) in fixes {
            *changes.entry(start + (word / 2) as i64).or_default() ^=
                u32::from(value) << (word % 2 * 16);
        }
        let changes: Vec<(i64, u32)> = changes.into_iter().filter(|(_, mask)| *mask != 0).collect();
        // Never set `repaired_from` if the repair changed 0 bytes.
        if changes.is_empty() {
            return Ok(false);
        }
        // Protect vouched audio AND any independently settled clean sector
        // (`local_agreed && !had_error && !had_disagreement && !doubtful`)
        // unless its track is proven odd-one-out against THIS same CTDB entry!
        for &(sample, _) in &changes {
            let Some(next) = sample.checked_add(1) else {
                return Ok(false);
            };
            if !self.in_scope(self.spool.sectors_of_signed(sample..next).start)
                || self.vouched_for(sample..next, false)
            {
                return Ok(false);
            }
            let Some(track) = self.track_of_sample(sample) else {
                return Ok(false);
            };
            if !self.track_eligible_for_repair(track, entry, track_crcs) {
                return Ok(false);
            }
            let odd_one_out = self.track_odd_one_out_for_entry(track, entry, track_crcs);
            if !odd_one_out {
                for sector in self.spool.sectors_of_signed(sample..next) {
                    let ev = self.evidence_at_signed(sector);
                    let is_doubtful = self.suspects.contains(&sector);
                    if ev.local_agreed && !ev.had_error && !ev.had_disagreement && !is_doubtful {
                        return Ok(false);
                    }
                }
            }
        }
        self.spool.alter(&changes)?;
        // Decoding can be fooled at its limit, but not the disc's checksum.
        if self.disc_crc()? != entry.disc {
            self.spool.alter(&changes)?;
            return Ok(false);
        }
        // Invalidate any overlapping proof (defensive; already verified above).
        for &(sample, _) in &changes {
            if let Some(next) = sample.checked_add(1) {
                self.invalidate_vouched_intersecting(sample..next)?;
            }
        }
        self.kept
            .repairs
            .extend(changes.iter().map(|(sample, _)| *sample));
        self.kept.repairs.sort_unstable();
        self.kept.repairs.dedup();
        Ok(true)
    }

    /// The disc's checksum as CTDB takes it.
    fn disc_crc(&mut self) -> Result<u32, Error> {
        let mut disc = crc32fast::Hasher::new();
        let Range { start, end } = self.covered();
        let mut at = start;
        while at < end {
            self.check_cancelled()?;
            let count = (1 << 18).min(end - at);
            disc.update(&bytes(&self.spool.samples(at, count as usize)?));
            at += count;
        }
        Ok(disc.finalize())
    }

    /// Recheck proofs against final PCM. A scoped retry leaves other proofs
    /// and every sector they cover untouched.
    fn verify_final_proofs(&mut self) -> Result<(), Error> {
        let tracks_with_proofs: Vec<usize> = (0..self.audio.len())
            .filter(|&t| self.retry_scope.is_none() || self.selected_tracks.contains(&t))
            .filter(|&t| self.kept.vouched.get(t).is_some_and(Option::is_some))
            .collect();
        for track in tracks_with_proofs {
            let Some(existing) = self.kept.vouched.get(track).cloned().flatten() else {
                continue;
            };
            let ar_shift = existing.proof.accurate_rip.map_or(0, |m| m.shift);
            let (ar_sums, _) = self.sum(track, ar_shift)?;
            let final_ar = existing
                .proof
                .accurate_rip
                .and_then(|_| accuraterip::find(ar_sums, track, ar_shift, &self.known.pressings));
            let (_, final_ctdb_crc) = self.sum(track, 0)?;
            let final_ctdb = if existing.proof.ctdb > 0 {
                ctdb::confidence(&self.known.entries, track, final_ctdb_crc)
            } else {
                0
            };
            let final_proof = Proof {
                accurate_rip: final_ar,
                ctdb: final_ctdb,
            };
            let updated = self.build_vouched(track, final_proof, ar_sums, final_ctdb_crc);
            if let Some(slot) = self.kept.vouched.get_mut(track) {
                *slot = updated;
            }
        }
        // Reconcile EVERY `State::Proven` sector against the final proofs
        // (catching full withdrawal, narrowed coverage, AND strong->ARv1
        // downgrades on C2-flagged / disagreeing sectors!).
        let mut changed = false;
        for sector in self.from_signed..self.to_signed {
            if self.reconcile_proven_sector(sector, true) {
                changed = true;
            }
        }
        if changed {
            self.show_signed(self.from_signed..self.to_signed)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Rip, Error> {
        // Re-verify every retained proof against the final spool PCM!
        self.verify_final_proofs()?;
        if self.retry_scope.is_some() {
            self.selected_tracks = selected_track_indices(&self.audio, &self.options).0;
        }

        // In Secure / TestAndCopy mode, any selected sector still only read
        // once or left suspect (neither proven nor settled) must be marked doubtful.
        if self.options.mode != RipMode::Burst {
            for sector in self.from_signed..self.to_signed {
                if self.in_scope(sector)
                    && matches!(self.state_signed(sector), State::Read | State::Suspect)
                {
                    self.suspects.insert(sector);
                    self.set_evidence_state_signed(sector, EvidenceState::Doubtful);
                    self.mark_signed(sector..sector + 1, State::Doubtful)?;
                }
            }
        }

        // A repaired sector stays shown as one, though its track is proven.
        let mut last = None;
        for sample in self.kept.repairs.clone() {
            let Some(next) = sample.checked_add(1) else {
                continue;
            };
            let sector = self.spool.sectors_of_signed(sample..next).start;
            if last != Some(sector) {
                self.set_evidence_state_signed(sector, EvidenceState::Repaired);
                self.mark_signed(sector..sector + 1, State::Repaired)?;
                last = Some(sector);
            }
        }

        self.kept.doubtful_sectors = self.suspects.clone();

        // Fallback to MMC MCN if raw subchannel Q did not yield a barcode.
        let barcode = self
            .kept
            .notes
            .barcode()
            .map(str::to_owned)
            .or_else(|| self.drive.mcn().ok().flatten());

        // Independent HTOA report: unreadable HTOA is NEVER silently discarded!
        let hidden_len = self.toc.hidden_sectors();
        let (hidden, htoa) = if hidden_len > 0
            && (!self.partial || self.selected_tracks.contains(&0))
        {
            let htoa_samples = 0..i64::from(hidden_len) * SECTOR_SAMPLES as i64;
            let stats = self.measure(htoa_samples.clone())?;
            let htoa_sectors = self.spool.sectors_of_signed(htoa_samples.clone());
            let doubtful_list: Vec<i32> = self
                .suspects
                .iter()
                .copied()
                .filter(|s| self.doubts_signed(*s, &htoa_samples))
                .collect();
            let reread_list: Vec<i32> = self
                .kept
                .rereads
                .keys()
                .copied()
                .filter(|s| htoa_sectors.contains(s))
                .collect();
            let repaired_list: Vec<i32> = self
                .kept
                .repairs
                .iter()
                .filter(|s| htoa_samples.contains(s))
                .filter_map(|s| {
                    let next = s.checked_add(1)?;
                    Some(self.spool.sectors_of_signed(*s..next).start)
                })
                .collect();
            let voted_count = if htoa_sectors.is_empty() {
                0
            } else {
                self.kept.voted.range(htoa_sectors.clone()).count() as u32
            };
            let htoa_has_unverified = htoa_sectors
                .clone()
                .any(|s| !self.sector_verified_for_samples(s, &htoa_samples));
            let repaired_samples = self
                .kept
                .repairs
                .iter()
                .filter(|s| htoa_samples.contains(s))
                .count() as u32;
            let missing_edge = intersection_len(
                &self.kept.unreachable_samples,
                0..(hidden_len as u64 * SECTOR_SAMPLES as u64),
            );
            let has_audio = stats.peak > 4.0 / 32_768.0;
            let has_doubt = !doubtful_list.is_empty() || missing_edge > 0;
            if has_audio || has_doubt {
                let (doubtful_ranges, t1) =
                    compress_ranges(doubtful_list.iter().map(|s| (*s).max(0) as u32));
                let (repaired_ranges, t2) =
                    compress_ranges(repaired_list.iter().map(|s| (*s).max(0) as u32));
                let (reread_ranges, t3) =
                    compress_ranges(reread_list.iter().map(|s| (*s).max(0) as u32));
                let toc_pre = self.toc.entries.first().is_some_and(|e| e.pre_emphasis);
                let pre_source = self.kept.notes.pre_emphasis_source(toc_pre, 1);
                let htoa_test_crc = self.kept.htoa_test_crc;
                let htoa_copy_crc = self.kept.htoa_copy_crc;
                let htoa_inconclusive = self.kept.htoa_test_copy_inconclusive;
                let htoa_tc_verified = self.options.mode == RipMode::TestAndCopy
                    && !htoa_inconclusive
                    && htoa_test_crc.is_some()
                    && htoa_test_crc == htoa_copy_crc;
                let report = HiddenTrack {
                    sectors: 0..hidden_len,
                    crc: stats.crc,
                    copy_crc_no_null: stats.copy_crc_no_null,
                    test_crc: htoa_test_crc,
                    copy_crc: htoa_copy_crc,
                    test_copy_verified: htoa_tc_verified,
                    test_copy_inconclusive: htoa_inconclusive,
                    peak: stats.peak,
                    peak_left: stats.peak_left,
                    peak_right: stats.peak_right,
                    clipped_samples: stats.clipped_samples,
                    silent_samples: stats.silent_samples,
                    reread: reread_list.len() as u32,
                    voted: voted_count,
                    repaired: repaired_samples,
                    doubtful: doubtful_list.len() as u32,
                    missing_edge_samples: missing_edge,
                    pre_emphasis: toc_pre || self.kept.notes.pre_emphasis(1),
                    pre_emphasis_source: pre_source,
                    doubtful_ranges,
                    repaired_ranges,
                    reread_ranges,
                    ranges_truncated: t1 || t2 || t3,
                    burst_unverified: self.options.mode == RipMode::Burst && htoa_has_unverified,
                    edge_uncertain: self.options.strict_edges && missing_edge > 0,
                };
                (Some(0..hidden_len), Some(report))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let mut tracks = Vec::new();
        let mut final_ctdb_crcs: Vec<Option<u32>> = vec![None; self.audio.len()];
        for track in self.selected_tracks.clone() {
            let Some((entry, end)) = self.audio.get(track).copied() else {
                continue;
            };
            let before = if track == 0 {
                0
            } else {
                self.audio.get(track - 1).map_or(0, |(e, _)| e.start)
            };
            let samples = self.samples_of(track);
            let (sums, ctdb_crc) = self.sum(track, 0)?;
            if let Some(slot) = final_ctdb_crcs.get_mut(track) {
                *slot = Some(ctdb_crc);
            }
            let stats = self.measure(samples.clone())?;
            let sectors = self.spool.sectors_of_signed(samples.clone());
            let within = |sector: &i32| sectors.contains(sector);
            // Track 1 reports ONLY its own audio; HTOA has its own `HtoaReport`.
            let doubtful_list: Vec<i32> = self
                .suspects
                .iter()
                .copied()
                .filter(|s| self.doubts_signed(*s, &samples))
                .collect();
            let reread_list: Vec<i32> = self
                .kept
                .rereads
                .keys()
                .copied()
                .filter(|s| within(s))
                .collect();
            let repaired_list: Vec<i32> = self
                .kept
                .repairs
                .iter()
                .filter(|s| samples.contains(s))
                .filter_map(|s| {
                    let next = s.checked_add(1)?;
                    Some(self.spool.sectors_of_signed(*s..next).start)
                })
                .collect();
            let (doubtful_ranges, t1) =
                compress_ranges(doubtful_list.iter().map(|s| (*s).max(0) as u32));
            let (repaired_ranges, t2) =
                compress_ranges(repaired_list.iter().map(|s| (*s).max(0) as u32));
            let (reread_ranges, t3) =
                compress_ranges(reread_list.iter().map(|s| (*s).max(0) as u32));
            let missing_edge_samples = intersection_len(
                &self.kept.unreachable_samples,
                samples.start.max(0) as u64..samples.end.max(0) as u64,
            );
            let proof = match self.kept.vouched.get(track) {
                Some(Some(vouched)) => vouched.proof,
                _ => Proof::default(),
            };
            let toc_flags = self.toc.control_flags(entry.number);
            let pre_emphasis_source = self
                .kept
                .notes
                .pre_emphasis_source(toc_flags.pre_emphasis, entry.number);
            let dcp_source = self
                .kept
                .notes
                .dcp_source(toc_flags.digital_copy_permitted, entry.number);
            let four_channel_source = self
                .kept
                .notes
                .four_channel_source(toc_flags.four_channel, entry.number);
            let isrc = self
                .kept
                .notes
                .isrc(entry.number)
                .map(str::to_owned)
                .or_else(|| self.drive.isrc(entry.number).ok().flatten());
            let has_unverified_sector = sectors
                .clone()
                .any(|s| !self.sector_verified_for_samples(s, &samples));
            let burst_unverified = self.options.mode == RipMode::Burst && has_unverified_sector;
            let edge_uncertain = self.options.strict_edges && missing_edge_samples > 0;
            let test_crc = self.kept.test_crcs.get(track).copied().flatten();
            let copy_crc = self.kept.copy_crcs.get(track).copied().flatten();
            let test_copy_inconclusive = self
                .kept
                .test_copy_inconclusive
                .get(track)
                .copied()
                .unwrap_or(false);
            let test_copy_verified = self.options.mode == RipMode::TestAndCopy
                && !test_copy_inconclusive
                && test_crc.is_some()
                && test_crc == copy_crc;
            tracks.push(Track {
                entry,
                end,
                sums,
                crc: stats.crc,
                copy_crc_no_null: stats.copy_crc_no_null,
                test_crc,
                copy_crc,
                test_copy_verified,
                test_copy_inconclusive,
                peak: stats.peak,
                peak_left: stats.peak_left,
                peak_right: stats.peak_right,
                clipped_samples: stats.clipped_samples,
                silent_samples: stats.silent_samples,
                proof,
                odd_one_out: self.odd_one_out(track),
                reread: reread_list.len() as u32,
                voted: if sectors.is_empty() {
                    0
                } else {
                    self.kept.voted.range(sectors.clone()).count() as u32
                },
                doubtful: doubtful_list.len() as u32,
                repaired: self
                    .kept
                    .repairs
                    .iter()
                    .filter(|s| samples.contains(s))
                    .count() as u32,
                missing_edge_samples,
                doubtful_ranges,
                repaired_ranges,
                reread_ranges,
                ranges_truncated: t1 || t2 || t3,
                gap: self
                    .kept
                    .notes
                    .gap(entry.number)
                    // Not before the track that it is at the end of.
                    .filter(|gap| (before..entry.start).contains(gap)),
                indexes: self
                    .kept
                    .notes
                    .later_indexes_within(entry.number, entry.start..end),
                isrc,
                pre_emphasis: toc_flags.pre_emphasis || self.kept.notes.pre_emphasis(entry.number),
                pre_emphasis_source,
                dcp: toc_flags.digital_copy_permitted || self.kept.notes.dcp(entry.number),
                dcp_source,
                four_channel: toc_flags.four_channel || self.kept.notes.four_channel(entry.number),
                four_channel_source,
                burst_unverified,
                edge_uncertain,
            });
        }

        let disc_crc = if self.partial { 0 } else { self.disc_crc()? };
        let beyond_reach = total_interval_len(&self.kept.unreachable_samples);
        let c2_status = self.current_c2_status();
        let ctdb_tocid = self.toc.ctdb_id();
        let ctdb_total_submissions = self
            .known
            .entries
            .iter()
            .fold(0_u32, |acc, e| acc.saturating_add(e.confidence));
        let ctdb_entries = self
            .known
            .entries
            .iter()
            .map(|entry| {
                let matched_tracks = entry
                    .tracks
                    .iter()
                    .zip(&final_ctdb_crcs)
                    .filter(|(expected, actual)| actual.is_some_and(|crc| crc == **expected))
                    .count() as u32;
                CtdbEntrySummary {
                    entry_id: entry.id.clone(),
                    confidence: entry.confidence,
                    disc_crc: entry.disc,
                    has_parity: entry.parity.is_some(),
                    matched_tracks,
                }
            })
            .collect();

        let neg_len = (0_i64 - i64::from(self.from_signed)).max(0) as usize;
        let split_at = neg_len.min(self.states.len());
        let nonneg_states = self.states.split_off(split_at);
        self.kept.lead_in_states = self.states;

        Ok(Rip {
            tracks,
            hidden,
            htoa,
            disc_crc,
            barcode,
            toc: self.toc,
            options: self.options,
            extras: self.extras,
            repaired_from: self.repaired_from,
            beyond_reach,
            times_away: self.times_away,
            first_sector: self.from,
            states: nonneg_states,
            spool: self.spool,
            overread_lead_in: self.overread_lead_in,
            overread_lead_out: self.overread_lead_out,
            cache_defeated: self.cache_defeated,
            partial: self.partial,
            c2_status,
            ctdb_tocid,
            ctdb_entries,
            ctdb_total_submissions,
            cd_text_raw: self.cd_text_raw,
            kept: self.kept,
        })
    }

    /// Full CRC-32, null-skipping CRC-32, channel peaks, clipped & silent counts.
    fn measure(&mut self, samples: Range<i64>) -> Result<AudioStats, Error> {
        measure_spool(&mut self.spool, self.watch, self.to, samples)
    }
}

fn spool_has_audio(spool: &mut Spool, samples: Range<i64>) -> io::Result<bool> {
    let mut at = samples.start;
    while at < samples.end {
        let count = (1 << 18).min(samples.end - at);
        let piece = spool.samples(at, count as usize)?;
        for sample in piece {
            let left = (sample as i16).unsigned_abs();
            let right = ((sample >> 16) as i16).unsigned_abs();
            if left > 4 || right > 4 {
                return Ok(true);
            }
        }
        at += count;
    }
    Ok(false)
}

fn measure_spool(
    spool: &mut Spool,
    watch: &mut dyn Watch,
    to: u32,
    samples: Range<i64>,
) -> Result<AudioStats, Error> {
    let mut crc = crc32fast::Hasher::new();
    let mut crc_no_null = crc32fast::Hasher::new();
    let mut peak_l = 0_u16;
    let mut peak_r = 0_u16;
    let mut clipped_samples = 0_u64;
    let mut silent_samples = 0_u64;
    let mut at = samples.start;
    let mut non_null_bytes = Vec::new();
    while at < samples.end {
        if !watch.on(Event::Sectors(to, &[])) {
            return Err(Error::Stopped);
        }
        let count = (1 << 18).min(samples.end - at);
        let piece = spool.samples(at, count as usize)?;
        non_null_bytes.clear();
        non_null_bytes.reserve(piece.len() * 4);
        for &sample in &piece {
            let left = sample as i16;
            let right = (sample >> 16) as i16;
            peak_l = peak_l.max(left.unsigned_abs());
            peak_r = peak_r.max(right.unsigned_abs());
            if left == i16::MIN || left == i16::MAX || right == i16::MIN || right == i16::MAX {
                clipped_samples += 1;
            }
            if sample == 0 {
                silent_samples += 1;
            } else {
                non_null_bytes.extend_from_slice(&sample.to_le_bytes());
            }
        }
        crc.update(&bytes(&piece));
        crc_no_null.update(&non_null_bytes);
        at += count;
    }
    let peak = peak_l.max(peak_r);
    Ok(AudioStats {
        crc: crc.finalize(),
        copy_crc_no_null: crc_no_null.finalize(),
        peak: f32::from(peak) / 32_768.0,
        peak_left: f32::from(peak_l) / 32_768.0,
        peak_right: f32::from(peak_r) / 32_768.0,
        clipped_samples,
        silent_samples,
    })
}

#[derive(Debug, Clone, Copy)]
struct AudioStats {
    crc: u32,
    copy_crc_no_null: u32,
    peak: f32,
    peak_left: f32,
    peak_right: f32,
    clipped_samples: u64,
    silent_samples: u64,
}

/// Inserts `range` into a sorted, merged, non-overlapping interval list.
fn insert_interval(list: &mut Vec<Range<u64>>, range: Range<u64>) {
    if range.is_empty() {
        return;
    }
    list.push(range);
    list.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<u64>> = Vec::with_capacity(list.len());
    for next in list.drain(..) {
        if let Some(last) = merged.last_mut()
            && next.start <= last.end
        {
            last.end = last.end.max(next.end);
        } else {
            merged.push(next);
        }
    }
    *list = merged;
}

/// Removes `cut` from a sorted, non-overlapping interval list.
fn remove_interval(list: &mut Vec<Range<u64>>, cut: Range<u64>) {
    if cut.is_empty() {
        return;
    }
    let mut updated = Vec::with_capacity(list.len());
    for item in list.drain(..) {
        if item.end <= cut.start || item.start >= cut.end {
            updated.push(item);
        } else {
            if item.start < cut.start {
                updated.push(item.start..cut.start);
            }
            if item.end > cut.end {
                updated.push(cut.end..item.end);
            }
        }
    }
    *list = updated;
}

fn total_interval_len(list: &[Range<u64>]) -> u32 {
    list.iter()
        .fold(0_u64, |acc, r| {
            acc.saturating_add(r.end.saturating_sub(r.start))
        })
        .min(u64::from(u32::MAX)) as u32
}

fn intersection_len(list: &[Range<u64>], window: Range<u64>) -> u32 {
    list.iter()
        .fold(0_u64, |acc, r| {
            let start = r.start.max(window.start);
            let end = r.end.min(window.end);
            acc.saturating_add(end.saturating_sub(start))
        })
        .min(u64::from(u32::MAX)) as u32
}

/// Compresses a sequence of sector numbers into sorted contiguous
/// [`SectorRange`]s, capped at [`MAX_SECTOR_RANGES`]. Returns `(ranges, truncated)`.
fn compress_ranges(sectors: impl IntoIterator<Item = u32>) -> (Vec<SectorRange>, bool) {
    let mut sorted: Vec<u32> = sectors.into_iter().collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut out: Vec<SectorRange> = Vec::new();
    let mut truncated = false;
    for sector in sorted {
        if let Some(last) = out.last_mut()
            && sector == last.end_sector
        {
            last.end_sector = sector + 1;
            continue;
        }
        if out.len() >= MAX_SECTOR_RANGES {
            truncated = true;
            break;
        }
        out.push(SectorRange {
            start_sector: sector,
            end_sector: sector + 1,
        });
    }
    (out, truncated)
}

/// Sectors asked for at a time with these beside the audio.
fn chunk(extras: Extras) -> u32 {
    CHUNK_BYTES / extras.sector_bytes() as u32
}

/// Samples as the bytes of a file, left first and low byte first.
pub fn bytes(samples: &[u32]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// Signed sectors gathered into stretches of at most `most`, over gaps of up
/// to `gap` sectors.
fn runs_signed(sectors: &[i32], gap: i32, most: u32) -> Vec<Range<i32>> {
    let mut runs: Vec<Range<i32>> = Vec::new();
    for &sector in sectors {
        match runs.last_mut() {
            Some(run)
                if i64::from(sector) <= i64::from(run.end) + i64::from(gap)
                    && i64::from(sector) - i64::from(run.start) < i64::from(most) =>
            {
                run.end = sector + 1;
            }
            _ => runs.push(sector..sector + 1),
        }
    }
    runs
}

#[cfg(test)]
mod tests;
