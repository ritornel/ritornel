//! Forensic rip log formatting and canonical BLAKE3 integrity verification.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::album::MetadataSource;
use crate::calibrate::{AccurateStreamResult, C2Status, CacheProfile};
use crate::cue::{self, GapMode};
use crate::extract::{HiddenTrack, Rip, RipMode, SectorRange, Track};
use crate::hdcd::HdcdInfo;
use crate::lookup::LookupOutcome;
use crate::replaygain::{self, AlbumGain, TrackGain};
use crate::subcode::FlagSource;
use crate::toc::{SECTORS_PER_SECOND, msf};
use crate::write::{About, DriveLogInfo, FlacCompression, OutputFormat};

/// Current structured rip log format version.
pub const LOG_FORMAT_VERSION: u32 = 2;

/// Maximum number of contiguous sector ranges printed per category per track
/// so even an 80-minute scratched disc stays well below `SIDECAR_MAX_BYTES`.
pub const MAX_PRINTED_RANGES: usize = 32;

const CHECKSUM_PREFIX: &str = "==== Log checksum ";
const CHECKSUM_SUFFIX: &str = " ====";

/// Explicit lookup status recorded in the rip log so clean misses, offline
/// skips, and transport/parse errors are never conflated.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LookupStatus {
    Matched,
    NotInDatabase,
    #[default]
    NotChecked,
    Offline,
    Failed(String),
}

impl LookupStatus {
    /// Converts a [`LookupOutcome`] into a loggable [`LookupStatus`].
    pub fn from_outcome<T>(outcome: &LookupOutcome<T>) -> Self {
        match outcome {
            LookupOutcome::Matched(_) => Self::Matched,
            LookupOutcome::NoMatch => Self::NotInDatabase,
            LookupOutcome::Disabled => Self::Offline,
            LookupOutcome::Failed(reason) => Self::Failed(reason.clone()),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Matched => "Matched".to_owned(),
            Self::NotInDatabase => "Not in database".to_owned(),
            Self::NotChecked => "Not checked".to_owned(),
            Self::Offline => "Offline / skipped".to_owned(),
            Self::Failed(reason) => format!("Failed ({})", sanitize_inline(reason)),
        }
    }
}

/// Lookup outcomes for AccurateRip, CTDB, and album metadata.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LookupSummary {
    pub accuraterip: LookupStatus,
    pub ctdb: LookupStatus,
    pub metadata: LookupStatus,
}

/// Per-track encoding/analysis supplements attached to the forensic log.
#[derive(Debug, Clone, Default)]
pub struct TrackLogExtra {
    pub pcm_md5: Option<String>,
    pub replaygain: Option<TrackGain>,
    pub hdcd: Option<HdcdInfo>,
}

/// Optional rich context supplied by `write.rs` when formatting the forensic log.
#[derive(Debug, Clone)]
pub struct LogContext<'a> {
    pub output_format: OutputFormat,
    pub flac_compression: FlacCompression,
    pub flac_padding_bytes: u32,
    pub gap_mode: GapMode,
    pub deemphasize: bool,
    pub compute_replaygain: bool,
    pub lookup: LookupSummary,
    pub offset_source: Option<&'a str>,
    pub drive_info: Option<&'a DriveLogInfo>,
    pub full_disc_crc: Option<u32>,
    pub album_gain: Option<AlbumGain>,
    pub htoa_filename: Option<&'a str>,
    pub htoa_extra: Option<TrackLogExtra>,
    pub track_extras: &'a [TrackLogExtra],
    pub cover_note: Option<&'a str>,
}

impl Default for LogContext<'_> {
    fn default() -> Self {
        Self {
            output_format: OutputFormat::Flac,
            flac_compression: FlacCompression::Best,
            flac_padding_bytes: 8192,
            gap_mode: GapMode::Append,
            deemphasize: false,
            compute_replaygain: true,
            lookup: LookupSummary::default(),
            offset_source: None,
            drive_info: None,
            full_disc_crc: None,
            album_gain: None,
            htoa_filename: None,
            htoa_extra: None,
            track_extras: &[],
            cover_note: None,
        }
    }
}

/// Result of verifying a rip log's canonical BLAKE3 checksum footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogIntegrity {
    Valid,
    Invalid,
    MissingChecksum,
}

/// Verifies the canonical BLAKE3 checksum footer of a rip log.
///
/// Accepts LF or CRLF line endings cleanly and rejects empty/checksum-only
/// files, missing headers, duplicate checksum footers, any body modification,
/// malformed digests, or trailing text/lines after the checksum footer.
pub fn verify_log(text: &str) -> LogIntegrity {
    let normalized = text.replace("\r\n", "\n");
    if normalized.contains('\r') {
        return LogIntegrity::Invalid;
    }
    let checksum_lines = normalized
        .lines()
        .filter(|line| line.starts_with(CHECKSUM_PREFIX))
        .count();
    let trimmed = normalized.strip_suffix('\n').unwrap_or(&normalized);
    let (body_without_nl, last_line) = match trimmed.rsplit_once('\n') {
        Some((body, last)) => (Some(body), last),
        None => (None, trimmed),
    };
    if let Some(rest) = last_line.strip_prefix(CHECKSUM_PREFIX)
        && let Some(hex) = rest.strip_suffix(CHECKSUM_SUFFIX)
    {
        if checksum_lines != 1 {
            return LogIntegrity::Invalid;
        }
        let Some(body_text) = body_without_nl else {
            return LogIntegrity::Invalid;
        };
        let first_line = body_text.lines().next().unwrap_or_default();
        let valid_header = first_line
            .strip_prefix("Ritornel ")
            .and_then(|rest| rest.strip_suffix(" CD rip log"))
            .is_some_and(|ver| !ver.trim().is_empty());
        if !valid_header {
            return LogIntegrity::Invalid;
        }
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return LogIntegrity::Invalid;
        }
        let body = format!("{body_text}\n");
        let expected = blake3::hash(body.as_bytes()).to_hex();
        let diff = hex
            .bytes()
            .zip(expected.as_str().bytes())
            .fold(0_u8, |acc, (a, b)| acc | (a.to_ascii_lowercase() ^ b));
        return if diff == 0 {
            LogIntegrity::Valid
        } else {
            LogIntegrity::Invalid
        };
    }
    if checksum_lines > 0 {
        LogIntegrity::Invalid
    } else {
        LogIntegrity::MissingChecksum
    }
}

