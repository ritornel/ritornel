//! Read-only standalone verification for existing ripped album directories.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use flac_codec::metadata::{BlockList, VorbisComment};
use ritornel_domain::layout::{self, AudioFile, Folder, Kind, SIDECAR_MAX_BYTES, Sidecar, Toc};
use ritornel_domain::{SidecarRevisionKey, SourceItemKey};
use serde::{Deserialize, Serialize};

use crate::accuraterip::{self, Match, Place, Sums};
use crate::ctdb;
use crate::cue::{DataTrackRow, GapMode};
use crate::extract::Known;
use crate::hdcd::{HdcdDetector, HdcdInfo};
use crate::log::{self, LogIntegrity};
use crate::replaygain::{AlbumAnalyzer, TrackAnalyzer};
use crate::toc::{DiscToc, Entry, LEAD_IN, SECTOR_SAMPLES, SECTORS_PER_SECOND};
use crate::write::{
    AlbumGainSummary, OutputFormat, decode_audio_stream, hex_bytes, read_flac_streaminfo_md5,
};

/// Verification result for one `.log` sidecar found in the directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogVerification {
    pub file_name: String,
    pub integrity: LogIntegrity,
    pub blake3: String,
}

/// Outcome of recalculating AccurateRip v1/v2 and CTDB checksums against
/// reference database entries (`known`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DatabaseVerificationStatus {
    /// Reference database entries were provided and every track matched.
    Verified,
    /// Reference database entries were provided, but one or more tracks failed
    /// to match them.
    Mismatch,
    /// Disc layout is incomplete (missing tracks, partial rip, or lossy
    /// gap-omitted layout) so full-disc database checksums cannot be verified.
    IncompleteLayout,
    /// No reference database entries were provided or available for this disc.
    NotAvailable,
    /// Verification failed due to a decode or timeline reconstruction error.
    Failed,
}

/// Verification and audio analysis result for one audio file in the directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileVerification {
    pub file_name: String,
    pub format: OutputFormat,
    pub sample_frames: u64,
    pub sectors: Option<u64>,
    pub streaminfo_md5: Option<String>,
    pub decoded_md5: Option<String>,
    pub md5_checked: bool,
    pub md5_ok: bool,
    pub crc32: Option<u32>,
    pub crc32_no_null: Option<u32>,
    pub peak: f32,
    pub replaygain_db: Option<f64>,
    pub replaygain_peak: Option<f64>,
    pub hdcd: HdcdInfo,
    pub error: Option<String>,
    pub ok: bool,
}

/// Disc layout reconstructed from sidecars and exact audio file lengths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutVerification {
    pub disc_id: String,
    pub methods: Vec<String>,
    pub provisional: bool,
    pub leading_data: usize,
    pub track_count: usize,
    pub whole_file: bool,
    pub toc: Toc,
}

/// Per-track AccurateRip and CTDB verification recalculated from decoded audio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackCheck {
    pub track_number: u8,
    pub file_name: String,
    pub accuraterip_v1: u32,
    pub accuraterip_v2: u32,
    pub accuraterip_match: Option<Match>,
    pub ctdb_crc32: u32,
    pub ctdb_confidence: u32,
}

/// Complete verification report returned by [`verify_directory`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub directory: PathBuf,
    pub logs: Vec<LogVerification>,
    pub oversized_logs: Vec<String>,
    pub files: Vec<FileVerification>,
    pub missing_tracks: Vec<u8>,
    pub decode_errors: Vec<String>,
    pub album_replaygain: Option<AlbumGainSummary>,
    pub layout: Option<LayoutVerification>,
    /// The physical TOC for database lookups, including any second data session.
    #[serde(default)]
    pub toc: Option<DiscToc>,
    pub database_status: DatabaseVerificationStatus,
    pub disc_ctdb_crc32: Option<u32>,
    pub disc_ctdb_confidence: u32,
    pub track_checks: Vec<TrackCheck>,
    pub ok: bool,
}

/// Metadata parsed from a `.cue` sidecar for timeline reconstruction and
/// missing-track / lossy-layout detection.
#[derive(Debug, Default)]
struct ParsedCue {
    lossy_gaps_omitted: bool,
    partial: bool,
    leading_data: usize,
    data: Vec<DataTrackRow>,
    /// Separate HTOA file referenced before Track 1's primary file (if any).
    htoa_file: Option<String>,
    /// Per audio track: `track_number -> (primary_file_name, index01_sectors)`.
    tracks: BTreeMap<u8, (String, u64)>,
    /// All distinct `FILE` names referenced by the CUE sheet.
    referenced_files: Vec<String>,
}

/// Per-track metadata parsed from a Ritornel `.log` sidecar.
#[derive(Debug, Default)]
struct LogTrackMeta {
    file_name: Option<String>,
    pcm_md5: Option<String>,
    pregap_sectors: Option<u64>,
    pregap_is_htoa: bool,
}

/// Metadata parsed from a Ritornel `.log` sidecar.
#[derive(Debug, Default)]
struct ParsedLog {
    partial: bool,
    gap_mode: Option<GapMode>,
    toc_audio_tracks: Vec<u8>,
    data: Vec<DataTrackRow>,
    htoa: Option<LogTrackMeta>,
    tracks: BTreeMap<u8, LogTrackMeta>,
}

/// One decoded audio file indexed for timeline reconstruction.
#[derive(Debug, Clone)]
struct IndexedAudio {
    file_idx: usize,
    name: String,
    path: PathBuf,
    format: OutputFormat,
    sectors: Option<u64>,
    track_tag: Option<u64>,
}

/// One contiguous slice of a decoded audio file mapped onto the canonical
/// disc-audio timeline `[0 .. total_audio_samples)`.
#[derive(Debug, Clone)]
struct TimelineSegment {
    file_name: String,
    file_path: PathBuf,
    format: OutputFormat,
    file_start_sample: usize,
    sample_count: usize,
    timeline_start_sample: usize,
}

struct TimelinePlan {
    segments: Vec<TimelineSegment>,
    single_file_idx: Option<usize>,
    pregap_samples: usize,
    track_file_names: Vec<String>,
}