fn kv(out: &mut String, label: &str, value: String) {
    let line = if label.len() >= 22 {
        format!("{label} {value}")
    } else {
        format!("{label:<22}{value}")
    };
    let _ = writeln!(out, "{}", line.trim_end());
}

fn row(out: &mut String, label: &str, value: String) {
    let _ = writeln!(out, "    {label:<18}{value}");
}

/// Formats a complete forensic rip log (format 2) with canonical BLAKE3 footer.
pub fn format_log(rip: &Rip, about: &About<'_>, names: &[String], ctx: &LogContext<'_>) -> String {
    let mut body = String::new();
    let out = &mut body;

    // Header line recognized by `ritornel-domain::layout::reads_as_rip_log`.
    let _ = writeln!(out, "Ritornel {} CD rip log", env!("CARGO_PKG_VERSION"));
    kv(out, "Log format", LOG_FORMAT_VERSION.to_string());
    kv(out, "Ripped", sanitize_inline(about.when));

    if let Some(album) = about.album {
        kv(
            out,
            "Album",
            format!(
                "{} / {}",
                sanitize_inline(&album.artist.text),
                sanitize_inline(&album.title)
            ),
        );
        let source = metadata_source_label(album.source);
        let release = if album.release_id.is_empty() {
            format!("({source})")
        } else if album.approximate {
            format!(
                "{} ({source}, approximate)",
                sanitize_inline(&album.release_id)
            )
        } else {
            format!("{} ({source})", sanitize_inline(&album.release_id))
        };
        kv(out, "Release", release);
        if album.disc > 0 || album.discs > 0 {
            let mut disc = format!("{}/{}", album.disc.max(1), album.discs.max(1));
            if let Some(sub) = &album.disc_subtitle
                && !sub.trim().is_empty()
            {
                let _ = write!(disc, " - {}", sanitize_inline(sub));
            }
            kv(out, "Disc", disc);
        }
        if !album.labels.is_empty() {
            let formatted: Vec<String> = album
                .labels
                .iter()
                .map(|(name, catno)| match catno {
                    Some(cat) if !cat.trim().is_empty() => {
                        format!("{} [{}]", sanitize_inline(name), sanitize_inline(cat))
                    }
                    _ => sanitize_inline(name),
                })
                .collect();
            kv(out, "Label / Catalog", formatted.join(", "));
        }
    }
    if let Some(barcode) = &rip.barcode {
        kv(
            out,
            "Barcode",
            format!("{} (disc MCN)", sanitize_inline(barcode)),
        );
    } else if let Some(barcode) = about.album.and_then(|a| a.barcode.as_deref()) {
        kv(
            out,
            "Barcode",
            format!("{} (catalog)", sanitize_inline(barcode)),
        );
    }

    out.push('\n');

    // Drive & extraction profile.
    let drive_name = sanitize_inline(&about.drive.to_string());
    let drive_rev = sanitize_inline(&about.drive.revision);
    let mut drive_desc = format!("{drive_name} ({drive_rev})");
    if let Some(id) = ctx
        .drive_info
        .and_then(|d| d.physical_id.as_deref())
        .map(str::trim)
        .filter(|id| {
            !id.is_empty()
                && !id.starts_with(['/', '\\'])
                && !matches!(id.as_bytes(), [letter, b':', b'/' | b'\\', ..]
                    if letter.is_ascii_alphabetic())
        })
    {
        let _ = write!(drive_desc, " [{}]", sanitize_inline(id));
    }
    kv(out, "Drive", drive_desc);

    let mut read_mode = match rip.options.mode {
        RipMode::Secure => "Secure".to_owned(),
        RipMode::TestAndCopy => "Test and Copy".to_owned(),
        RipMode::Burst => "Burst".to_owned(),
    };
    if rip.partial {
        read_mode.push_str(" (Partial rip)");
    }
    kv(out, "Read mode", read_mode);

    let offset_src = ctx.offset_source.unwrap_or("unconfigured");
    kv(
        out,
        "Read offset",
        format!(
            "{} ({})",
            samples(rip.options.offset),
            sanitize_inline(offset_src)
        ),
    );

    let accurate_stream = match ctx.drive_info.and_then(|d| d.accurate_stream) {
        Some(AccurateStreamResult::Accurate { advertised }) => match advertised {
            Some(true) => "yes (verified, advertised)".to_owned(),
            Some(false) => "yes (verified, not advertised)".to_owned(),
            None => "yes".to_owned(),
        },
        Some(AccurateStreamResult::Jittered {
            observed_jitter_samples,
            ..
        }) => match observed_jitter_samples {
            Some(delta) => format!("no (observed jitter {})", samples(delta)),
            None => "no (jittered)".to_owned(),
        },
        Some(AccurateStreamResult::Inconclusive { .. }) => "not tested (inconclusive)".to_owned(),
        None => "not tested".to_owned(),
    };
    kv(out, "Accurate Stream", accurate_stream);

    let cache_line = if rip.options.cache == 0 {
        "no".to_owned()
    } else {
        let defeated = if rip.cache_defeated { "yes" } else { "no" };
        let measured = match ctx.drive_info.and_then(|d| d.cache_profile) {
            Some(CacheProfile::NoCache) => ", drive cache: none".to_owned(),
            Some(CacheProfile::Measured(s)) => format!(", measured cache: {s} sectors"),
            Some(CacheProfile::Unknown) | None => String::new(),
        };
        format!(
            "yes (window {} sectors, defeated: {defeated}{measured})",
            rip.options.cache
        )
    };
    kv(out, "Defeat audio cache", cache_line);

    let silent_c2 = ctx.drive_info.map_or(0, |d| d.silent_c2_disagreements);
    let mut c2_desc = match rip.c2_status {
        C2Status::Validated => "used (validated)".to_owned(),
        C2Status::AdvertisedUnobserved => "used".to_owned(),
        C2Status::UnreliableFallback => "unreliable (degraded)".to_owned(),
        C2Status::Disabled => "disabled".to_owned(),
        C2Status::NotOffered => "not offered".to_owned(),
    };
    if silent_c2 > 0 {
        let _ = write!(
            c2_desc,
            ", {} silent C2 disagreement{}",
            silent_c2,
            if silent_c2 == 1 { "" } else { "s" }
        );
    }
    kv(out, "C2 error pointers", c2_desc);
    kv(
        out,
        "Subchannel",
        if rip.extras.subcode {
            "used".to_owned()
        } else {
            "not offered".to_owned()
        },
    );
    kv(
        out,
        "Overread lead-in",
        if rip.overread_lead_in {
            "yes".to_owned()
        } else {
            "no".to_owned()
        },
    );
    kv(
        out,
        "Overread lead-out",
        if rip.overread_lead_out {
            "yes".to_owned()
        } else {
            "no".to_owned()
        },
    );
    if rip.beyond_reach > 0 {
        let strict = if rip.options.strict_edges {
            ", strict edges"
        } else {
            ""
        };
        kv(
            out,
            "Out of reach",
            format!(
                "{} at the disc's edge, left silent{strict}",
                count(rip.beyond_reach, "sample")
            ),
        );
    }
    kv(out, "Gap handling", gap_mode_label(ctx.gap_mode).to_owned());
    kv(
        out,
        "Encoder",
        match ctx.output_format {
            OutputFormat::Flac => format!(
                "FLAC (flac-codec, level {}, padding {} bytes)",
                ctx.flac_compression.label(),
                ctx.flac_padding_bytes
            ),
            OutputFormat::Wav => "WAV (16-bit/44.1 kHz PCM)".to_owned(),
        },
    );
    if rip.tracks.iter().any(|track| track.pre_emphasis)
        || rip.htoa.as_ref().is_some_and(|htoa| htoa.pre_emphasis)
    {
        kv(
            out,
            "Pre-emphasis handling",
            if ctx.deemphasize {
                "De-emphasized derivative written (50/15 us IEC 60908)".to_owned()
            } else {
                "Preserved raw PCM (FLAGS PRE + PRE_EMPHASIS=1)".to_owned()
            },
        );
    }
    if ctx.compute_replaygain {
        let mut rg = "Computed (EBU R128 / BS.1770-4, -18 LUFS, 4x true peak)".to_owned();
        if let Some(album_rg) = ctx.album_gain {
            if let Some(db) = album_rg.gain_db {
                let _ = write!(
                    rg,
                    "; Album {}, Peak {}",
                    replaygain::format_gain(db),
                    replaygain::format_peak(album_rg.true_peak)
                );
            } else {
                let _ = write!(
                    rg,
                    "; Album Peak {}",
                    replaygain::format_peak(album_rg.true_peak)
                );
            }
        }
        kv(out, "ReplayGain", rg);
    } else {
        kv(out, "ReplayGain", "Disabled".to_owned());
    }

    let mut disc_hdcd = HdcdInfo::default();
    if let Some(htoa_hdcd) = ctx.htoa_extra.as_ref().and_then(|e| e.hdcd) {
        disc_hdcd.merge(htoa_hdcd);
    }
    for extra in ctx.track_extras {
        if let Some(info) = extra.hdcd {
            disc_hdcd.merge(info);
        }
    }
    if disc_hdcd.detected {
        kv(out, "HDCD", format_hdcd(disc_hdcd));
    }
    if let Some(note) = ctx.cover_note {
        kv(out, "Cover art", sanitize_inline(note));
    }

    // Lookup statuses (inferring Matched only for MusicBrainz / Discogs).
    let effective_ar = effective_ar_status(rip, &ctx.lookup.accuraterip);
    let effective_ctdb = effective_ctdb_status(rip, &ctx.lookup.ctdb);
    let effective_meta_label = if ctx.lookup.metadata != LookupStatus::NotChecked {
        ctx.lookup.metadata.label()
    } else if let Some(album) = about.album {
        match album.source {
            MetadataSource::MusicBrainz | MetadataSource::Discogs => LookupStatus::Matched.label(),
            MetadataSource::CdText => "CD-Text".to_owned(),
            MetadataSource::Manual => "Manual".to_owned(),
        }
    } else {
        LookupStatus::NotChecked.label()
    };
    kv(
        out,
        "Lookup status",
        format!(
            "AccurateRip: {}; CTDB: {}; Metadata: {}",
            effective_ar.label(),
            effective_ctdb.label(),
            effective_meta_label
        ),
    );

    if rip.times_away > 0 {
        kv(
            out,
            "Drive lost",
            format!("{}, and resumed", count(rip.times_away, "time")),
        );
    }

    out.push('\n');

    // Disc identifiers.
    kv(out, "Disc ID", rip.toc.musicbrainz().unwrap_or_default());
    let ar = rip.toc.accurate_rip();
    kv(
        out,
        "AccurateRip ID",
        format!(
            "{:03}-{:08x}-{:08x}-{:08x}",
            ar.tracks, ar.id1, ar.id2, ar.cddb
        ),
    );
    kv(out, "CDDB ID", format!("{:08X}", rip.toc.cddb()));
    if let Some(tocid) = rip
        .ctdb_tocid
        .as_deref()
        .map(str::to_owned)
        .or_else(|| rip.toc.ctdb_id())
    {
        kv(out, "CTDB TOCID", tocid);
    }
    if rip.partial {
        kv(out, "Disc CRC-32", "not available (partial rip)".to_owned());
        if let Some(selected_crc) = ctx.full_disc_crc {
            kv(out, "Selected tracks CRC-32", format!("{selected_crc:08X}"));
        }
    } else {
        kv(out, "Disc CRC-32", format!("{:08X}", rip.disc_crc));
        if let Some(full_crc) = ctx.full_disc_crc {
            kv(out, "Full-disc CRC-32", format!("{full_crc:08X}"));
        }
    }
    if let Some(entry) = &rip.repaired_from {
        kv(
            out,
            "Repaired from",
            format!("CTDB entry {}", sanitize_inline(entry)),
        );
    }

    // CTDB summary table when entries or repair exist.
    if !rip.ctdb_entries.is_empty() || rip.repaired_from.is_some() {
        out.push_str("\nCTDB summary\n\n");
        if let Some(tocid) = rip
            .ctdb_tocid
            .as_deref()
            .map(str::to_owned)
            .or_else(|| rip.toc.ctdb_id())
        {
            let _ = writeln!(out, "    TOCID: {tocid}");
        }
        let _ = writeln!(out, "    Total submissions: {}", rip.ctdb_total_submissions);
        if let Some(entry) = &rip.repaired_from {
            let _ = writeln!(out, "    Repaired from entry: {}", sanitize_inline(entry));
        }
        if !rip.ctdb_entries.is_empty() {
            out.push_str("    Entry      | Confidence | Disc CRC | Parity | Matched tracks\n");
            out.push_str("    ------------------------------------------------------------\n");
            for entry in &rip.ctdb_entries {
                let _ = writeln!(
                    out,
                    "    {:<10} | {:>10} | {:08X} | {:<6} | {}",
                    sanitize_inline(&entry.entry_id),
                    entry.confidence,
                    entry.disc_crc,
                    if entry.has_parity { "yes" } else { "no" },
                    entry.matched_tracks
                );
            }
        }
    }

    // The last sector in each TOC row is inclusive.
    out.push_str("\nTOC\n\n");
    out.push_str("     Track |   Start  |  Length  | Start sector | End sector | Type\n");
    out.push_str("    -----------------------------------------------------------------\n");
    let audio = rip.toc.audio();
    for (idx, entry) in rip.toc.entries.iter().enumerate() {
        let own = audio.iter().find(|(e, _)| e.number == entry.number);
        let end = match own {
            Some((_, end)) => *end,
            None => rip
                .toc
                .entries
                .get(idx + 1)
                .map_or(rip.toc.lead_out, |next| next.start),
        };
        let len = end.saturating_sub(entry.start);
        let last = end.saturating_sub(1);
        let kind = if entry.data { "Data" } else { "Audio" };
        let _ = writeln!(
            out,
            "       {:>2}  | {:>8} | {:>8} |    {:>6}    |   {:>6}   | {kind}",
            entry.number,
            msf_dot(entry.start),
            msf_dot(len),
            entry.start,
            last,
        );
    }

    // Dedicated Track 00 (Hidden) section when HTOA is present.
    if let Some(htoa) = &rip.htoa {
        out.push_str("\nTrack 00 (Hidden)\n");
        write_htoa_section(
            out,
            htoa,
            rip.options.mode,
            ctx.htoa_filename,
            ctx.htoa_extra.as_ref(),
            ctx.deemphasize,
        );
    }

    // Per-track sections.
    for (at, track) in rip.tracks.iter().enumerate() {
        let name = names.get(at).map_or("", String::as_str);
        let extra = ctx.track_extras.get(at);
        let song_isrc = cue::song_for_track(rip, about.album, track.entry.number)
            .and_then(|s| s.isrcs.first())
            .map(String::as_str);
        let _ = writeln!(out, "\nTrack {:02}", track.entry.number);
        write_track_section(
            out,
            rip,
            track,
            TrackSectionInfo {
                name,
                song_isrc,
                extra,
                ar_status: &effective_ar,
                ctdb_status: &effective_ctdb,
                deemphasize: ctx.deemphasize,
            },
        );
    }

    // End-of-log overall result summary.
    let _ = writeln!(out, "\nResult            {}", verdict(rip, ctx.deemphasize));

    // Canonical BLAKE3 checksum footer over the LF-normalized body above.
    let digest = blake3::hash(out.as_bytes()).to_hex();
    let _ = writeln!(out, "{CHECKSUM_PREFIX}{digest}{CHECKSUM_SUFFIX}");
    body
}

struct TrackSectionInfo<'a> {
    name: &'a str,
    song_isrc: Option<&'a str>,
    extra: Option<&'a TrackLogExtra>,
    ar_status: &'a LookupStatus,
    ctdb_status: &'a LookupStatus,
    deemphasize: bool,
}

fn write_track_section(out: &mut String, rip: &Rip, track: &Track, info: TrackSectionInfo<'_>) {
    let TrackSectionInfo {
        name,
        song_isrc,
        extra,
        ar_status,
        ctdb_status,
        deemphasize,
    } = info;
    row(out, "File", sanitize_inline(name));

    if track.entry.number == 1 && track.entry.start > 0 {
        let tag = if rip.htoa.is_some() { " (HTOA)" } else { "" };
        row(out, "Pre-gap", format!("{}{tag}", msf(track.entry.start)));
    } else if let Some(gap) = track.gap
        && gap < track.entry.start
    {
        row(out, "Pre-gap", msf(track.entry.start - gap));
    }

    if let Some(isrc) = &track.isrc {
        row(out, "ISRC", format!("{} (disc)", sanitize_inline(isrc)));
    } else if let Some(isrc) = song_isrc {
        row(out, "ISRC", format!("{} (metadata)", sanitize_inline(isrc)));
    }

    if track.pre_emphasis {
        let src = flag_source_label(track.pre_emphasis_source);
        let handling = if deemphasize { ", de-emphasized" } else { "" };
        row(out, "Pre-emphasis", format!("yes ({src}){handling}"));
    }
    if track.dcp {
        row(
            out,
            "Copy permitted",
            format!("yes ({})", flag_source_label(track.dcp_source)),
        );
    }
    if track.four_channel {
        row(
            out,
            "Four-channel",
            format!("yes ({})", flag_source_label(track.four_channel_source)),
        );
    }
    if let Some(hdcd) = extra.and_then(|e| e.hdcd)
        && hdcd.detected
    {
        row(out, "HDCD", format_hdcd(hdcd));
    }

    row(out, "Peak", format!("{:.2} %", track.peak * 100.0));
    if let Some(rg) = extra.and_then(|e| e.replaygain.as_ref()) {
        let rg_text = match rg.gain_db {
            Some(db) => format!(
                "{}, Peak {}",
                replaygain::format_gain(db),
                replaygain::format_peak(rg.true_peak)
            ),
            None => format!("N/A, Peak {}", replaygain::format_peak(rg.true_peak)),
        };
        row(out, "ReplayGain", rg_text);
    }

    if rip.options.mode == RipMode::TestAndCopy || track.test_crc.is_some() {
        if let Some(test_crc) = track.test_crc {
            row(out, "Test CRC-32", format!("{test_crc:08X}"));
        }
        if let Some(copy_crc) = track.copy_crc {
            row(out, "Copy CRC-32", format!("{copy_crc:08X}"));
        }
        let tc = if track.test_copy_verified {
            "OK"
        } else if track.test_copy_inconclusive {
            "Inconclusive"
        } else {
            "MISMATCH"
        };
        row(out, "Test & Copy", tc.to_owned());
    }

    row(out, "CRC-32", format!("{:08X}", track.crc));
    row(
        out,
        "CRC-32 (no nulls)",
        format!("{:08X}", track.copy_crc_no_null),
    );
    if let Some(md5) = extra.and_then(|e| e.pcm_md5.as_deref()) {
        row(out, "PCM MD5", md5.to_owned());
    }

    let ar_line = match track.proof.accurate_rip {
        Some(found) if found.shift == 0 => format!(
            "{:08X} (v1) {:08X} (v2) - Accurately ripped (confidence {}/{}, v1: {}, v2: {})",
            track.sums.v1,
            track.sums.v2,
            found.confidence,
            found.total_submissions.max(found.confidence),
            found.v1_confidence,
            found.v2_confidence
        ),
        Some(found) => format!(
            concat!(
                "{:08X} (v1) {:08X} (v2) - Matched shifted pressing ",
                "({}, CRC {:08X}, confidence {}/{}, v1: {}, v2: {})"
            ),
            track.sums.v1,
            track.sums.v2,
            samples(found.shift),
            found.matched_crc,
            found.confidence,
            found.total_submissions.max(found.confidence),
            found.v1_confidence,
            found.v2_confidence
        ),
        None => {
            let status = match ar_status {
                LookupStatus::Matched => "Cannot be verified as accurate",
                LookupStatus::NotInDatabase => "Not in database",
                LookupStatus::Offline => "Offline",
                LookupStatus::Failed(_) => "Lookup failed",
                LookupStatus::NotChecked => "Not checked",
            };
            format!(
                "{:08X} (v1) {:08X} (v2) - {status}",
                track.sums.v1, track.sums.v2
            )
        }
    };
    row(out, "AccurateRip", ar_line);

    let ctdb_line = if track.proof.ctdb > 0 {
        let total = rip.ctdb_total_submissions.max(track.proof.ctdb);
        format!("Matched {}/{total}", track.proof.ctdb)
    } else {
        match ctdb_status {
            LookupStatus::Matched => "Cannot be verified".to_owned(),
            LookupStatus::NotInDatabase => "Not in database".to_owned(),
            LookupStatus::Offline => "Offline".to_owned(),
            LookupStatus::Failed(_) => "Lookup failed".to_owned(),
            LookupStatus::NotChecked => "Not checked".to_owned(),
        }
    };
    row(out, "CTDB", ctdb_line);

    let mut read = match (rip.options.mode, track.reread) {
        (RipMode::Burst, 0) => "1 pass (burst)".to_owned(),
        (RipMode::TestAndCopy, 0) => "2 passes (test & copy)".to_owned(),
        (_, 0) if track.proof.found() => "1 pass, verified".to_owned(),
        (_, 0) => "2 passes, matched".to_owned(),
        (_, sectors) => format!("{} reread", count(sectors, "sector")),
    };
    if track.voted > 0 {
        let _ = write!(read, ", {} voted", track.voted);
    }
    if track.repaired > 0 {
        let _ = write!(
            read,
            ", {} repaired from CTDB",
            count(track.repaired, "sample")
        );
    }
    if track.missing_edge_samples > 0 {
        let _ = write!(
            read,
            ", {} missing at edge",
            count(track.missing_edge_samples, "sample")
        );
    }
    row(out, "Read", read);

    write_ranges(
        out,
        "Suspicious",
        &track.doubtful_ranges,
        track.ranges_truncated,
    );
    write_ranges(
        out,
        "Repaired at",
        &track.repaired_ranges,
        track.ranges_truncated,
    );
    write_ranges(
        out,
        "Reread at",
        &track.reread_ranges,
        track.ranges_truncated,
    );

    if track.doubtful > 0 {
        row(out, "In doubt", count(track.doubtful, "sector"));
    } else if track.odd_one_out {
        row(
            out,
            "In doubt",
            "differs from other rips, though most of the disc matches".to_owned(),
        );
    } else if track.burst_unverified {
        row(
            out,
            "In doubt",
            "burst read not verified by database".to_owned(),
        );
    } else if track.edge_uncertain {
        row(
            out,
            "In doubt",
            "missing edge samples (strict edges)".to_owned(),
        );
    }
}