/// Performs a read-only integrity, layout, ReplayGain, HDCD, and optional
/// AccurateRip / CTDB verification of every file in `dir`.
pub fn verify_directory(dir: &Path, known: Option<&Known>) -> io::Result<VerifyReport> {
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        entries.push((name, entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut logs = Vec::new();
    let mut oversized_logs = Vec::new();
    let mut sidecars: Vec<Sidecar> = Vec::new();
    let mut parsed_logs: Vec<ParsedLog> = Vec::new();
    let mut parsed_cues: Vec<ParsedCue> = Vec::new();
    let mut data_rows = BTreeMap::new();
    let mut rev_id = 1_i64;

    // Pass 0: read and parse sidecars so per-file log PCM MD5s are known
    // before audio verification begins.
    for (name, path) in &entries {
        let Some(kind) = layout::kind(name) else {
            continue;
        };
        let meta = fs::metadata(path)?;
        if meta.len() > SIDECAR_MAX_BYTES {
            if kind == Kind::Log {
                oversized_logs.push(name.clone());
            }
            continue;
        }
        let bytes = fs::read(path)?;
        if !layout::keeps(name, &bytes) {
            continue;
        }
        let revision = SidecarRevisionKey::from_raw(rev_id);
        let text = layout::decode(&bytes);
        match kind {
            Kind::Log => {
                let integrity = log::verify_log(&text);
                let blake3 = blake3::hash(&bytes).to_hex().to_string();
                logs.push(LogVerification {
                    file_name: name.clone(),
                    integrity,
                    blake3,
                });
                let mut parsed = parse_log_metadata(&text);
                data_rows.insert(revision, std::mem::take(&mut parsed.data));
                parsed_logs.push(parsed);
            }
            Kind::Cue => {
                let mut parsed = parse_cue_metadata(&text);
                data_rows.insert(revision, std::mem::take(&mut parsed.data));
                parsed_cues.push(parsed);
            }
            Kind::AccurateRip | Kind::Text => {}
        }
        sidecars.push(Sidecar {
            revision,
            name: name.clone(),
            bytes,
        });
        rev_id += 1;
    }

    // Build unique-file expected PCM MD5 lookup from parsed logs (files
    // referenced by only one track within a log; single-file images are
    // checked per-track during the timeline pass). Identical expectations
    // across duplicate logs are deduplicated; conflicting ones fail `ok`.
    let log_md5s = collect_log_md5s(&parsed_logs);
    let unique_file_md5 = log_md5s.unique_file;
    let per_track_log_md5 = log_md5s.per_track;

    // Pass 1: inspect, decode, and analyze every audio file in `dir`.
    let mut files = Vec::new();
    let mut audio_files: Vec<AudioFile> = Vec::new();
    let mut indexed_audio: Vec<IndexedAudio> = Vec::new();
    let mut item_to_audio: BTreeMap<SourceItemKey, usize> = BTreeMap::new();
    let mut decode_errors = log_md5s.conflicts;
    let mut album_rg = AlbumAnalyzer::new();
    let mut item_id = 1_i64;

    for (name, path) in &entries {
        if layout::kind(name).is_some() {
            continue;
        }
        let Some(fmt) = audio_format(name) else {
            continue;
        };
        let expected_md5 = unique_file_md5
            .get(&name.to_ascii_lowercase())
            .map(String::as_str);
        let (file_ver, track_gain, track_tag, title_tag) =
            inspect_audio_file(path, name, fmt, expected_md5);
        if let Some(err) = &file_ver.error
            && file_ver.decoded_md5.is_none()
        {
            decode_errors.push(format!("{name}: {err}"));
        }
        if track_tag != Some(0)
            && let Some(gain) = &track_gain
        {
            album_rg.add_track(gain);
        }
        let key = SourceItemKey::from_raw(item_id);
        item_id += 1;
        let file_idx = files.len();
        item_to_audio.insert(key, file_idx);
        indexed_audio.push(IndexedAudio {
            file_idx,
            name: name.clone(),
            path: path.clone(),
            format: fmt,
            sectors: file_ver.sectors,
            track_tag,
        });
        audio_files.push(AudioFile {
            item: key,
            name: name.clone(),
            track: track_tag,
            title: title_tag,
            sectors: file_ver.sectors,
            present: true,
        });
        files.push(file_ver);
    }

    let album_replaygain = (!files.is_empty()).then(|| AlbumGainSummary::from(album_rg.finish()));

    // Reconstruct disc layout from sidecars + exact audio lengths.
    let folder = Folder {
        path: String::new(),
        files: audio_files,
    };
    let sidecar_map = BTreeMap::from([(String::new(), sidecars)]);
    let found_folders = layout::layouts(&[folder], &sidecar_map);
    let chosen_layout = found_folders
        .into_iter()
        .flat_map(|f| f.layouts)
        .min_by_key(|l| l.provisional);

    let parsed_cue = parsed_cues.first();
    let parsed_log = parsed_logs.first();
    let is_lossy_leave_out = parsed_cues.iter().any(|c| c.lossy_gaps_omitted)
        || parsed_logs
            .iter()
            .any(|l| l.gap_mode == Some(GapMode::LeaveOut));
    let is_partial = parsed_cues.iter().any(|c| c.partial) || parsed_logs.iter().any(|l| l.partial);

    let missing_tracks = detect_missing_tracks(
        &indexed_audio,
        &parsed_cues,
        &parsed_logs,
        chosen_layout.as_ref(),
        is_partial,
    );

    // Pass 2: build canonical disc-audio PCM timeline and recalculate AR/CTDB.
    let mut disc_ctdb_crc32 = None;
    let mut disc_ctdb_confidence = 0_u32;
    let mut track_checks = Vec::new();
    let mut is_single_file_layout = chosen_layout
        .as_ref()
        .is_some_and(|l| l.whole_file.is_some());
    let mut database_status = DatabaseVerificationStatus::NotAvailable;

    if !decode_errors.is_empty() {
        database_status = DatabaseVerificationStatus::Failed;
    } else if !missing_tracks.is_empty() || is_lossy_leave_out || is_partial {
        database_status = DatabaseVerificationStatus::IncompleteLayout;
    } else if let Some(layout) = &chosen_layout {
        match build_timeline(
            layout,
            parsed_cue,
            parsed_log,
            &indexed_audio,
            &item_to_audio,
        ) {
            Some(plan) => {
                if plan.single_file_idx.is_some() {
                    is_single_file_layout = true;
                }
                match evaluate_timeline(layout, &plan, known) {
                    Ok(eval) => {
                        // For SingleFile WAV, verify per-track and HTOA sliced
                        // PCM MD5s against the rip log so length-preserving
                        // edits are caught.
                        if let Some(img_idx) = plan.single_file_idx
                            && let Some(img_ver) = files.get_mut(img_idx)
                            && img_ver.format == OutputFormat::Wav
                        {
                            verify_single_file_wav_md5s(
                                img_ver,
                                &eval.checks,
                                &eval.track_md5s,
                                eval.htoa_md5.as_deref(),
                                &per_track_log_md5,
                            );
                        }
                        disc_ctdb_crc32 = Some(eval.disc_crc);
                        if let Some(known) = known {
                            disc_ctdb_confidence = known
                                .entries
                                .iter()
                                .filter(|e| e.disc == eval.disc_crc)
                                .fold(0_u32, |acc, e| acc.saturating_add(e.confidence));
                        }
                        database_status =
                            classify_database_status(&eval.checks, disc_ctdb_confidence, known);
                        track_checks = eval.checks;
                    }
                    Err(err) => {
                        decode_errors.push(format!("timeline verification failed: {err}"));
                        database_status = DatabaseVerificationStatus::Failed;
                    }
                }
            }
            None => {
                database_status = if files.iter().all(|f| f.ok) {
                    DatabaseVerificationStatus::IncompleteLayout
                } else {
                    DatabaseVerificationStatus::Failed
                };
            }
        }
    }

    let layout_ver = chosen_layout.as_ref().map(|l| LayoutVerification {
        disc_id: l.disc_id.clone(),
        methods: l.found.iter().map(|(m, _)| m.as_str().to_owned()).collect(),
        provisional: l.provisional,
        leading_data: l.leading_data,
        track_count: l.toc.starts.len().saturating_sub(l.leading_data),
        whole_file: is_single_file_layout,
        toc: l.toc.clone(),
    });

    let files_ok = !files.is_empty() && files.iter().all(|f| f.ok);
    let logs_ok = logs.iter().all(|l| l.integrity == LogIntegrity::Valid);
    let layout_ok = layout_ver.as_ref().is_none_or(|l| !l.provisional);
    let db_ok = !matches!(
        database_status,
        DatabaseVerificationStatus::Mismatch | DatabaseVerificationStatus::Failed
    );
    let ok = files_ok
        && logs_ok
        && oversized_logs.is_empty()
        && missing_tracks.is_empty()
        && decode_errors.is_empty()
        && layout_ok
        && db_ok;

    Ok(VerifyReport {
        directory: dir.to_path_buf(),
        logs,
        oversized_logs,
        files,
        missing_tracks,
        decode_errors,
        album_replaygain,
        layout: layout_ver,
        toc: chosen_layout
            .as_ref()
            .and_then(|l| physical_toc(l, &data_rows)),
        database_status,
        disc_ctdb_crc32,
        disc_ctdb_confidence,
        track_checks,
        ok,
    })
}

/// Reconstructs a physical TOC using the same layout and sidecars as verification.
/// Callers already verifying a directory can use [`VerifyReport::toc`] directly.
pub fn reconstruct_toc(dir: &Path) -> Option<DiscToc> {
    verify_directory(dir, None).ok()?.toc
}

fn physical_toc(
    layout: &layout::Layout,
    data_rows: &BTreeMap<SidecarRevisionKey, Vec<DataTrackRow>>,
) -> Option<DiscToc> {
    if layout.provisional || layout.leading_data >= layout.toc.starts.len() {
        return None;
    }
    let mut entries = Vec::new();
    for (idx, &start) in layout.toc.starts.iter().enumerate() {
        entries.push(Entry {
            number: u8::try_from(idx + 1).ok()?,
            start: u32::try_from(start).ok()?,
            data: idx < layout.leading_data,
            pre_emphasis: false,
        });
    }
    // Layout already includes leading data but ends at the audio lead-out.
    // Only use session-two rows from sidecars that established this layout.
    let mut trailing = BTreeMap::new();
    for (_, revision) in &layout.found {
        for row in data_rows.get(revision).into_iter().flatten() {
            if usize::from(row.number) <= layout.leading_data {
                continue;
            }
            if let Some(previous) = trailing.insert(row.number, row)
                && previous != row
            {
                return None;
            }
        }
    }
    let audio_end = u32::try_from(layout.toc.lead_out).ok()?;
    let mut lead_out = audio_end;
    if !trailing.is_empty() {
        lead_out = audio_end.checked_add(11_400)?;
        for row in trailing.values() {
            if row.start != lead_out || usize::from(row.number) != entries.len() + 1 {
                return None;
            }
            entries.push(Entry {
                number: row.number,
                start: row.start,
                data: true,
                pre_emphasis: false,
            });
            lead_out = row.last.checked_add(1)?;
        }
    }
    let mut toc = DiscToc::checked(entries, lead_out)?;
    toc.audio_end = (lead_out != audio_end).then_some(audio_end);
    Some(toc)
}

fn verify_single_file_wav_md5s(
    img_ver: &mut FileVerification,
    checks: &[TrackCheck],
    track_md5s: &[String],
    htoa_md5: Option<&str>,
    per_track_log_md5: &BTreeMap<u8, (String, String)>,
) {
    let mut checked_any = false;
    let mut all_match = true;
    if let Some((log_file, expected_md5)) = per_track_log_md5.get(&0)
        && log_file.eq_ignore_ascii_case(&img_ver.file_name)
    {
        checked_any = true;
        if !htoa_md5.is_some_and(|actual| expected_md5.eq_ignore_ascii_case(actual)) {
            all_match = false;
        }
    }
    for (check, actual_md5) in checks.iter().zip(track_md5s) {
        if let Some((log_file, expected_md5)) = per_track_log_md5.get(&check.track_number)
            && log_file.eq_ignore_ascii_case(&img_ver.file_name)
        {
            checked_any = true;
            if !expected_md5.eq_ignore_ascii_case(actual_md5) {
                all_match = false;
            }
        }
    }
    if checked_any {
        img_ver.md5_checked = true;
        img_ver.md5_ok = all_match;
        if !all_match {
            img_ver.ok = false;
            img_ver.error = Some("WAV track PCM MD5 mismatch against rip log".to_owned());
        }
    }
}

fn classify_database_status(
    checks: &[TrackCheck],
    disc_ctdb_confidence: u32,
    known: Option<&Known>,
) -> DatabaseVerificationStatus {
    let Some(known) = known else {
        return DatabaseVerificationStatus::NotAvailable;
    };
    let has_ar = !known.pressings.is_empty();
    let has_ctdb = !known.entries.is_empty();
    if !has_ar && !has_ctdb {
        return DatabaseVerificationStatus::NotAvailable;
    }
    if checks.is_empty() {
        return DatabaseVerificationStatus::Mismatch;
    }
    let ar_ok = !has_ar || checks.iter().all(|t| t.accuraterip_match.is_some());
    let ctdb_ok =
        !has_ctdb || (disc_ctdb_confidence > 0 && checks.iter().all(|t| t.ctdb_confidence > 0));
    if ar_ok && ctdb_ok {
        DatabaseVerificationStatus::Verified
    } else {
        DatabaseVerificationStatus::Mismatch
    }
}

fn audio_format(name: &str) -> Option<OutputFormat> {
    let (_, ext) = name.rsplit_once('.')?;
    match ext.to_ascii_lowercase().as_str() {
        "flac" => Some(OutputFormat::Flac),
        "wav" => Some(OutputFormat::Wav),
        _ => None,
    }
}

fn inspect_audio_file(
    path: &Path,
    name: &str,
    format: OutputFormat,
    expected_log_md5: Option<&str>,
) -> (
    FileVerification,
    Option<crate::replaygain::TrackGain>,
    Option<u64>,
    Option<String>,
) {
    let (track_tag, title_tag) = if format == OutputFormat::Flac {
        read_flac_tags(path)
    } else {
        (None, None)
    };
    let streaminfo_md5 = if format == OutputFormat::Flac {
        read_flac_streaminfo_md5(path).ok()
    } else {
        None
    };

    let mut crc = crc32fast::Hasher::new();
    let mut crc_no_null = crc32fast::Hasher::new();
    let mut md5 = md5::Context::new();
    let mut rg = TrackAnalyzer::new();
    let mut hdcd = HdcdDetector::new();
    let mut peak_max = 0_u16;
    let mut sample_frames = 0_u64;
    let mut non_null = Vec::new();

    let decode_res = decode_audio_stream(path, format, |pcm| {
        crc.update(pcm);
        md5.consume(pcm);
        rg.feed_pcm(pcm);
        hdcd.feed_pcm(pcm);
        non_null.clear();
        for frame in pcm.as_chunks::<4>().0 {
            let sample = u32::from_le_bytes(*frame);
            let left = sample as i16;
            let right = (sample >> 16) as i16;
            peak_max = peak_max.max(left.unsigned_abs()).max(right.unsigned_abs());
            if sample != 0 {
                non_null.extend_from_slice(frame);
            }
            sample_frames += 1;
        }
        crc_no_null.update(&non_null);
    });

    match decode_res {
        Ok(()) => {
            let decoded_md5 = md5.finalize().0;
            let decoded_hex = hex_bytes(&decoded_md5);
            let streaminfo_hex = streaminfo_md5.map(|m| hex_bytes(&m));
            let (md5_checked, md5_ok, error, ok) = match format {
                OutputFormat::Flac => {
                    let si_present = streaminfo_md5.is_some_and(|m| m != [0; 16]);
                    let si_ok = si_present && streaminfo_md5 == Some(decoded_md5);
                    let log_ok =
                        expected_log_md5.is_none_or(|exp| exp.eq_ignore_ascii_case(&decoded_hex));
                    let err = if !si_present {
                        Some("FLAC STREAMINFO MD5 missing or zero".to_owned())
                    } else if !si_ok {
                        Some("FLAC STREAMINFO MD5 mismatch".to_owned())
                    } else if !log_ok {
                        Some("FLAC PCM MD5 mismatch against rip log".to_owned())
                    } else {
                        None
                    };
                    (
                        si_present || expected_log_md5.is_some(),
                        si_ok && log_ok,
                        err,
                        si_ok && log_ok,
                    )
                }
                OutputFormat::Wav => match expected_log_md5 {
                    Some(exp) => {
                        let matched = exp.eq_ignore_ascii_case(&decoded_hex);
                        let err =
                            (!matched).then(|| "WAV PCM MD5 mismatch against rip log".to_owned());
                        (true, matched, err, matched)
                    }
                    None => (false, false, None, true),
                },
            };
            let gain = rg.finish();
            let hdcd_info = hdcd.finish();
            let sectors = (sample_frames > 0
                && sample_frames.is_multiple_of(SECTOR_SAMPLES as u64))
            .then_some(sample_frames / SECTOR_SAMPLES as u64);
            let ver = FileVerification {
                file_name: name.to_owned(),
                format,
                sample_frames,
                sectors,
                streaminfo_md5: streaminfo_hex,
                decoded_md5: Some(decoded_hex),
                md5_checked,
                md5_ok,
                crc32: Some(crc.finalize()),
                crc32_no_null: Some(crc_no_null.finalize()),
                peak: f32::from(peak_max) / 32_768.0,
                replaygain_db: gain.gain_db,
                replaygain_peak: Some(gain.true_peak),
                hdcd: hdcd_info,
                error,
                ok,
            };
            (ver, Some(gain), track_tag, title_tag)
        }
        Err(err) => {
            let ver = FileVerification {
                file_name: name.to_owned(),
                format,
                sample_frames,
                sectors: None,
                streaminfo_md5: streaminfo_md5.map(|m| hex_bytes(&m)),
                decoded_md5: None,
                md5_checked: false,
                md5_ok: false,
                crc32: None,
                crc32_no_null: None,
                peak: 0.0,
                replaygain_db: None,
                replaygain_peak: None,
                hdcd: HdcdInfo::default(),
                error: Some(err.to_string()),
                ok: false,
            };
            (ver, None, track_tag, title_tag)
        }
    }
}

fn read_flac_tags(path: &Path) -> (Option<u64>, Option<String>) {
    let Ok(blocks) = BlockList::open(path) else {
        return (None, None);
    };
    let Some(vc) = blocks.get::<VorbisComment>() else {
        return (None, None);
    };
    let track = vc
        .get("TRACKNUMBER")
        .and_then(|v| v.split('/').next())
        .and_then(|n| n.trim().parse::<u64>().ok());
    let title = vc.get("TITLE").map(str::to_owned);
    (track, title)
}

struct LogMd5s {
    unique_file: BTreeMap<String, String>,
    per_track: BTreeMap<u8, (String, String)>,
    conflicts: Vec<String>,
}

fn collect_log_md5s(parsed_logs: &[ParsedLog]) -> LogMd5s {
    let mut unique: BTreeMap<String, String> = BTreeMap::new();
    let mut per_track: BTreeMap<u8, (String, String)> = BTreeMap::new();
    let mut conflicts: Vec<String> = Vec::new();

    for log in parsed_logs {
        let mut counts_in_log: BTreeMap<String, usize> = BTreeMap::new();
        let mut entries_in_log: Vec<(u8, String, String)> = Vec::new();
        if let Some(htoa) = &log.htoa
            && let (Some(file), Some(md5)) = (&htoa.file_name, &htoa.pcm_md5)
        {
            *counts_in_log.entry(file.to_ascii_lowercase()).or_insert(0) += 1;
            entries_in_log.push((0, file.clone(), md5.clone()));
        }
        for (&track_num, meta) in &log.tracks {
            if let (Some(file), Some(md5)) = (&meta.file_name, &meta.pcm_md5) {
                *counts_in_log.entry(file.to_ascii_lowercase()).or_insert(0) += 1;
                entries_in_log.push((track_num, file.clone(), md5.clone()));
            }
        }
        for (track_num, file, md5) in entries_in_log {
            let key = file.to_ascii_lowercase();
            if counts_in_log.get(&key).copied() == Some(1) {
                match unique.get(&key) {
                    Some(prev) if !prev.eq_ignore_ascii_case(&md5) => {
                        conflicts.push(format!("conflicting log PCM MD5 expectations for {file}"));
                    }
                    Some(_) => {}
                    None => {
                        unique.insert(key, md5.clone());
                    }
                }
            }
            match per_track.get(&track_num) {
                Some((prev_file, prev_md5))
                    if !prev_file.eq_ignore_ascii_case(&file)
                        || !prev_md5.eq_ignore_ascii_case(&md5) =>
                {
                    conflicts.push(format!(
                        "conflicting log PCM MD5 expectations for track {track_num:02}"
                    ));
                }
                Some(_) => {}
                None => {
                    per_track.insert(track_num, (file, md5));
                }
            }
        }
    }
    LogMd5s {
        unique_file: unique,
        per_track,
        conflicts,
    }
}

fn parse_msf(text: &str) -> Option<u64> {
    let mut parts = text.trim().split(':');
    let m: u64 = parts.next()?.parse().ok()?;
    let s: u64 = parts.next()?.parse().ok()?;
    let f: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || s >= 60 || f >= SECTORS_PER_SECOND as u64 {
        return None;
    }
    Some((m * 60 + s) * SECTORS_PER_SECOND as u64 + f)
}

fn parse_cue_file_name(line: &str) -> Option<String> {
    let head = line.get(..4)?;
    let rest = line.get(4..)?;
    if !head.eq_ignore_ascii_case("FILE") || !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.rfind('"')?;
        let raw = quoted.get(..end)?;
        let base = raw.replace('\\', "/");
        Some(base.rsplit('/').next().unwrap_or(&base).to_owned())
    } else {
        let raw = rest.split_whitespace().next()?;
        let base = raw.replace('\\', "/");
        Some(base.rsplit('/').next().unwrap_or(&base).to_owned())
    }
}

fn data_row(number: &str, start: &str, last: &str) -> Option<DataTrackRow> {
    let number = number.parse().ok()?;
    let start = start.parse().ok()?;
    let last = last.parse().ok()?;
    ((1..=99).contains(&number) && start <= last && last < u32::MAX - LEAD_IN).then_some(
        DataTrackRow {
            number,
            start,
            last,
        },
    )
}

fn parse_cue_metadata(text: &str) -> ParsedCue {
    let mut parsed = ParsedCue::default();
    let mut current_file: Option<String> = None;
    let mut current_track: Option<u8> = None;
    let mut seen_audio_track = false;
    let mut leading_data_ended = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("REM ") {
            let mut words = line.split_whitespace();
            let _ = words.next();
            match words.next().map(str::to_ascii_uppercase).as_deref() {
                Some("RITORNEL_LAYOUT") => {
                    if words
                        .next()
                        .is_some_and(|w| w.eq_ignore_ascii_case("lossy-gaps-omitted"))
                    {
                        parsed.lossy_gaps_omitted = true;
                    }
                }
                Some("RITORNEL_PARTIAL") => {
                    if words.next().is_some_and(|w| w.eq_ignore_ascii_case("true")) {
                        parsed.partial = true;
                    }
                }
                Some("RITORNEL_DATA_TRACK") => {
                    if let (Some(number), Some(start), Some(last), None) =
                        (words.next(), words.next(), words.next(), words.next())
                        && let Some(row) = data_row(number, start, last)
                    {
                        parsed.data.push(row);
                        if !leading_data_ended {
                            parsed.leading_data += 1;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if let Some(file) = parse_cue_file_name(line) {
            if !parsed
                .referenced_files
                .iter()
                .any(|f| f.eq_ignore_ascii_case(&file))
            {
                parsed.referenced_files.push(file.clone());
            }
            current_file = Some(file);
            continue;
        }
        if upper.starts_with("TRACK ") {
            let mut words = line.split_whitespace();
            let _ = words.next();
            if let (Some(num_str), Some(kind)) = (words.next(), words.next())
                && kind.eq_ignore_ascii_case("AUDIO")
                && let Ok(num) = num_str.parse::<u8>()
            {
                leading_data_ended = true;
                current_track = Some(num);
                seen_audio_track = true;
            } else {
                current_track = None;
            }
            continue;
        }
        if upper.starts_with("PREGAP ") {
            let first_audio = parsed.leading_data as u8 + 1;
            if let Some(num) = current_track
                && num > first_audio
            {
                parsed.lossy_gaps_omitted = true;
            }
            continue;
        }
        if upper.starts_with("INDEX 00 ") {
            let first_audio = parsed.leading_data as u8 + 1;
            if current_track == Some(first_audio)
                && let Some(file) = &current_file
                && !parsed.tracks.contains_key(&first_audio)
                && parsed.htoa_file.is_none()
            {
                // Recorded tentatively; cleared if Track 1's INDEX 01 is in the same FILE.
                parsed.htoa_file = Some(file.clone());
            }
            continue;
        }
        if upper.starts_with("INDEX 01 ")
            && let Some(num) = current_track
            && let Some(file) = &current_file
            && let Some(sectors) = parse_msf(line.get(8..).unwrap_or_default())
        {
            if parsed
                .htoa_file
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(file))
            {
                parsed.htoa_file = None;
            }
            parsed.tracks.insert(num, (file.clone(), sectors));
            let _ = seen_audio_track;
        }
    }
    parsed
}

fn parse_log_metadata(text: &str) -> ParsedLog {
    let mut parsed = ParsedLog::default();
    let mut section: Option<u8> = None; // Some(0) = HTOA, Some(n) = Track n
    let mut in_toc = false;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "TOC" {
            in_toc = true;
            section = None;
            continue;
        }
        if in_toc {
            let parts: Vec<&str> = trimmed.split('|').map(str::trim).collect();
            if parts.len() >= 5
                && let Some(num) = parts.first().and_then(|s| s.parse::<u8>().ok())
            {
                let is_data = parts.get(5).is_some_and(|k| k.eq_ignore_ascii_case("data"));
                if !is_data {
                    parsed.toc_audio_tracks.push(num);
                } else if let [number, _, _, start, last, _] = parts.as_slice()
                    && let Some(row) = data_row(number, start, last)
                {
                    parsed.data.push(row);
                }
                continue;
            }
            if trimmed.starts_with("Track |") || trimmed.starts_with("---") {
                continue;
            }
            in_toc = false;
        }
        if trimmed == "Track 00 (Hidden)" {
            section = Some(0);
            parsed.htoa = Some(LogTrackMeta::default());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Track ")
            && !raw_line.starts_with(' ')
            && let Ok(num) = rest.trim().parse::<u8>()
        {
            section = Some(num);
            parsed.tracks.entry(num).or_default();
            continue;
        }
        if let Some(sec) = section
            && raw_line.starts_with("    ")
        {
            let target = if sec == 0 {
                parsed.htoa.as_mut()
            } else {
                parsed.tracks.get_mut(&sec)
            };
            if let Some(meta) = target {
                if let Some(val) = trimmed.strip_prefix("File") {
                    let v = val.trim();
                    if !v.is_empty() && v != "(not written)" {
                        meta.file_name = Some(v.to_owned());
                    }
                } else if let Some(val) = trimmed.strip_prefix("PCM MD5") {
                    let v = val.trim();
                    if v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
                        meta.pcm_md5 = Some(v.to_ascii_lowercase());
                    }
                } else if let Some(val) = trimmed.strip_prefix("Pre-gap") {
                    let v = val.trim();
                    let time = v.split_whitespace().next().unwrap_or_default();
                    meta.pregap_sectors = parse_msf(time);
                    meta.pregap_is_htoa = v.contains("(HTOA)");
                }
            }
            continue;
        }

        // Top-level header key/value lines.
        if let Some(val) = trimmed.strip_prefix("Read mode") {
            if val.contains("(Partial rip)") {
                parsed.partial = true;
            }
        } else if let Some(val) = trimmed.strip_prefix("Disc CRC-32") {
            if val.contains("partial rip") {
                parsed.partial = true;
            }
        } else if let Some(val) = trimmed.strip_prefix("Gap handling") {
            let v = val.trim();
            parsed.gap_mode = if v.starts_with("Appended") {
                Some(GapMode::Append)
            } else if v.starts_with("Prepended") {
                Some(GapMode::Prepend)
            } else if v.starts_with("Left out") {
                Some(GapMode::LeaveOut)
            } else if v.starts_with("Single-file") {
                Some(GapMode::SingleFile)
            } else {
                None
            };
        }
    }

    parsed
}

fn find_audio_by_name<'a>(
    audio: &'a [IndexedAudio],
    expected_name: &str,
) -> Option<&'a IndexedAudio> {
    if let Some(exact) = audio
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case(expected_name))
    {
        return Some(exact);
    }
    let expected_stem = stem_lower(expected_name);
    audio
        .iter()
        .find(|f| !expected_stem.is_empty() && stem_lower(&f.name) == expected_stem)
}