fn write_htoa_section(
    out: &mut String,
    htoa: &HiddenTrack,
    mode: RipMode,
    filename: Option<&str>,
    extra: Option<&TrackLogExtra>,
    deemphasize: bool,
) {
    row(
        out,
        "File",
        sanitize_inline(filename.unwrap_or("(not written)")),
    );
    let sectors = htoa.sectors.end.saturating_sub(htoa.sectors.start);
    row(
        out,
        "Length",
        format!(
            "{} ({}..{})",
            msf_dot(sectors),
            htoa.sectors.start,
            htoa.sectors.end
        ),
    );
    if htoa.pre_emphasis {
        let src = flag_source_label(htoa.pre_emphasis_source);
        let handling = if deemphasize { ", de-emphasized" } else { "" };
        row(out, "Pre-emphasis", format!("yes ({src}){handling}"));
    }
    if let Some(hdcd) = extra.and_then(|e| e.hdcd)
        && hdcd.detected
    {
        row(out, "HDCD", format_hdcd(hdcd));
    }
    row(out, "Peak", format!("{:.2} %", htoa.peak * 100.0));
    if let Some(rg) = extra.and_then(|e| e.replaygain.as_ref()) {
        let rg_text = match rg.gain_db {
            Some(db) => format!(
                "{}, Peak {}",
                replaygain::format_gain(db),
                replaygain::format_peak(rg.true_peak)
            ),
            None => format!("N/A, Peak {}", replaygain::format_peak(rg.true_peak)),
        };
        row(out, "ReplayGain", rg_text);
    }
    if mode == RipMode::TestAndCopy || htoa.test_crc.is_some() {
        if let Some(test_crc) = htoa.test_crc {
            row(out, "Test CRC-32", format!("{test_crc:08X}"));
        }
        if let Some(copy_crc) = htoa.copy_crc {
            row(out, "Copy CRC-32", format!("{copy_crc:08X}"));
        }
        let tc = if htoa.test_copy_verified {
            "OK"
        } else if htoa.test_copy_inconclusive {
            "Inconclusive"
        } else {
            "MISMATCH"
        };
        row(out, "Test & Copy", tc.to_owned());
    }
    row(out, "CRC-32", format!("{:08X}", htoa.crc));
    row(
        out,
        "CRC-32 (no nulls)",
        format!("{:08X}", htoa.copy_crc_no_null),
    );
    if let Some(md5) = extra.and_then(|e| e.pcm_md5.as_deref()) {
        row(out, "PCM MD5", md5.to_owned());
    }
    let mut read = if htoa.reread == 0 {
        "clean".to_owned()
    } else {
        format!("{} reread", count(htoa.reread, "sector"))
    };
    if htoa.voted > 0 {
        let _ = write!(read, ", {} voted", htoa.voted);
    }
    if htoa.repaired > 0 {
        let _ = write!(read, ", {} repaired", count(htoa.repaired, "sample"));
    }
    if htoa.missing_edge_samples > 0 {
        let _ = write!(
            read,
            ", {} missing at edge",
            count(htoa.missing_edge_samples, "sample")
        );
    }
    row(out, "Read", read);
    write_ranges(
        out,
        "Suspicious",
        &htoa.doubtful_ranges,
        htoa.ranges_truncated,
    );
    write_ranges(
        out,
        "Repaired at",
        &htoa.repaired_ranges,
        htoa.ranges_truncated,
    );
    write_ranges(out, "Reread at", &htoa.reread_ranges, htoa.ranges_truncated);
    let certainty = if htoa.sure() {
        "Certain (locally verified)".to_owned()
    } else if htoa.doubtful > 0 {
        format!("Uncertain ({} in doubt)", count(htoa.doubtful, "sector"))
    } else if htoa.burst_unverified {
        "Uncertain (burst read unverified)".to_owned()
    } else {
        "Uncertain (missing edge samples)".to_owned()
    };
    row(out, "Status", certainty);
}