fn stem_lower(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    let stem = match base.rfind('.') {
        Some(at) if at > 0 => base.get(..at).unwrap_or(base),
        _ => base,
    };
    stem.to_ascii_lowercase()
}

fn detect_missing_tracks(
    audio: &[IndexedAudio],
    cues: &[ParsedCue],
    logs: &[ParsedLog],
    chosen_layout: Option<&layout::Layout>,
    is_partial: bool,
) -> Vec<u8> {
    let mut missing = BTreeSet::new();

    for cue in cues {
        if let Some(htoa_file) = &cue.htoa_file
            && find_audio_by_name(audio, htoa_file).is_none()
        {
            missing.insert(0);
        }
        for (&track_num, (file_name, _)) in &cue.tracks {
            if find_audio_by_name(audio, file_name).is_none() {
                missing.insert(track_num);
            }
        }
    }

    for log in logs {
        if let Some(htoa) = &log.htoa
            && let Some(file_name) = &htoa.file_name
            && find_audio_by_name(audio, file_name).is_none()
        {
            missing.insert(0);
        }
        for (&track_num, meta) in &log.tracks {
            if let Some(file_name) = &meta.file_name
                && find_audio_by_name(audio, file_name).is_none()
            {
                missing.insert(track_num);
            }
        }
        if !is_partial && !log.toc_audio_tracks.is_empty() && log.tracks.is_empty() {
            let single_file = audio.len() == 1;
            if !single_file {
                for &track_num in &log.toc_audio_tracks {
                    let has_track = audio.iter().any(|f| {
                        f.track_tag == Some(u64::from(track_num))
                            || leading_track_num(&f.name) == Some(track_num)
                    });
                    if !has_track {
                        missing.insert(track_num);
                    }
                }
            }
        }
    }

    if !is_partial
        && missing.is_empty()
        && let Some(layout) = chosen_layout
    {
        let audio_starts = layout.toc.starts.get(layout.leading_data..).unwrap_or(&[]);
        let track_count = audio_starts.len();
        let first_start = audio_starts.first().copied().unwrap_or(0);
        let total_audio_sectors = layout.toc.lead_out.saturating_sub(first_start);
        let has_single_file = layout.whole_file.is_some()
            || (audio.len() == 1
                && audio.first().and_then(|f| f.sectors).is_some_and(|s| {
                    (layout.leading_data == 0 && s == layout.toc.lead_out)
                        || s == total_audio_sectors
                }));
        if !has_single_file && layout.tracks.len() != track_count {
            for idx in 0..track_count {
                let track_num = (layout.leading_data + idx + 1) as u8;
                let has_track = audio.iter().any(|f| {
                    f.track_tag == Some(u64::from(track_num))
                        || leading_track_num(&f.name) == Some(track_num)
                });
                if !has_track {
                    missing.insert(track_num);
                }
            }
        }
    }

    missing.into_iter().collect()
}

fn leading_track_num(name: &str) -> Option<u8> {
    let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn build_timeline(
    layout: &layout::Layout,
    parsed_cue: Option<&ParsedCue>,
    parsed_log: Option<&ParsedLog>,
    audio: &[IndexedAudio],
    item_to_audio: &BTreeMap<SourceItemKey, usize>,
) -> Option<TimelinePlan> {
    let audio_starts = layout.toc.starts.get(layout.leading_data..)?;
    let track_count = audio_starts.len();
    if track_count == 0 {
        return None;
    }
    let first_audio_start = *audio_starts.first()?;
    let lead_out = layout.toc.lead_out;
    let total_audio_sectors = lead_out.checked_sub(first_audio_start)?;
    let total_audio_samples = (total_audio_sectors as usize) * SECTOR_SAMPLES;

    // Strategy A: SingleFile disc image (standard, HTOA, silent initial pregap,
    // Enhanced CD, or Mixed-Mode).
    if let Some(plan) = build_single_file_timeline(
        layout,
        parsed_cue,
        parsed_log,
        audio,
        item_to_audio,
        first_audio_start..lead_out,
        track_count,
    ) {
        return Some(plan);
    }

    // Strategy B: Multi-file timeline from `.cue` (handles Append and Prepend).
    if let Some(cue) = parsed_cue
        && let Some(plan) = build_cue_multifile_timeline(
            cue,
            audio,
            audio_starts,
            layout.leading_data,
            first_audio_start,
            lead_out,
            total_audio_samples,
        )
    {
        return Some(plan);
    }

    // Strategy C: Multi-file Append directly from `layout.tracks`.
    if layout.tracks.len() == track_count {
        let mut segments = Vec::with_capacity(track_count);
        let mut track_file_names = Vec::with_capacity(track_count);
        let mut cursor = 0_usize;
        let mut valid = true;
        for (idx, &key) in layout.tracks.iter().enumerate() {
            let Some(&a_idx) = item_to_audio.get(&key) else {
                valid = false;
                break;
            };
            let Some(file) = audio.get(a_idx) else {
                valid = false;
                break;
            };
            let start_sec = *audio_starts.get(idx)?;
            let end_sec = audio_starts.get(idx + 1).copied().unwrap_or(lead_out);
            let len_sec = end_sec.checked_sub(start_sec)?;
            if file.sectors != Some(len_sec) {
                valid = false;
                break;
            }
            let sample_count = (len_sec as usize) * SECTOR_SAMPLES;
            segments.push(TimelineSegment {
                file_name: file.name.clone(),
                file_path: file.path.clone(),
                format: file.format,
                file_start_sample: 0,
                sample_count,
                timeline_start_sample: cursor,
            });
            track_file_names.push(file.name.clone());
            cursor += sample_count;
        }
        if valid && cursor == total_audio_samples {
            return Some(TimelinePlan {
                segments,
                single_file_idx: None,
                pregap_samples: 0,
                track_file_names,
            });
        }
    }

    // Strategy D: Multi-file Prepend from `.log` alone (when `.cue` is absent).
    if let Some(log) = parsed_log
        && log.gap_mode == Some(GapMode::Prepend)
        && let Some(plan) = build_log_prepend_timeline(
            log,
            audio,
            audio_starts,
            layout.leading_data,
            first_audio_start,
            lead_out,
            total_audio_samples,
        )
    {
        return Some(plan);
    }

    None
}

fn build_single_file_timeline(
    layout: &layout::Layout,
    parsed_cue: Option<&ParsedCue>,
    parsed_log: Option<&ParsedLog>,
    audio: &[IndexedAudio],
    item_to_audio: &BTreeMap<SourceItemKey, usize>,
    audio_span: std::ops::Range<u64>,
    track_count: usize,
) -> Option<TimelinePlan> {
    let first_audio_start = audio_span.start;
    let lead_out = audio_span.end;
    let total_audio_sectors = lead_out.checked_sub(first_audio_start)?;
    let candidate = layout
        .whole_file
        .and_then(|key| item_to_audio.get(&key).and_then(|&idx| audio.get(idx)))
        .or_else(|| {
            let cue = parsed_cue?;
            if cue.referenced_files.len() == 1 && cue.tracks.len() == track_count {
                find_audio_by_name(audio, cue.referenced_files.first()?)
            } else {
                None
            }
        })
        .or_else(|| {
            let log = parsed_log?;
            if log.gap_mode == Some(GapMode::SingleFile) {
                let first_name = log.tracks.values().next()?.file_name.as_deref()?;
                find_audio_by_name(audio, first_name)
            } else {
                None
            }
        })
        .or_else(|| (audio.len() == 1).then(|| audio.first()).flatten())?;

    let file_sectors = candidate.sectors?;
    let first_track_num = (layout.leading_data + 1) as u8;
    let cue_first_idx1 = parsed_cue
        .and_then(|cue| cue.tracks.get(&first_track_num))
        .map(|(_, idx1)| *idx1);

    let skip_sectors = if layout.leading_data == 0 && file_sectors == lead_out {
        first_audio_start
    } else if file_sectors == total_audio_sectors {
        0
    } else if let Some(idx1) = cue_first_idx1
        && idx1.checked_add(total_audio_sectors) == Some(file_sectors)
    {
        idx1
    } else {
        return None;
    };

    let segment = TimelineSegment {
        file_name: candidate.name.clone(),
        file_path: candidate.path.clone(),
        format: candidate.format,
        file_start_sample: (skip_sectors as usize) * SECTOR_SAMPLES,
        sample_count: (total_audio_sectors as usize) * SECTOR_SAMPLES,
        timeline_start_sample: 0,
    };
    Some(TimelinePlan {
        segments: vec![segment],
        single_file_idx: Some(candidate.file_idx),
        pregap_samples: (skip_sectors as usize) * SECTOR_SAMPLES,
        track_file_names: vec![candidate.name.clone(); track_count],
    })
}

fn build_cue_multifile_timeline(
    cue: &ParsedCue,
    audio: &[IndexedAudio],
    audio_starts: &[u64],
    leading_data: usize,
    first_audio_start: u64,
    lead_out: u64,
    total_audio_samples: usize,
) -> Option<TimelinePlan> {
    let mut segments = Vec::with_capacity(audio_starts.len());
    let mut track_file_names = Vec::with_capacity(audio_starts.len());

    for (idx, &track_start) in audio_starts.iter().enumerate() {
        let track_num = (leading_data + idx + 1) as u8;
        let (file_name, idx1_in_file) = cue.tracks.get(&track_num)?;
        let file = find_audio_by_name(audio, file_name)?;
        let file_sectors = file.sectors?;
        let file_phys_start = track_start.checked_sub(*idx1_in_file)?;
        let file_phys_end = file_phys_start.checked_add(file_sectors)?;
        let seg_start = file_phys_start.max(first_audio_start);
        let seg_end = file_phys_end.min(lead_out);
        if seg_start < seg_end {
            segments.push(TimelineSegment {
                file_name: file.name.clone(),
                file_path: file.path.clone(),
                format: file.format,
                file_start_sample: ((seg_start - file_phys_start) as usize) * SECTOR_SAMPLES,
                sample_count: ((seg_end - seg_start) as usize) * SECTOR_SAMPLES,
                timeline_start_sample: ((seg_start - first_audio_start) as usize) * SECTOR_SAMPLES,
            });
        }
        track_file_names.push(file.name.clone());
    }

    finalize_partition(segments, track_file_names, total_audio_samples)
}

fn build_log_prepend_timeline(
    log: &ParsedLog,
    audio: &[IndexedAudio],
    audio_starts: &[u64],
    leading_data: usize,
    first_audio_start: u64,
    lead_out: u64,
    total_audio_samples: usize,
) -> Option<TimelinePlan> {
    let mut segments = Vec::with_capacity(audio_starts.len());
    let mut track_file_names = Vec::with_capacity(audio_starts.len());

    for (idx, &track_start) in audio_starts.iter().enumerate() {
        let track_num = (leading_data + idx + 1) as u8;
        let meta = log.tracks.get(&track_num)?;
        let file_name = meta.file_name.as_deref()?;
        let file = find_audio_by_name(audio, file_name)?;
        let file_sectors = file.sectors?;
        let idx1_in_file = if idx == 0 {
            if meta.pregap_is_htoa {
                first_audio_start
            } else {
                0
            }
        } else {
            meta.pregap_sectors.unwrap_or(0)
        };
        let file_phys_start = track_start.checked_sub(idx1_in_file)?;
        let file_phys_end = file_phys_start.checked_add(file_sectors)?;
        let seg_start = file_phys_start.max(first_audio_start);
        let seg_end = file_phys_end.min(lead_out);
        if seg_start < seg_end {
            segments.push(TimelineSegment {
                file_name: file.name.clone(),
                file_path: file.path.clone(),
                format: file.format,
                file_start_sample: ((seg_start - file_phys_start) as usize) * SECTOR_SAMPLES,
                sample_count: ((seg_end - seg_start) as usize) * SECTOR_SAMPLES,
                timeline_start_sample: ((seg_start - first_audio_start) as usize) * SECTOR_SAMPLES,
            });
        }
        track_file_names.push(file.name.clone());
    }

    finalize_partition(segments, track_file_names, total_audio_samples)
}

fn finalize_partition(
    mut segments: Vec<TimelineSegment>,
    track_file_names: Vec<String>,
    total_audio_samples: usize,
) -> Option<TimelinePlan> {
    segments.sort_by_key(|s| s.timeline_start_sample);
    let mut cursor = 0_usize;
    for seg in &segments {
        if seg.timeline_start_sample != cursor {
            return None;
        }
        cursor = cursor.checked_add(seg.sample_count)?;
    }
    (cursor == total_audio_samples).then_some(TimelinePlan {
        segments,
        single_file_idx: None,
        pregap_samples: 0,
        track_file_names,
    })
}

struct TimelineEval {
    disc_crc: u32,
    checks: Vec<TrackCheck>,
    track_md5s: Vec<String>,
    htoa_md5: Option<String>,
}

/// Streams all [`TimelineSegment`]s in disc-audio order, computing disc CTDB
/// CRC-32, per-track AccurateRip v1/v2 & CTDB checksums, per-track PCM MD5,
/// and (for single-file images with HTOA/pregap) the leading pregap PCM MD5.
fn evaluate_timeline(
    layout: &layout::Layout,
    plan: &TimelinePlan,
    known: Option<&Known>,
) -> io::Result<TimelineEval> {
    let audio_starts = layout.toc.starts.get(layout.leading_data..).unwrap_or(&[]);
    let track_count = audio_starts.len();
    let first_start = audio_starts.first().copied().unwrap_or(0);
    let total_audio_samples =
        (layout.toc.lead_out.saturating_sub(first_start) as usize) * SECTOR_SAMPLES;
    let covered = ctdb::covered(total_audio_samples);

    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(track_count);
    for idx in 0..track_count {
        let s = audio_starts
            .get(idx)
            .copied()
            .unwrap_or(0)
            .saturating_sub(first_start) as usize
            * SECTOR_SAMPLES;
        let e = audio_starts
            .get(idx + 1)
            .copied()
            .unwrap_or(layout.toc.lead_out)
            .saturating_sub(first_start) as usize
            * SECTOR_SAMPLES;
        ranges.push((s, e));
    }

    let mut disc_crc = crc32fast::Hasher::new();
    let mut ar_summers: Vec<accuraterip::Summing> = ranges
        .iter()
        .enumerate()
        .map(|(idx, &(s, e))| {
            accuraterip::Summing::new(
                e.saturating_sub(s),
                Place {
                    first: idx == 0,
                    last: idx + 1 == track_count,
                },
            )
        })
        .collect();
    let mut ctdb_hashers: Vec<crc32fast::Hasher> =
        (0..track_count).map(|_| crc32fast::Hasher::new()).collect();
    let mut md5_hashers: Vec<md5::Context> =
        (0..track_count).map(|_| md5::Context::new()).collect();
    let mut htoa_md5_ctx =
        (plan.single_file_idx.is_some() && plan.pregap_samples > 0).then(md5::Context::new);

    let mut u32_buf = Vec::new();
    for seg in &plan.segments {
        let seg_file_end = seg.file_start_sample + seg.sample_count;
        let mut file_cursor = 0_usize;
        decode_audio_stream(&seg.file_path, seg.format, |pcm| {
            let chunk_frames = pcm.len() / 4;
            let chunk_end = file_cursor + chunk_frames;
            if let Some(ctx) = htoa_md5_ctx.as_mut() {
                let pre_e = chunk_end.min(plan.pregap_samples);
                if file_cursor < pre_e {
                    let byte_end = (pre_e - file_cursor) * 4;
                    if let Some(slice) = pcm.get(..byte_end) {
                        ctx.consume(slice);
                    }
                }
            }
            let ov_file_s = file_cursor.max(seg.file_start_sample);
            let ov_file_e = chunk_end.min(seg_file_end);
            if ov_file_s < ov_file_e {
                let rel_in_chunk = ov_file_s - file_cursor;
                let timeline_s = seg.timeline_start_sample + (ov_file_s - seg.file_start_sample);
                let timeline_e = timeline_s + (ov_file_e - ov_file_s);

                // Update disc CTDB CRC over the covered window.
                let dc_s = timeline_s.max(covered.start);
                let dc_e = timeline_e.min(covered.end);
                if dc_s < dc_e {
                    let b_s = (rel_in_chunk + (dc_s - timeline_s)) * 4;
                    let b_e = (rel_in_chunk + (dc_e - timeline_s)) * 4;
                    if let Some(slice) = pcm.get(b_s..b_e) {
                        disc_crc.update(slice);
                    }
                }

                // Update every intersecting track's AR, CTDB, and PCM MD5.
                for (idx, &(t_s, t_e)) in ranges.iter().enumerate() {
                    let ov_s = timeline_s.max(t_s);
                    let ov_e = timeline_e.min(t_e);
                    if ov_s >= ov_e {
                        continue;
                    }
                    let b_s = (rel_in_chunk + (ov_s - timeline_s)) * 4;
                    let b_e = (rel_in_chunk + (ov_e - timeline_s)) * 4;
                    if let Some(slice) = pcm.get(b_s..b_e) {
                        u32_buf.clear();
                        for frame in slice.as_chunks::<4>().0 {
                            u32_buf.push(u32::from_le_bytes(*frame));
                        }
                        if let Some(summer) = ar_summers.get_mut(idx) {
                            summer.feed(&u32_buf);
                        }
                        if let Some(md5_ctx) = md5_hashers.get_mut(idx) {
                            md5_ctx.consume(slice);
                        }
                    }
                    let ct_s = ov_s.max(covered.start);
                    let ct_e = ov_e.min(covered.end);
                    if ct_s < ct_e {
                        let cb_s = (rel_in_chunk + (ct_s - timeline_s)) * 4;
                        let cb_e = (rel_in_chunk + (ct_e - timeline_s)) * 4;
                        if let Some(slice) = pcm.get(cb_s..cb_e)
                            && let Some(hasher) = ctdb_hashers.get_mut(idx)
                        {
                            hasher.update(slice);
                        }
                    }
                }
            }
            file_cursor = chunk_end;
        })?;
        if file_cursor < seg_file_end {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("{} decoded fewer samples than expected", seg.file_name),
            ));
        }
    }

    let mut checks = Vec::with_capacity(track_count);
    let mut track_md5s = Vec::with_capacity(track_count);
    for (idx, ((summer, hasher), md5_ctx)) in ar_summers
        .into_iter()
        .zip(ctdb_hashers)
        .zip(md5_hashers)
        .enumerate()
    {
        let track_number = (layout.leading_data + idx + 1) as u8;
        let file_name = plan.track_file_names.get(idx).cloned().unwrap_or_default();
        checks.push(build_track_check(
            track_number,
            file_name,
            summer.sums(),
            hasher.finalize(),
            idx,
            known,
        ));
        track_md5s.push(hex_bytes(&md5_ctx.finalize().0));
    }
    let htoa_md5 = htoa_md5_ctx.map(|ctx| hex_bytes(&ctx.finalize().0));
    Ok(TimelineEval {
        disc_crc: disc_crc.finalize(),
        checks,
        track_md5s,
        htoa_md5,
    })
}