fn write_ranges(out: &mut String, label: &str, ranges: &[SectorRange], truncated: bool) {
    if ranges.is_empty() {
        return;
    }
    let shown: Vec<String> = ranges
        .iter()
        .take(MAX_PRINTED_RANGES)
        .map(format_range)
        .collect();
    let hidden = ranges.len().saturating_sub(MAX_PRINTED_RANGES);
    let mut text = shown.join(", ");
    if hidden > 0 {
        let _ = write!(text, " ... and {hidden} more ranges");
    } else if truncated {
        text.push_str(" (truncated)");
    }
    let _ = writeln!(out, "    {label:<18}{text}");
}

fn format_range(range: &SectorRange) -> String {
    let last = range.end_sector.saturating_sub(1).max(range.start_sector);
    if range.start_sector == last {
        msf(range.start_sector)
    } else {
        format!("{}-{}", msf(range.start_sector), msf(last))
    }
}

fn effective_ar_status(rip: &Rip, configured: &LookupStatus) -> LookupStatus {
    if *configured != LookupStatus::NotChecked {
        return configured.clone();
    }
    if rip.tracks.iter().any(|t| t.proof.accurate_rip.is_some()) {
        LookupStatus::Matched
    } else {
        LookupStatus::NotChecked
    }
}

fn effective_ctdb_status(rip: &Rip, configured: &LookupStatus) -> LookupStatus {
    if *configured != LookupStatus::NotChecked {
        return configured.clone();
    }
    if !rip.ctdb_entries.is_empty() || rip.tracks.iter().any(|t| t.proof.ctdb > 0) {
        LookupStatus::Matched
    } else {
        LookupStatus::NotChecked
    }
}