fn build_track_check(
    track_number: u8,
    file_name: String,
    sums: Sums,
    ctdb_crc32: u32,
    track_index: usize,
    known: Option<&Known>,
) -> TrackCheck {
    let accuraterip_match =
        known.and_then(|k| accuraterip::find(sums, track_index, 0, &k.pressings));
    let ctdb_confidence =
        known.map_or(0, |k| ctdb::confidence(&k.entries, track_index, ctdb_crc32));
    TrackCheck {
        track_number,
        file_name,
        accuraterip_v1: sums.v1,
        accuraterip_v2: sums.v2,
        accuraterip_match,
        ctdb_crc32,
        ctdb_confidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accuraterip::{Entry as ArEntry, Pressing};
    use crate::album::{Album, Credit, Song};
    use crate::cue::GapMode;
    use crate::drive::{Drive, Extras};
    use crate::extract::{Event, Options, Watch, bytes, rip};
    use crate::sim::SimDrive;
    use crate::write::{About, WriteOptions, write_with_options};

    struct Quiet;
    impl Watch for Quiet {
        fn on(&mut self, _event: Event<'_>) -> bool {
            true
        }
    }

    fn synth_audio(sectors: u32) -> Vec<u32> {
        (0..sectors * SECTOR_SAMPLES as u32)
            .map(|n| n.wrapping_mul(0x9E37_79B1) & 0x0FFF_0FFF)
            .collect()
    }

    fn known_for(audio: &[u32], audio_starts: &[u32], lead_out: u32) -> Known {
        let n = audio_starts.len();
        let first_start = audio_starts[0] as usize * SECTOR_SAMPLES;
        let total_audio = (lead_out as usize * SECTOR_SAMPLES) - first_start;
        let covered_rel = ctdb::covered(total_audio);
        let cov_start = first_start + covered_rel.start;
        let cov_end = first_start + covered_rel.end;
        let mut ar_tracks = Vec::new();
        let mut ctdb_tracks = Vec::new();
        let mut disc_crc = crc32fast::Hasher::new();

        for i in 0..n {
            let s = audio_starts[i] as usize * SECTOR_SAMPLES;
            let e = *audio_starts.get(i + 1).unwrap_or(&lead_out) as usize * SECTOR_SAMPLES;
            let slice = &audio[s..e];
            let mut sum = accuraterip::Summing::new(
                slice.len(),
                Place {
                    first: i == 0,
                    last: i + 1 == n,
                },
            );
            sum.feed(slice);
            ar_tracks.push(ArEntry {
                confidence: 12,
                sum: sum.sums().v2,
                probe: 1,
            });
            let cs = s.max(cov_start);
            let ce = e.min(cov_end);
            let tc = if cs < ce {
                let raw = bytes(&audio[cs..ce]);
                disc_crc.update(&raw);
                crc32fast::hash(&raw)
            } else {
                0
            };
            ctdb_tracks.push(tc);
        }
        Known {
            pressings: vec![Pressing { tracks: ar_tracks }],
            entries: vec![ctdb::Entry {
                id: "ctdb-1".to_owned(),
                confidence: 20,
                disc: disc_crc.finalize(),
                tracks: ctdb_tracks,
                checks: 16,
                parity: None,
            }],
        }
    }

    fn test_album() -> Album {
        let artist = Credit::single("Orla Finch");
        Album {
            title: "Tides".to_owned(),
            artist: artist.clone(),
            disc: 1,
            discs: 1,
            songs: ["One", "Two", "Three"]
                .into_iter()
                .map(|t| Song {
                    title: t.to_owned(),
                    artist: artist.clone(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn standard_disc() -> (DiscToc, Vec<u32>, Known) {
        let starts = [0_u32, 300, 700];
        let lead_out = 1200_u32;
        let entries: Vec<Entry> = (1_u8..)
            .zip(starts)
            .map(|(number, start)| Entry {
                number,
                start,
                data: false,
                pre_emphasis: false,
            })
            .collect();
        let toc = DiscToc::checked(entries, lead_out).unwrap();
        let audio = synth_audio(lead_out);
        let known = known_for(&audio, &starts, lead_out);
        (toc, audio, known)
    }

    fn rip_disc(
        toc: &DiscToc,
        audio: Vec<u32>,
        known: &Known,
    ) -> (crate::extract::Rip, crate::drive::Model) {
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
            toc,
            Options {
                cache: 0,
                ..Options::default()
            },
            known,
            &mut |_| None,
            &mut Quiet,
        )
        .unwrap();
        (ripped, drive.model().clone())
    }

    #[test]
    fn physical_ids_round_trip_through_log_or_cue() {
        for (name, data) in [("audio", 0), ("mixed", 1), ("enhanced", 3)] {
            let starts = if data == 3 {
                [0, 300, 700 + 11_400]
            } else {
                [0, 300, 700]
            };
            let entries = (1..)
                .zip(starts)
                .map(|(number, start)| Entry {
                    number,
                    start,
                    data: number == data,
                    pre_emphasis: false,
                })
                .collect();
            let mut toc = DiscToc::checked(entries, if data == 3 { 13_000 } else { 1200 }).unwrap();
            toc.audio_end = (data == 3).then_some(700);
            let audio = synth_audio(toc.audio_end.unwrap_or(toc.lead_out));
            let (mut ripped, model) = rip_disc(&toc, audio, &Known::default());
            let about = About {
                album: None,
                drive: &model,
                cover: None,
                when: "2026-12-26",
            };
            for write_log in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let opts = WriteOptions {
                    write_log,
                    write_cue: !write_log,
                    output_format: OutputFormat::Wav,
                    ..WriteOptions::default()
                };
                let out = write_with_options(&mut ripped, &about, dir.path(), &opts).unwrap();
                let got = reconstruct_toc(&out.folder)
                    .unwrap_or_else(|| panic!("no TOC for {name}, log={write_log}"));
                assert_eq!(got.accurate_rip(), toc.accurate_rip(), "{name}");
                assert_eq!(got.ctdb_id(), toc.ctdb_id(), "{name}");
                assert_eq!(got.musicbrainz(), toc.musicbrainz(), "{name}");
                assert_eq!(got, toc, "{name}");
            }
        }
    }

    #[test]
    fn clean_directory_passes_and_tampered_log_or_flac_fails() {
        let (toc, audio, known) = standard_disc();
        let (mut ripped, model) = rip_disc(&toc, audio, &known);
        let album = test_album();
        let dir = tempfile::tempdir().unwrap();
        let about = About {
            album: Some(&album),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let out = write_with_options(
            &mut ripped,
            &about,
            &dir.path().join("lib"),
            &WriteOptions::default(),
        )
        .unwrap();

        // Clean directory passes every check including AR & CTDB!
        let report = verify_directory(&out.folder, Some(&known)).unwrap();
        assert!(report.ok, "{report:?}");
        assert_eq!(report.database_status, DatabaseVerificationStatus::Verified);
        assert!(report.missing_tracks.is_empty());
        assert!(report.oversized_logs.is_empty());
        assert!(report.decode_errors.is_empty());
        assert_eq!(report.logs.len(), 1);
        assert_eq!(report.logs[0].integrity, LogIntegrity::Valid);
        assert_eq!(report.files.len(), 3);
        assert!(
            report
                .files
                .iter()
                .all(|f| f.md5_checked && f.md5_ok && f.ok)
        );
        let layout = report.layout.as_ref().unwrap();
        assert!(!layout.provisional);
        assert_eq!(layout.disc_id, toc.musicbrainz().unwrap());
        assert_eq!(report.track_checks.len(), 3);
        assert!(
            report
                .track_checks
                .iter()
                .all(|t| t.accuraterip_match.is_some() && t.ctdb_confidence == 20)
        );
        assert_eq!(report.disc_ctdb_confidence, 20);

        // Tamper with the `.log` file -> fails with LogIntegrity::Invalid.
        let log_path = out.folder.join("Tides.log");
        let orig_log = fs::read_to_string(&log_path).unwrap();
        fs::write(&log_path, orig_log.replace("Tides", "TideX")).unwrap();
        let tampered_log = verify_directory(&out.folder, Some(&known)).unwrap();
        assert!(!tampered_log.ok);
        assert_eq!(tampered_log.logs[0].integrity, LogIntegrity::Invalid);
        fs::write(&log_path, orig_log).unwrap();

        // Tamper with a FLAC audio byte -> fails MD5 / decode check.
        let flac_path = out.folder.join(&out.track_reports[0].file_name);
        let mut raw = fs::read(&flac_path).unwrap();
        let mid = raw.len() / 2;
        raw[mid] ^= 0xFF;
        fs::write(&flac_path, raw).unwrap();
        let tampered_flac = verify_directory(&out.folder, Some(&known)).unwrap();
        assert!(!tampered_flac.ok);
        assert!(!tampered_flac.files[0].md5_ok);
        assert!(!tampered_flac.files[0].ok);
    }

    #[test]
    fn missing_track_database_mismatch_and_oversized_log_fail_ok() {
        let (toc, audio, known) = standard_disc();
        let (mut ripped, model) = rip_disc(&toc, audio, &known);
        let album = test_album();
        let dir = tempfile::tempdir().unwrap();
        let about = About {
            album: Some(&album),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let out = write_with_options(
            &mut ripped,
            &about,
            &dir.path().join("lib"),
            &WriteOptions::default(),
        )
        .unwrap();

        // 1. Mismatching `known` -> DatabaseVerificationStatus::Mismatch and ok == false!
        let mut wrong_known = known.clone();
        wrong_known.pressings[0].tracks[1].sum ^= 0xDEAD_BEEF;
        wrong_known.entries[0].tracks[1] ^= 0xDEAD_BEEF;
        wrong_known.entries[0].disc ^= 0xDEAD_BEEF;
        let mismatched = verify_directory(&out.folder, Some(&wrong_known)).unwrap();
        assert_eq!(
            mismatched.database_status,
            DatabaseVerificationStatus::Mismatch
        );
        assert!(!mismatched.ok, "{mismatched:?}");

        // 2. Oversized `.log` (> SIDECAR_MAX_BYTES) -> recorded in oversized_logs and ok == false!
        let huge_log = out.folder.join("huge.log");
        fs::write(&huge_log, vec![b'A'; (SIDECAR_MAX_BYTES + 64) as usize]).unwrap();
        let oversized = verify_directory(&out.folder, Some(&known)).unwrap();
        assert_eq!(oversized.oversized_logs, vec!["huge.log".to_owned()]);
        assert!(!oversized.ok, "{oversized:?}");
        fs::remove_file(&huge_log).unwrap();

        // 3. Deleting Track 2 -> missing_tracks == [2], IncompleteLayout, and ok == false!
        let track2_path = out.folder.join(&out.track_reports[1].file_name);
        fs::remove_file(&track2_path).unwrap();
        let missing = verify_directory(&out.folder, Some(&known)).unwrap();
        assert_eq!(missing.missing_tracks, vec![2]);
        assert_eq!(
            missing.database_status,
            DatabaseVerificationStatus::IncompleteLayout
        );
        assert!(!missing.ok, "{missing:?}");
    }

    #[test]
    fn all_supported_layouts_verify_ar_ctdb_and_leave_out_reports_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let (toc, audio, known) = standard_disc();
        let (mut ripped, model) = rip_disc(&toc, audio, &known);
        let album = test_album();
        let about = About {
            album: Some(&album),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };

        // Append, Prepend, and SingleFile (standard) ALL pass AR + CTDB with Verified + ok == true!
        for mode in [GapMode::Append, GapMode::Prepend, GapMode::SingleFile] {
            let opts = WriteOptions {
                gap_mode: mode,
                ..WriteOptions::default()
            };
            let out = write_with_options(
                &mut ripped,
                &about,
                &dir.path().join(format!("std-{mode:?}")),
                &opts,
            )
            .unwrap();
            let report = verify_directory(&out.folder, Some(&known)).unwrap();
            assert!(report.ok, "mode {mode:?} failed: {report:?}");
            assert_eq!(
                report.database_status,
                DatabaseVerificationStatus::Verified,
                "mode {mode:?}: {report:?}"
            );
            assert_eq!(report.track_checks.len(), 3, "mode {mode:?}");
            assert!(
                report
                    .track_checks
                    .iter()
                    .all(|t| t.accuraterip_match.is_some() && t.ctdb_confidence == 20),
                "mode {mode:?}: {:?}",
                report.track_checks
            );
            assert_eq!(report.disc_ctdb_confidence, 20, "mode {mode:?}");
        }

        // LeaveOut MUST report DatabaseVerificationStatus::IncompleteLayout (never Verified).
        let leave_out = write_with_options(
            &mut ripped,
            &about,
            &dir.path().join("leave-out"),
            &WriteOptions {
                gap_mode: GapMode::LeaveOut,
                ..WriteOptions::default()
            },
        )
        .unwrap();
        let leave_report = verify_directory(&leave_out.folder, Some(&known)).unwrap();
        assert_eq!(
            leave_report.database_status,
            DatabaseVerificationStatus::IncompleteLayout
        );
        assert!(leave_report.track_checks.is_empty());

        // SingleFile with silent initial pregap (200 zeroed sectors before Track 1).
        let sp_starts = [200_u32, 500, 900];
        let sp_lead_out = 1200_u32;
        let sp_entries: Vec<Entry> = (1_u8..)
            .zip(sp_starts)
            .map(|(number, start)| Entry {
                number,
                start,
                data: false,
                pre_emphasis: false,
            })
            .collect();
        let sp_toc = DiscToc::checked(sp_entries, sp_lead_out).unwrap();
        let mut sp_audio = synth_audio(sp_lead_out);
        for sample in sp_audio.iter_mut().take(200 * SECTOR_SAMPLES) {
            *sample = 0;
        }
        let sp_known = known_for(&sp_audio, &sp_starts, sp_lead_out);
        let (mut sp_rip, sp_model) = rip_disc(&sp_toc, sp_audio, &sp_known);
        assert!(sp_rip.hidden.is_none());
        let sp_about = About {
            album: None,
            cover: None,
            drive: &sp_model,
            when: "2026-12-26 04:00 +00:00",
        };
        let sp_out = write_with_options(
            &mut sp_rip,
            &sp_about,
            &dir.path().join("silent-pregap-sf"),
            &WriteOptions {
                gap_mode: GapMode::SingleFile,
                ..WriteOptions::default()
            },
        )
        .unwrap();
        let sp_report = verify_directory(&sp_out.folder, Some(&sp_known)).unwrap();
        assert!(sp_report.ok, "{sp_report:?}");
        assert_eq!(
            sp_report.database_status,
            DatabaseVerificationStatus::Verified
        );
        assert!(sp_report.layout.as_ref().unwrap().whole_file);
        assert_eq!(sp_report.track_checks.len(), 3);
        assert!(
            sp_report
                .track_checks
                .iter()
                .all(|t| t.accuraterip_match.is_some() && t.ctdb_confidence == 20)
        );
        assert_eq!(sp_report.disc_ctdb_confidence, 20);

        // SingleFile Mixed-Mode (Track 1 data 0..300, Track 2 audio 300..700, Track 3 700..1200).
        let mm_entries = vec![
            Entry {
                number: 1,
                start: 0,
                data: true,
                pre_emphasis: false,
            },
            Entry {
                number: 2,
                start: 300,
                data: false,
                pre_emphasis: false,
            },
            Entry {
                number: 3,
                start: 700,
                data: false,
                pre_emphasis: false,
            },
        ];
        let mm_toc = DiscToc::checked(mm_entries, 1200).unwrap();
        let mm_audio = synth_audio(1200);
        let mm_known = known_for(&mm_audio, &[300, 700], 1200);
        let (mut mm_rip, mm_model) = rip_disc(&mm_toc, mm_audio, &mm_known);
        let mm_about = About {
            album: None,
            cover: None,
            drive: &mm_model,
            when: "2026-12-26 04:00 +00:00",
        };
        let mm_out = write_with_options(
            &mut mm_rip,
            &mm_about,
            &dir.path().join("mixed-mode-sf"),
            &WriteOptions {
                output_format: OutputFormat::Wav,
                gap_mode: GapMode::SingleFile,
                ..WriteOptions::default()
            },
        )
        .unwrap();
        let mm_report = verify_directory(&mm_out.folder, Some(&mm_known)).unwrap();
        assert!(mm_report.ok, "{mm_report:?}");
        assert_eq!(
            mm_report.database_status,
            DatabaseVerificationStatus::Verified
        );
        assert!(mm_report.layout.as_ref().unwrap().whole_file);
        assert_eq!(mm_report.track_checks.len(), 2);
        assert_eq!(mm_report.track_checks[0].track_number, 2);
        assert_eq!(mm_report.track_checks[1].track_number, 3);
        assert!(
            mm_report
                .track_checks
                .iter()
                .all(|t| t.accuraterip_match.is_some() && t.ctdb_confidence == 20)
        );
        assert_eq!(mm_report.disc_ctdb_confidence, 20);
    }

    fn make_wav(
        audio_format: u16,
        channels: u16,
        sample_rate: u32,
        bits_per_sample: u16,
        pcm: &[u8],
    ) -> Vec<u8> {
        let block_align = channels * (bits_per_sample / 8);
        let byte_rate = sample_rate * u32::from(block_align);
        let data_len = pcm.len() as u32;
        let riff_len = 36 + data_len;
        let mut out = Vec::with_capacity(44 + pcm.len());
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_len.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&audio_format.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend_from_slice(pcm);
        out
    }

    #[test]
    fn strict_wav_validation_and_log_pcm_md5_catch_corrupt_and_tampered_wavs() {
        let dir = tempfile::tempdir().unwrap();

        // 1. 44-byte empty WAV -> rejected.
        let empty_dir = dir.path().join("empty");
        fs::create_dir_all(&empty_dir).unwrap();
        fs::write(
            empty_dir.join("01 Empty.wav"),
            make_wav(1, 2, 44_100, 16, &[]),
        )
        .unwrap();
        let rep = verify_directory(&empty_dir, None).unwrap();
        assert!(!rep.ok);
        assert!(!rep.decode_errors.is_empty());

        // 2. Mono, 48 kHz, and IEEE-float (non-PCM) WAVs -> all rejected.
        let sample = vec![0x11_u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        for (name, bytes) in [
            ("mono", make_wav(1, 1, 44_100, 16, &sample)),
            ("48khz", make_wav(1, 2, 48_000, 16, &sample)),
            ("float", make_wav(3, 2, 44_100, 16, &sample)),
        ] {
            let sub = dir.path().join(name);
            fs::create_dir_all(&sub).unwrap();
            fs::write(sub.join("01 Bad.wav"), bytes).unwrap();
            let rep = verify_directory(&sub, None).unwrap();
            assert!(!rep.ok, "expected {name} WAV to fail: {rep:?}");
            assert!(!rep.decode_errors.is_empty(), "{name}");
        }

        // 3. Length-preserving PCM edit in a valid WAV rip is caught via `.log` PCM MD5
        //    even when `known` is `None`!
        let (toc, audio, known) = standard_disc();
        let (mut ripped, model) = rip_disc(&toc, audio, &known);
        let album = test_album();
        let about = About {
            album: Some(&album),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let wav_out = write_with_options(
            &mut ripped,
            &about,
            &dir.path().join("wav-rip"),
            &WriteOptions {
                output_format: OutputFormat::Wav,
                ..WriteOptions::default()
            },
        )
        .unwrap();

        let clean = verify_directory(&wav_out.folder, None).unwrap();
        assert!(clean.ok, "{clean:?}");
        assert!(clean.files.iter().all(|f| f.md5_checked && f.md5_ok));

        // Flip one PCM byte inside Track 1's WAV payload (keeping exact file length).
        let wav_path = wav_out.folder.join(&wav_out.track_reports[0].file_name);
        let mut raw = fs::read(&wav_path).unwrap();
        raw[100] ^= 0x01;
        fs::write(&wav_path, raw).unwrap();

        let tampered = verify_directory(&wav_out.folder, None).unwrap();
        assert!(!tampered.ok, "{tampered:?}");
        assert!(tampered.files[0].md5_checked);
        assert!(!tampered.files[0].md5_ok);
        assert!(!tampered.files[0].ok);
    }

    #[test]
    fn single_database_mismatch_htoa_wav_tamper_and_duplicate_logs_are_caught() {
        let dir = tempfile::tempdir().unwrap();
        let (toc, audio, known) = standard_disc();
        let (mut ripped, model) = rip_disc(&toc, audio.clone(), &known);
        let album = test_album();
        let about = About {
            album: Some(&album),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let flac_out = write_with_options(
            &mut ripped,
            &about,
            &dir.path().join("ctdb-mismatch"),
            &WriteOptions::default(),
        )
        .unwrap();

        // 1. AccurateRip matches, ONLY CTDB mismatches -> Mismatch and !ok.
        let mut bad_ctdb_only = known.clone();
        for entry in &mut bad_ctdb_only.entries {
            entry.disc ^= 0x1111_2222;
            for sum in &mut entry.tracks {
                *sum ^= 0x3333_4444;
            }
        }
        let rep = verify_directory(&flac_out.folder, Some(&bad_ctdb_only)).unwrap();
        assert_eq!(rep.database_status, DatabaseVerificationStatus::Mismatch);
        assert!(!rep.ok);

        // 2. Identical duplicate `.log` still catches multi-file WAV tamper;
        //    conflicting `.log` fails `ok`.
        let wav_out = write_with_options(
            &mut ripped,
            &about,
            &dir.path().join("dup-log-wav"),
            &WriteOptions {
                output_format: OutputFormat::Wav,
                ..WriteOptions::default()
            },
        )
        .unwrap();
        let orig_log = fs::read_dir(&wav_out.folder)
            .unwrap()
            .filter_map(Result::ok)
            .find(|e| e.file_name().to_string_lossy().ends_with(".log"))
            .unwrap()
            .path();
        let dup_log = wav_out.folder.join("copy.log");
        fs::copy(&orig_log, &dup_log).unwrap();

        let wav_path = wav_out.folder.join(&wav_out.track_reports[0].file_name);
        let mut raw = fs::read(&wav_path).unwrap();
        let saved_byte = raw[100];
        raw[100] ^= 0x01;
        fs::write(&wav_path, &raw).unwrap();
        let rep = verify_directory(&wav_out.folder, None).unwrap();
        assert!(!rep.ok, "duplicate log must not disable WAV MD5 check");
        assert!(rep.files[0].md5_checked);
        assert!(!rep.files[0].md5_ok);

        // Restore WAV and write a second valid-checksum log with a conflicting
        // MD5 for Track 1 -> conflicting logs must fail `ok`.
        raw[100] = saved_byte;
        fs::write(&wav_path, &raw).unwrap();
        let conflict_dir = dir.path().join("conflict-log-wav");
        fs::create_dir_all(&conflict_dir).unwrap();
        let conflict_wav_out = write_with_options(
            &mut ripped,
            &about,
            &conflict_dir,
            &WriteOptions {
                output_format: OutputFormat::Wav,
                ..WriteOptions::default()
            },
        )
        .unwrap();
        let log_text = fs::read_to_string(&orig_log).unwrap();
        let orig_md5 = &wav_out.track_reports[0].pcm_md5;
        let fake_md5 = "00000000000000000000000000000000";
        let body_no_footer = log_text
            .rsplit_once("\n==== Log checksum ")
            .unwrap()
            .0
            .replacen(orig_md5, fake_md5, 1);
        let digest = blake3::hash(format!("{body_no_footer}\n").as_bytes())
            .to_hex()
            .to_string();
        fs::write(
            conflict_wav_out.folder.join("conflict.log"),
            format!("{body_no_footer}\n==== Log checksum {digest} ====\n"),
        )
        .unwrap();
        let conflict_rep = verify_directory(&conflict_wav_out.folder, None).unwrap();
        assert!(!conflict_rep.ok, "conflicting logs must fail ok");
        assert!(
            conflict_rep
                .decode_errors
                .iter()
                .any(|e| e.contains("conflicting log PCM MD5"))
        );

        // 3. Single-file HTOA WAV: flipping a byte in HTOA before Track 1 is caught.
        let htoa_toc = DiscToc::checked(
            vec![
                Entry {
                    number: 1,
                    start: 150,
                    data: false,
                    pre_emphasis: false,
                },
                Entry {
                    number: 2,
                    start: 500,
                    data: false,
                    pre_emphasis: false,
                },
            ],
            900,
        )
        .unwrap();
        let htoa_audio: Vec<u32> = (0..900 * SECTOR_SAMPLES as u32)
            .map(|n| n.wrapping_mul(0x9E37_79B1) ^ 0x1357_2468)
            .collect();
        let (mut htoa_rip, htoa_model) = rip_disc(&htoa_toc, htoa_audio, &Known::default());
        assert!(htoa_rip.htoa.is_some());
        let htoa_about = About {
            album: Some(&album),
            cover: None,
            drive: &htoa_model,
            when: "2026-12-26 04:00 +00:00",
        };
        let sf_wav = write_with_options(
            &mut htoa_rip,
            &htoa_about,
            &dir.path().join("sf-htoa-wav"),
            &WriteOptions {
                output_format: OutputFormat::Wav,
                gap_mode: GapMode::SingleFile,
                ..WriteOptions::default()
            },
        )
        .unwrap();
        let clean_sf = verify_directory(&sf_wav.folder, None).unwrap();
        assert!(clean_sf.ok, "{clean_sf:?}");
        assert!(clean_sf.files[0].md5_checked && clean_sf.files[0].md5_ok);

        // Flip a PCM byte in HTOA (sector 10, well before Track 1 at sector 150).
        let sf_path = sf_wav.folder.join(&sf_wav.track_reports[0].file_name);
        let mut sf_raw = fs::read(&sf_path).unwrap();
        sf_raw[44 + 10 * crate::toc::SECTOR_BYTES + 8] ^= 0xFF;
        fs::write(&sf_path, sf_raw).unwrap();
        let tampered_sf = verify_directory(&sf_wav.folder, None).unwrap();
        assert!(!tampered_sf.ok, "{tampered_sf:?}");
        assert!(tampered_sf.files[0].md5_checked);
        assert!(!tampered_sf.files[0].md5_ok);
    }
}