fn verdict(rip: &Rip, deemphasize: bool) -> String {
    let all = rip.tracks.len();
    let proven = rip.tracks.iter().filter(|t| t.proof.found()).count() as u32;
    let doubtful = rip.tracks.iter().filter(|t| !t.sure()).count() as u32;
    let htoa_uncertain = rip.htoa.as_ref().is_some_and(|h| !h.sure());

    let mut base = if doubtful > 0 || htoa_uncertain {
        if doubtful > 0 && htoa_uncertain {
            format!(
                "Uncertain ({} of {all} tracks and hidden track not certain)",
                count(doubtful, "track")
            )
        } else if doubtful > 0 {
            format!(
                "Uncertain ({} of {all} not certain)",
                count(doubtful, "track")
            )
        } else {
            "Uncertain (hidden track not certain)".to_owned()
        }
    } else if proven as usize == all && all > 0 {
        "Accurate (all tracks verified against AccurateRip/CTDB)".to_owned()
    } else if proven == 0 {
        "Locally verified (no database matches; every track settled cleanly)".to_owned()
    } else {
        format!(
            "Accurate / locally verified ({} of {all} verified by database, rest settled locally)",
            count(proven, "track")
        )
    };
    if rip.partial {
        base.push_str(" [partial rip]");
    }
    if deemphasize && rip.tracks.iter().any(|t| t.pre_emphasis) {
        base.push_str(" [de-emphasized derivative]");
    }
    base
}

fn msf_dot(sectors: u32) -> String {
    let seconds = sectors / SECTORS_PER_SECOND;
    format!(
        "{}:{:02}.{:02}",
        seconds / 60,
        seconds % 60,
        sectors % SECTORS_PER_SECOND
    )
}

fn count(number: u32, of: &str) -> String {
    format!("{number} {of}{}", if number == 1 { "" } else { "s" })
}

fn samples(off: i32) -> String {
    let sign = if off < 0 { '-' } else { '+' };
    format!("{sign}{}", count(off.unsigned_abs(), "sample"))
}

fn flag_source_label(source: FlagSource) -> &'static str {
    match source {
        FlagSource::Toc => "TOC",
        FlagSource::SubchannelQ => "subchannel Q",
        FlagSource::Both => "TOC + subchannel Q",
        FlagSource::None | FlagSource::SubchannelUnavailable => "flag",
    }
}

fn metadata_source_label(source: MetadataSource) -> &'static str {
    match source {
        MetadataSource::MusicBrainz => "MusicBrainz",
        MetadataSource::Discogs => "Discogs",
        MetadataSource::CdText => "CD-Text",
        MetadataSource::Manual => "Manual",
    }
}

fn gap_mode_label(mode: GapMode) -> &'static str {
    match mode {
        GapMode::Append => "Appended to previous track",
        GapMode::Prepend => "Prepended to track",
        GapMode::LeaveOut => "Left out (lossy layout)",
        GapMode::SingleFile => "Single-file disc image",
    }
}

fn format_hdcd(info: HdcdInfo) -> String {
    format!(
        "Detected (Peak Extend: {}, Transient Filter: {}, LLE min gain: {:.1} dB, {} packets)",
        if info.peak_extend { "yes" } else { "no" },
        if info.transient_filter { "yes" } else { "no" },
        info.min_gain_db,
        info.packet_count
    )
}

fn sanitize_inline(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{Drive, Extras};
    use crate::extract::{Event, Known, Options, Watch, rip};
    use crate::sim::SimDrive;
    use crate::toc::{DiscToc, Entry, SECTOR_SAMPLES};

    struct Quiet;
    impl Watch for Quiet {
        fn on(&mut self, _event: Event<'_>) -> bool {
            true
        }
    }

    fn sample_rip() -> (Rip, crate::drive::Model) {
        let entries = vec![
            Entry {
                number: 1,
                start: 0,
                data: false,
                pre_emphasis: false,
            },
            Entry {
                number: 2,
                start: 300,
                data: false,
                pre_emphasis: true,
            },
        ];
        let toc = DiscToc::checked(entries, 600).unwrap();
        let audio = (0..600 * SECTOR_SAMPLES as u32)
            .map(|n| n.wrapping_mul(0x9E37_79B1) & 0x0FFF_0FFF)
            .collect();
        let mut drive = SimDrive::new(
            toc.clone(),
            audio,
            0,
            Extras {
                c2: true,
                subcode: true,
            },
        );
        let ripped = rip(
            &mut drive,
            &toc,
            Options::default(),
            &Known::default(),
            &mut |_| None,
            &mut Quiet,
        )
        .unwrap();
        (ripped, drive.model().clone())
    }

    #[test]
    fn handling_describes_only_pre_emphasized_audio() {
        let (mut rip, model) = sample_rip();
        let about = About {
            album: None,
            cover: None,
            drive: &model,
            when: "2026-12-26",
        };
        for (deemphasize, expected) in [
            (false, "Preserved raw PCM (FLAGS PRE + PRE_EMPHASIS=1)"),
            (
                true,
                "De-emphasized derivative written (50/15 us IEC 60908)",
            ),
        ] {
            let ctx = LogContext {
                deemphasize,
                ..LogContext::default()
            };
            rip.tracks[1].pre_emphasis = true;
            let text = format_log(&rip, &about, &[], &ctx);
            assert!(
                text.lines()
                    .any(|line| line == format!("Pre-emphasis handling {expected}"))
            );
            rip.tracks[1].pre_emphasis = false;
            let text = format_log(&rip, &about, &[], &ctx);
            assert!(!text.contains("Pre-emphasis handling"));
            assert!(!text.contains(expected));
        }
    }

    #[test]
    fn physical_id_omits_host_paths() {
        let (rip, model) = sample_rip();
        let about = About {
            album: None,
            cover: None,
            drive: &model,
            when: "2026-12-26",
        };
        for id in [
            "/sys/devices/drive",
            r"\\host\drive",
            r"D:\drive",
            " c:/drive",
            "ACME-42",
        ] {
            let info = DriveLogInfo {
                physical_id: Some(id.into()),
                ..DriveLogInfo::default()
            };
            let ctx = LogContext {
                drive_info: Some(&info),
                ..LogContext::default()
            };
            let text = format_log(&rip, &about, &[], &ctx);
            assert_eq!(text.contains(id.trim()), id == "ACME-42");
        }
    }

    #[test]
    fn verify_log_validates_fresh_crlf_tampered_trailing_and_missing() {
        let (rip, model) = sample_rip();
        let about = About {
            album: None,
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let names = vec!["01 Track 01.flac".to_owned(), "02 Track 02.flac".to_owned()];
        let log = format_log(&rip, &about, &names, &LogContext::default());
        assert!(log.starts_with(&format!(
            "Ritornel {} CD rip log\n",
            env!("CARGO_PKG_VERSION")
        )));
        assert_eq!(verify_log(&log), LogIntegrity::Valid);

        // CRLF line endings validate identically.
        let crlf = log.replace('\n', "\r\n");
        assert_eq!(verify_log(&crlf), LogIntegrity::Valid);

        // Modifying a single character in body fails integrity.
        let mut modified = log.clone();
        let idx = modified.find("Log format").unwrap();
        modified.replace_range(idx..idx + 1, "l");
        assert_eq!(verify_log(&modified), LogIntegrity::Invalid);

        // Appending trailing garbage after the checksum fails integrity.
        let with_garbage = format!("{log}extra line\n");
        assert_eq!(verify_log(&with_garbage), LogIntegrity::Invalid);
        let with_blank = format!("{log}\n");
        assert_eq!(verify_log(&with_blank), LogIntegrity::Invalid);

        // Removing the checksum line reports MissingChecksum.
        let without_footer: String = log
            .lines()
            .filter(|line| !line.starts_with(CHECKSUM_PREFIX))
            .map(|line| format!("{line}\n"))
            .collect();
        assert_eq!(verify_log(&without_footer), LogIntegrity::MissingChecksum);
    }

    #[test]
    fn heavily_scratched_disc_log_stays_well_under_sidecar_limit() {
        let (mut rip, model) = sample_rip();
        rip.tracks[0].doubtful = 10_000;
        rip.tracks[0].doubtful_ranges = (0..10_000_u32)
            .map(|i| SectorRange {
                start_sector: i * 2,
                end_sector: i * 2 + 1,
            })
            .collect();
        rip.tracks[0].reread_ranges = rip.tracks[0].doubtful_ranges.clone();
        let about = About {
            album: None,
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let names = vec!["01 Track 01.flac".to_owned(), "02 Track 02.flac".to_owned()];
        let log = format_log(&rip, &about, &names, &LogContext::default());
        assert!(
            log.len() < 256 * 1024,
            "log size {} exceeded 256 KiB",
            log.len()
        );
        assert!(log.contains("... and 9968 more ranges"), "{log}");
        assert_eq!(verify_log(&log), LogIntegrity::Valid);
    }

    #[test]
    fn lookup_outcomes_are_reported_distinctly() {
        let (rip, model) = sample_rip();
        let about = About {
            album: None,
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let names = vec!["01 Track 01.flac".to_owned(), "02 Track 02.flac".to_owned()];
        let ctx = LogContext {
            lookup: LookupSummary {
                accuraterip: LookupStatus::Offline,
                ctdb: LookupStatus::NotInDatabase,
                metadata: LookupStatus::Failed("timeout".to_owned()),
            },
            ..LogContext::default()
        };
        let log = format_log(&rip, &about, &names, &ctx);
        assert!(
            log.contains(
                "AccurateRip: Offline / skipped; CTDB: Not in database; Metadata: Failed (timeout)"
            ),
            "{log}"
        );
        assert!(log.contains("- Offline\n"), "{log}");
        assert!(log.contains("CTDB              Not in database\n"), "{log}");
    }

    #[test]
    fn verify_log_rejects_empty_checksum_only_and_double_checksum_logs() {
        // Checksum-only file with valid hash of empty body must be rejected.
        let empty_digest = blake3::hash(b"").to_hex();
        let checksum_only = format!("{CHECKSUM_PREFIX}{empty_digest}{CHECKSUM_SUFFIX}\n");
        assert_eq!(verify_log(&checksum_only), LogIntegrity::Invalid);

        // Missing Ritornel header even with valid checksum must be rejected.
        let bogus_body = "Not a ritornel log\n";
        let bogus_digest = blake3::hash(bogus_body.as_bytes()).to_hex();
        let bogus = format!("{bogus_body}{CHECKSUM_PREFIX}{bogus_digest}{CHECKSUM_SUFFIX}\n");
        assert_eq!(verify_log(&bogus), LogIntegrity::Invalid);

        // Double checksum line (even if outer checksum hashes the inner one) must be rejected.
        let (rip, model) = sample_rip();
        let about = About {
            album: None,
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let names = vec!["01 Track 01.flac".to_owned(), "02 Track 02.flac".to_owned()];
        let log = format_log(&rip, &about, &names, &LogContext::default());
        let outer_digest = blake3::hash(log.as_bytes()).to_hex();
        let doubled = format!("{log}{CHECKSUM_PREFIX}{outer_digest}{CHECKSUM_SUFFIX}\n");
        assert_eq!(verify_log(&doubled), LogIntegrity::Invalid);
    }

    #[test]
    fn manual_cdtext_partial_and_drive_sanitization_are_honest() {
        let (mut rip, mut model) = sample_rip();
        model.vendor = "ACME\nINJECT".to_owned();
        model.product = "CD-RW\r\x00".to_owned();
        model.revision = "1.0\nBAD".to_owned();

        let mut manual_album = crate::album::Album {
            title: "Handmade".to_owned(),
            artist: crate::album::Credit::single("Artist"),
            source: MetadataSource::Manual,
            ..Default::default()
        };
        let about_manual = About {
            album: Some(&manual_album),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let names = vec!["01 Track 01.flac".to_owned(), "02 Track 02.flac".to_owned()];
        let log_manual = format_log(&rip, &about_manual, &names, &LogContext::default());
        assert!(log_manual.contains("Metadata: Manual\n"), "{log_manual}");
        assert!(!log_manual.contains("Metadata: Matched"), "{log_manual}");
        assert!(
            log_manual
                .lines()
                .all(|line| !line.starts_with("INJECT") && !line.starts_with("BAD")),
            "{log_manual}"
        );
        assert_eq!(verify_log(&log_manual), LogIntegrity::Valid);

        manual_album.source = MetadataSource::CdText;
        let about_cdtext = About {
            album: Some(&manual_album),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let log_cdtext = format_log(&rip, &about_cdtext, &names, &LogContext::default());
        assert!(log_cdtext.contains("Metadata: CD-Text\n"), "{log_cdtext}");
        assert!(!log_cdtext.contains("Metadata: Matched"), "{log_cdtext}");

        // Partial rip must never print Disc CRC-32 as 00000000 or label Full-disc CRC-32.
        rip.partial = true;
        rip.disc_crc = 0;
        let ctx = LogContext {
            full_disc_crc: Some(0xDEAD_BEEF),
            ..LogContext::default()
        };
        let log_partial = format_log(&rip, &about_cdtext, &names, &ctx);
        assert!(
            log_partial.contains("Disc CRC-32           not available (partial rip)\n"),
            "{log_partial}"
        );
        assert!(
            log_partial.contains("Selected tracks CRC-32 DEADBEEF\n"),
            "{log_partial}"
        );
        assert!(!log_partial.contains("Full-disc CRC-32"), "{log_partial}");
        assert!(
            !log_partial.contains("Disc CRC-32           00000000"),
            "{log_partial}"
        );
    }
}
