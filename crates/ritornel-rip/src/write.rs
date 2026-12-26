//! Writing a rip out: FLAC or WAV files with tags, ReplayGain, HDCD detection,
//! cover art, forensic rip log, and multi-mode CUE sheet.
//!
//! Files are staged inside an ownership-marked `.ritornel-stage-<rip-id>-<nonce>/`
//! folder with `.ritornel-stage.json` and published via an exclusive
//! no-replace rename so scans never see partial albums and existing albums are
//! never overwritten.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flac_codec::byteorder::LittleEndian;
use flac_codec::encode::{FlacByteWriter, Options as FlacOptions};
use flac_codec::metadata::{Cuesheet, Picture, PictureType};
use serde::{Deserialize, Serialize};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as Symphonia;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;

use crate::album::{Album, Credit, MetadataSource};
use crate::calibrate::{AccurateStreamResult, CacheProfile};
use crate::cue::{self, CueOptions, GapMode};
use crate::deemphasis::DeemphasisFilter;
use crate::drive::Model;
use crate::extract::{Rip, bytes};
use crate::hdcd::{HdcdDetector, HdcdInfo};
use crate::log::{self, LogContext, LookupSummary, TrackLogExtra};
use crate::lookup::Cover;
use crate::replaygain::{self, AlbumAnalyzer, AlbumGain, TrackAnalyzer, TrackGain};
use crate::toc::SECTOR_SAMPLES;

/// Stage ownership marker filename matching the server workspace store schema.
pub const STAGE_MARKER_FILE: &str = ".ritornel-stage.json";
/// Current schema version of [`StageMarker`].
pub const STAGE_SCHEMA_VERSION: u32 = 1;
/// Prefix for ownership-marked staging directories inside a library root.
pub const STAGE_DIR_PREFIX: &str = ".ritornel-stage-";
/// Maximum cover image size embedded inside a FLAC `PICTURE` metadata block
/// (safely below the 24-bit 16,777,215-byte block payload limit).
pub const MAX_FLAC_PICTURE_BYTES: usize = 16_000_000;

/// Sectors read per streaming analysis chunk (~2.3 MiB of raw PCM).
const STREAM_CHUNK_SECTORS: u32 = 1024;
/// Maximum sectors held in memory at once while encoding files in parallel.
const AT_ONCE: u32 = 45_000;

/// Default non-empty `library_id` written to `.ritornel-stage.json` for
/// standalone (non-server) writes where no external library ID is configured.
const STANDALONE_LIBRARY_ID: &str = "standalone";

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Everything a rip's folder is made from.
#[derive(Debug)]
pub struct About<'a> {
    pub album: Option<&'a Album>,
    pub cover: Option<&'a Cover>,
    pub drive: &'a Model,
    /// The date and time of the rip, as the log prints it.
    pub when: &'a str,
}

/// Encoded output audio format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OutputFormat {
    #[default]
    Flac,
    Wav,
}

impl OutputFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Wav => "wav",
        }
    }
}

/// FLAC encoder compression preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FlacCompression {
    Fast,
    Standard,
    #[default]
    Best,
}

impl FlacCompression {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Fast => "Fast",
            Self::Standard => "Standard",
            Self::Best => "Best",
        }
    }

    fn into_options(self) -> FlacOptions {
        match self {
            Self::Fast => FlacOptions::fast(),
            Self::Standard => FlacOptions::default(),
            Self::Best => FlacOptions::best(),
        }
    }
}

/// Track filename template preset or custom pattern.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum NamingTemplate {
    /// `{track:02} {title}` for standard albums, automatically switching to
    /// `{track:02} {track_artist} - {title}` for compilations / various artists.
    #[default]
    Auto,
    /// Always `{track:02} {title}`.
    Standard,
    /// Always `{track:02} {track_artist} - {title}`.
    Compilation,
    /// Custom pattern supporting `{artist}`, `{album}`, `{year}`, `{disc}`,
    /// `{track}`, `{track:02}`, `{title}`, `{track_artist}`.
    Custom(String),
}

/// Optional drive capability details recorded in the forensic rip log.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DriveLogInfo {
    pub physical_id: Option<String>,
    pub accurate_stream: Option<AccurateStreamResult>,
    pub cache_profile: Option<CacheProfile>,
    pub silent_c2_disagreements: u32,
}

/// Full configuration for encoding, tagging, and publishing a rip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteOptions {
    pub output_format: OutputFormat,
    pub flac_compression: FlacCompression,
    pub flac_padding_bytes: u32,
    pub gap_mode: GapMode,
    pub write_cue: bool,
    pub write_log: bool,
    pub compute_replaygain: bool,
    pub deemphasize: bool,
    pub naming: NamingTemplate,
    pub rip_id: Option<String>,
    pub library_id: Option<String>,
    pub lookup_summary: LookupSummary,
    pub offset_source: Option<String>,
    pub drive_caps_summary: Option<DriveLogInfo>,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            output_format: OutputFormat::Flac,
            flac_compression: FlacCompression::Best,
            flac_padding_bytes: 8192,
            gap_mode: GapMode::Append,
            write_cue: true,
            write_log: true,
            compute_replaygain: true,
            deemphasize: false,
            naming: NamingTemplate::Auto,
            rip_id: None,
            library_id: None,
            lookup_summary: LookupSummary::default(),
            offset_source: None,
            drive_caps_summary: None,
        }
    }
}

/// Ownership marker persisted inside `.ritornel-stage-<rip-id>-<nonce>/.ritornel-stage.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageMarker {
    pub schema_version: u32,
    pub rip_id: String,
    pub library_id: String,
    pub created_at: String,
}

/// One staged or published file with its exact size and integrity digests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrittenArtifact {
    pub rel_path: String,
    pub size: u64,
    pub blake3: String,
    pub pcm_md5: Option<String>,
}

/// Serializable summary of album-wide ReplayGain 2.0 analysis.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AlbumGainSummary {
    pub integrated_lufs: Option<f64>,
    pub gain_db: Option<f64>,
    pub sample_peak: f64,
    pub true_peak: f64,
}

impl From<AlbumGain> for AlbumGainSummary {
    fn from(gain: AlbumGain) -> Self {
        Self {
            integrated_lufs: gain.integrated_lufs,
            gain_db: gain.gain_db,
            sample_peak: gain.sample_peak,
            true_peak: gain.true_peak,
        }
    }
}

/// Per-track verification and analysis summary returned in [`WriteOutcome`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackWriteReport {
    pub track_number: u8,
    pub file_name: String,
    pub pcm_md5: String,
    pub pcm_crc32: u32,
    pub replaygain_db: Option<f64>,
    pub replaygain_peak: Option<f64>,
    pub hdcd: HdcdInfo,
    pub deemphasized: bool,
}

/// Complete output manifest produced by [`write_with_options`] / [`publish_staged_dir`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WriteOutcome {
    pub folder: PathBuf,
    pub artifacts: Vec<WrittenArtifact>,
    pub log_text: String,
    pub log_blake3: String,
    pub cue_text: String,
    pub album_replaygain: Option<AlbumGainSummary>,
    pub track_reports: Vec<TrackWriteReport>,
}

/// A fully encoded, verified, ownership-marked staging directory ready for
/// journaled atomic publication via [`publish_staged_dir`].
#[derive(Debug)]
pub struct StagedRip {
    stage: Stage,
    target_rel: PathBuf,
    outcome: WriteOutcome,
}

impl StagedRip {
    /// Path to the ownership-marked `.ritornel-stage-<rip-id>-<nonce>` directory.
    pub fn stage_dir(&self) -> &Path {
        self.stage.path()
    }

    /// Relative album destination path inside the target library.
    pub fn target_rel(&self) -> &Path {
        &self.target_rel
    }

    /// Staged artifacts and computed metadata (with `folder` pointing to the
    /// staging directory until [`publish_staged_dir`] completes).
    pub fn outcome(&self) -> &WriteOutcome {
        &self.outcome
    }

    /// Explicitly removes the staging directory without publishing it.
    pub fn abort(self) {
        drop(self);
    }

    /// Atomically publishes this staged rip to the exact `destination` path
    /// via [`publish_staged_dir`], returning the finalized [`WriteOutcome`].
    pub fn publish_to(mut self, destination: &Path) -> io::Result<WriteOutcome> {
        publish_staged_dir(self.stage.path(), destination)?;
        self.stage.disarm();
        self.outcome.folder = destination.to_path_buf();
        Ok(self.outcome)
    }

    /// Disarms automatic drop cleanup after an external caller has published
    /// [`Self::stage_dir`] directly via [`publish_staged_dir`].
    pub fn disarm(mut self) -> WriteOutcome {
        self.stage.disarm();
        self.outcome
    }
}

/// An ownership-marked staging folder that cleans itself up on drop unless
/// disarmed after publication via [`publish_staged_dir`].
#[derive(Debug)]
struct Stage(Option<PathBuf>);

impl Stage {
    fn create(library: &Path, rip_id: Option<&str>, library_id: Option<&str>) -> io::Result<Self> {
        let effective_library_id = match library_id {
            Some(id) => {
                if id.trim().is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "library_id for stage directory must not be empty",
                    ));
                }
                id.to_owned()
            }
            None => STANDALONE_LIBRARY_ID.to_owned(),
        };
        fs::create_dir_all(library)?;
        if let Some(id) = rip_id {
            validate_stage_id(id)?;
        }
        // A crash after removing the marker can leave an unowned directory.
        // Reserve a fresh name atomically even when retrying the same rip.
        let stamp = jiff::Timestamp::now().as_nanosecond().unsigned_abs();
        let (path, effective_rip_id) = loop {
            let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
            let suffix = format!("{stamp:x}{seq:016x}");
            let id = rip_id.map_or_else(|| format!("rip-{suffix}"), str::to_owned);
            let name = id.replace('_', "-");
            let path = library.join(format!("{STAGE_DIR_PREFIX}{name}-{suffix}"));
            match fs::create_dir(&path) {
                Ok(()) => break (path, id),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        let stage = Self(Some(path));
        let marker = StageMarker {
            schema_version: STAGE_SCHEMA_VERSION,
            rip_id: effective_rip_id,
            library_id: effective_library_id,
            created_at: jiff::Timestamp::now().to_string(),
        };
        let bytes = serde_json::to_vec(&marker).map_err(io::Error::other)?;
        write_file_synced(&stage.path().join(STAGE_MARKER_FILE), &bytes)?;
        sync_dir(stage.path())?;
        let _ = sync_dir(library);
        Ok(stage)
    }

    fn path(&self) -> &Path {
        self.0.as_deref().unwrap_or(Path::new(""))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn write_file_synced(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(data)?;
    file.sync_all()
}

fn sync_file(path: &Path) -> io::Result<()> {
    fs::OpenOptions::new().write(true).open(path)?.sync_all()
}

#[cfg(unix)]
fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn validate_stage_id(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid rip_id for stage directory",
        ));
    }
    Ok(())
}

/// Exclusive no-replace directory/file rename.
///
/// Uses `RENAME_NOREPLACE` / `RENAME_EXCL` via `rustix::fs::renameat_with` on
/// Unix, falling back to an existence check only on filesystems reporting
/// `EINVAL`/`ENOTSUP`/`ENOSYS`.
fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        use rustix::io::Errno;

        let unsupported = [Errno::INVAL, Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS];
        match renameat_with(CWD, src, CWD, dst, RenameFlags::NOREPLACE) {
            Ok(()) => Ok(()),
            Err(err) if unsupported.contains(&err) => match fs::symlink_metadata(dst) {
                Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
                Err(meta_err) if meta_err.kind() == io::ErrorKind::NotFound => fs::rename(src, dst),
                Err(meta_err) => Err(meta_err),
            },
            Err(err) => Err(io::Error::from(err)),
        }
    }
    #[cfg(not(unix))]
    {
        if dst.try_exists()? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        fs::rename(src, dst)
    }
}

/// The date and time now, as the log prints it.
pub fn now() -> String {
    jiff::ZonedDateTime::now()
        .strftime("%Y-%m-%d %H:%M %:z")
        .to_string()
}

/// Writes the rip under `library` with default options and returns the
/// published folder path.
pub fn write(rip: &mut Rip, about: &About<'_>, library: &Path) -> io::Result<PathBuf> {
    write_with_options(rip, about, library, &WriteOptions::default()).map(|o| o.folder)
}

/// Stages, verifies, and atomically publishes a rip under `library` with full
/// [`WriteOptions`], retrying `base`, `base (2)`, ... on collision, and
/// returning the complete [`WriteOutcome`].
pub fn write_with_options(
    rip: &mut Rip,
    about: &About<'_>,
    library: &Path,
    options: &WriteOptions,
) -> io::Result<WriteOutcome> {
    let mut staged = stage_to_dir(rip, about, library, options)?;
    let base = library.join(&staged.target_rel);
    for copy in 1_u32..10_000 {
        let candidate = candidate_destination(&base, copy);
        match publish_staged_dir(staged.stage.path(), &candidate) {
            Ok(()) => {
                staged.stage.disarm();
                staged.outcome.folder = candidate;
                return Ok(staged.outcome);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::other("no name is free for the album's folder"))
}

/// Encodes, tags, analyzes, and verifies every file into an ownership-marked
/// staging directory under `library` without publishing it yet.
pub fn stage_to_dir(
    rip: &mut Rip,
    about: &About<'_>,
    library: &Path,
    options: &WriteOptions,
) -> io::Result<StagedRip> {
    if rip.partial && options.gap_mode == GapMode::SingleFile {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "single-file disc image requires a complete disc rip",
        ));
    }
    if rip.partial && options.gap_mode == GapMode::Prepend {
        let first_audio = cue::first_audio_track_number(rip);
        let missing_prev = rip.tracks.iter().enumerate().any(|(at, track)| {
            if Some(track.entry.number) == first_audio {
                false
            } else {
                at.checked_sub(1)
                    .and_then(|i| rip.tracks.get(i))
                    .is_none_or(|prev| prev.end != track.entry.start)
            }
        });
        if missing_prev {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prepend gap mode requires the immediately preceding track to be ripped",
            ));
        }
    }

    let target_rel = folder(rip, about.album);
    let stage = Stage::create(
        library,
        options.rip_id.as_deref(),
        options.library_id.as_deref(),
    )?;

    let mut artifacts = Vec::new();
    let mut picture: Option<Picture> = None;
    let mut cover_note: Option<String> = None;

    if let Some(cover) = about.cover {
        let (_, ext, parsed) = validate_cover(cover)?;
        let cover_name = format!("cover.{ext}");
        let cover_path = stage.path().join(&cover_name);
        write_file_synced(&cover_path, &cover.bytes)?;
        artifacts.push(artifact_of_file(&cover_path, cover_name.clone(), None)?);
        if cover.bytes.len() <= MAX_FLAC_PICTURE_BYTES {
            picture = Some(parsed);
        } else {
            cover_note = Some(format!(
                "{cover_name} ({} bytes; skipped FLAC embedding over 16,000,000 bytes limit)",
                cover.bytes.len()
            ));
        }
    }

    // Pre-scan audio from spool in bounded chunks so Album ReplayGain and HDCD
    // are known before Track 1 is encoded.
    let analysis = analyze_rip(rip, options)?;

    let ext = options.output_format.extension();
    let title = about.album.map_or("Unknown album", |a| a.title.as_str());
    let base = plain(title);
    let hidden_filename = format!("00 Hidden track.{ext}");
    let names: Vec<String> = (0..rip.tracks.len())
        .map(|track| file_name_with_options(rip, about.album, track, &options.naming, ext))
        .collect();
    let image_filename = format!("{base}.{ext}");

    let mut track_reports: Vec<TrackWriteReport> = Vec::new();
    let mut htoa_md5: Option<String> = None;

    match options.gap_mode {
        GapMode::SingleFile => {
            let (img_start, img_end) = cue::single_file_range(rip)
                .ok_or_else(|| io::Error::other("disc has no audio tracks to encode"))?;
            let pcm = read_single_file_pcm(rip, img_start, img_end, options.deemphasize)?;
            let total_samples = (pcm.len() / 4) as u64;
            let cuesheet = if options.output_format == OutputFormat::Flac {
                Some(
                    cue::build_flac_cuesheet(rip, img_start, total_samples, options.deemphasize)
                        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?,
                )
            } else {
                None
            };
            let tags = image_tags(
                rip,
                about.album,
                options,
                analysis.album_gain,
                analysis.disc_hdcd,
            );
            let out_path = stage.path().join(&image_filename);
            let encoded = encode_file(
                &pcm,
                &tags,
                picture.as_ref(),
                cuesheet.as_ref(),
                &out_path,
                options,
            )?;
            artifacts.push(artifact_of_file(
                &out_path,
                image_filename.clone(),
                Some(encoded.md5_hex.clone()),
            )?);

            for (at, track) in rip.tracks.iter().enumerate() {
                let (track_md5, track_crc) =
                    slice_digests(&pcm, img_start, track.entry.start, track.end);
                let rg = analysis.track_gains.get(at);
                let hdcd = analysis.track_hdcd.get(at).copied().unwrap_or_default();
                track_reports.push(TrackWriteReport {
                    track_number: track.entry.number,
                    file_name: image_filename.clone(),
                    pcm_md5: track_md5,
                    pcm_crc32: track_crc,
                    replaygain_db: rg.and_then(|g| g.gain_db),
                    replaygain_peak: rg.map(|g| g.true_peak),
                    hdcd,
                    deemphasized: options.deemphasize && track.pre_emphasis,
                });
            }
            if let Some(hidden) = &rip.hidden {
                let (md5_hex, _) = slice_digests(&pcm, img_start, hidden.start, hidden.end);
                htoa_md5 = Some(md5_hex);
            }
        }
        GapMode::Append | GapMode::Prepend | GapMode::LeaveOut => {
            let mut jobs: Vec<TrackJob> = Vec::new();
            if options.gap_mode == GapMode::Append
                && let Some(hidden) = rip.hidden.clone()
            {
                let htoa_pre = rip.htoa.as_ref().is_some_and(|h| h.pre_emphasis);
                let deemphasized = options.deemphasize && htoa_pre;
                let tags = htoa_tags(
                    rip,
                    about.album,
                    options,
                    analysis.htoa_gain.as_ref(),
                    analysis.album_gain,
                    analysis.htoa_hdcd,
                    htoa_pre,
                );
                jobs.push(TrackJob {
                    track_index: None,
                    track_number: 0,
                    file_name: hidden_filename.clone(),
                    start: hidden.start,
                    end: hidden.end,
                    deemphasize: deemphasized,
                    tags,
                });
            }
            for (at, (track, name)) in rip.tracks.iter().zip(&names).enumerate() {
                let Some((start, end)) = cue::track_file_range(rip, at, options.gap_mode) else {
                    continue;
                };
                let deemphasized = options.deemphasize && track.pre_emphasis;
                let tags = track_tags(
                    rip,
                    about.album,
                    at,
                    options,
                    analysis.track_gains.get(at),
                    analysis.album_gain,
                    analysis.track_hdcd.get(at).copied().unwrap_or_default(),
                );
                jobs.push(TrackJob {
                    track_index: Some(at),
                    track_number: track.entry.number,
                    file_name: name.clone(),
                    start,
                    end,
                    deemphasize: deemphasized,
                    tags,
                });
            }

            let threads = std::thread::available_parallelism().map_or(2, usize::from);
            let mut left = jobs.as_slice();
            while !left.is_empty() {
                let mut sectors = 0_u32;
                let fits = left.iter().take(threads.clamp(1, 8)).take_while(|job| {
                    sectors = sectors.saturating_add(job.end.saturating_sub(job.start));
                    sectors <= AT_ONCE
                });
                let (batch, rest) = left.split_at(fits.count().max(1));
                left = rest;
                let mut ready: Vec<(&TrackJob, Vec<u8>)> = Vec::with_capacity(batch.len());
                for job in batch {
                    let from = i64::from(job.start) * SECTOR_SAMPLES as i64;
                    let count = job.end.saturating_sub(job.start) as usize * SECTOR_SAMPLES;
                    let raw = bytes(&rip.spool.samples(from, count)?);
                    let pcm = if job.deemphasize {
                        let mut filtered = Vec::with_capacity(raw.len());
                        DeemphasisFilter::new().process_pcm(&raw, &mut filtered);
                        filtered
                    } else {
                        raw
                    };
                    ready.push((job, pcm));
                }
                let encoded_batch: Vec<(&TrackJob, EncodedFile)> = std::thread::scope(|scope| {
                    let running: Vec<_> = ready
                        .iter()
                        .map(|(job, pcm)| {
                            let path = stage.path().join(&job.file_name);
                            let picture = picture.as_ref();
                            scope.spawn(move || {
                                encode_file(pcm, &job.tags, picture, None, &path, options)
                                    .map(|res| (*job, res))
                            })
                        })
                        .collect();
                    running
                        .into_iter()
                        .map(|handle| {
                            handle.join().unwrap_or_else(|_| {
                                Err(io::Error::other("an encoder thread stopped unexpectedly"))
                            })
                        })
                        .collect::<io::Result<Vec<_>>>()
                })?;

                for (job, encoded) in encoded_batch {
                    let path = stage.path().join(&job.file_name);
                    artifacts.push(artifact_of_file(
                        &path,
                        job.file_name.clone(),
                        Some(encoded.md5_hex.clone()),
                    )?);
                    if let Some(at) = job.track_index {
                        let rg = analysis.track_gains.get(at);
                        let hdcd = analysis.track_hdcd.get(at).copied().unwrap_or_default();
                        track_reports.push(TrackWriteReport {
                            track_number: job.track_number,
                            file_name: job.file_name.clone(),
                            pcm_md5: encoded.md5_hex,
                            pcm_crc32: encoded.crc32,
                            replaygain_db: rg.and_then(|g| g.gain_db),
                            replaygain_peak: rg.map(|g| g.true_peak),
                            hdcd,
                            deemphasized: job.deemphasize,
                        });
                    } else {
                        htoa_md5 = Some(encoded.md5_hex);
                    }
                }
            }
        }
    }

    // Generate CUE text.
    let cue_names = if options.gap_mode == GapMode::SingleFile {
        vec![image_filename.clone(); rip.tracks.len()]
    } else {
        names.clone()
    };
    let cue_text = cue::format_cue(
        rip,
        about.album,
        &names,
        &CueOptions {
            gap_mode: options.gap_mode,
            hidden_name: Some(&hidden_filename),
            image_name: Some(&image_filename),
            deemphasize: options.deemphasize,
        },
    );
    if options.write_cue {
        let cue_name = format!("{base}.cue");
        let cue_path = stage.path().join(&cue_name);
        write_file_synced(&cue_path, cue_text.as_bytes())?;
        artifacts.push(artifact_of_file(&cue_path, cue_name, None)?);
    }

    // Generate forensic log with per-track PCM MD5, ReplayGain, and HDCD.
    let track_extras: Vec<TrackLogExtra> = (0..rip.tracks.len())
        .map(|at| TrackLogExtra {
            pcm_md5: track_reports.get(at).map(|r| r.pcm_md5.clone()),
            replaygain: analysis.track_gains.get(at).cloned(),
            hdcd: analysis.track_hdcd.get(at).copied(),
        })
        .collect();
    let htoa_extra = rip.htoa.as_ref().map(|_| TrackLogExtra {
        pcm_md5: htoa_md5.clone(),
        replaygain: analysis.htoa_gain.clone(),
        hdcd: Some(analysis.htoa_hdcd),
    });
    let htoa_file_for_log = match options.gap_mode {
        GapMode::Append if rip.hidden.is_some() => Some(hidden_filename.as_str()),
        GapMode::SingleFile if rip.hidden.is_some() => Some(image_filename.as_str()),
        GapMode::Prepend if rip.hidden.is_some() => names.first().map(String::as_str),
        _ => None,
    };
    let log_ctx = LogContext {
        output_format: options.output_format,
        flac_compression: options.flac_compression,
        flac_padding_bytes: options.flac_padding_bytes,
        gap_mode: options.gap_mode,
        deemphasize: options.deemphasize,
        compute_replaygain: options.compute_replaygain,
        lookup: options.lookup_summary.clone(),
        offset_source: options.offset_source.as_deref(),
        drive_info: options.drive_caps_summary.as_ref(),
        full_disc_crc: Some(analysis.full_disc_crc),
        album_gain: analysis.album_gain,
        htoa_filename: htoa_file_for_log,
        htoa_extra,
        track_extras: &track_extras,
        cover_note: cover_note.as_deref(),
    };
    let log_text = log::format_log(rip, about, &cue_names, &log_ctx);
    let log_blake3 = blake3::hash(log_text.as_bytes()).to_hex().to_string();
    if options.write_log {
        let log_name = format!("{base}.log");
        let log_path = stage.path().join(&log_name);
        write_file_synced(&log_path, log_text.as_bytes())?;
        artifacts.push(artifact_of_file(&log_path, log_name, None)?);
    }

    // Durability barrier: ensure all staged files and directory entries are
    // durable before handing `StagedRip` to the caller / recovery journal.
    sync_dir(stage.path())?;

    let outcome = WriteOutcome {
        folder: stage.path().to_path_buf(),
        artifacts,
        log_text,
        log_blake3,
        cue_text,
        album_replaygain: analysis.album_gain.map(AlbumGainSummary::from),
        track_reports,
    };
    Ok(StagedRip {
        stage,
        target_rel,
        outcome,
    })
}

fn candidate_destination(base: &Path, copy: u32) -> PathBuf {
    if copy <= 1 {
        return base.to_path_buf();
    }
    let mut candidate = base.to_path_buf();
    let name = candidate.file_name().unwrap_or_default().to_string_lossy();
    candidate.set_file_name(format!("{name} ({copy})"));
    candidate
}

/// Returns the first non-existent destination candidate for `base`:
/// `base`, `base (2)`, `base (3)`, ... up to 9,999.
pub fn next_free_destination(base: &Path) -> io::Result<PathBuf> {
    for copy in 1_u32..10_000 {
        let candidate = candidate_destination(base, copy);
        match fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::other("no name is free for the album's folder"))
}

/// Atomically publishes `stage_dir` to the exact `destination` path using an
/// exclusive no-replace rename.
///
/// Removes `.ritornel-stage.json` and fsyncs `stage_dir` *before* calling
/// `rename_noreplace` so `destination` never contains the stage marker and the
/// rename itself is the single unambiguous atomic commit point. Returns
/// [`io::ErrorKind::AlreadyExists`] if `destination` already exists without
/// selecting an alternate name or leaving `stage_dir` without its marker.
pub fn publish_staged_dir(stage_dir: &Path, destination: &Path) -> io::Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    // Check before unlinking `.ritornel-stage.json` so collisions leave the
    // staging directory's ownership marker untouched.
    match fs::symlink_metadata(destination) {
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let marker_path = stage_dir.join(STAGE_MARKER_FILE);
    let saved_marker = match fs::read(&marker_path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    match fs::remove_file(&marker_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let publish_result =
        sync_dir(stage_dir).and_then(|()| rename_noreplace(stage_dir, destination));
    if let Err(err) = publish_result {
        if let Some(bytes) = saved_marker {
            let _ = write_file_synced(&marker_path, &bytes);
            let _ = sync_dir(stage_dir);
        }
        return Err(err);
    }
    if let Some(parent) = destination.parent() {
        let _ = sync_dir(parent);
    }
    if let Some(src_parent) = stage_dir.parent() {
        let _ = sync_dir(src_parent);
    }
    Ok(())
}

struct TrackJob {
    track_index: Option<usize>,
    track_number: u8,
    file_name: String,
    start: u32,
    end: u32,
    deemphasize: bool,
    tags: Vec<(&'static str, String)>,
}

struct RipAnalysis {
    track_gains: Vec<TrackGain>,
    track_hdcd: Vec<HdcdInfo>,
    htoa_gain: Option<TrackGain>,
    htoa_hdcd: HdcdInfo,
    album_gain: Option<AlbumGain>,
    disc_hdcd: HdcdInfo,
    full_disc_crc: u32,
}

fn analyze_rip(rip: &mut Rip, options: &WriteOptions) -> io::Result<RipAnalysis> {
    let mut album_rg = AlbumAnalyzer::new();
    let mut track_gains = Vec::with_capacity(rip.tracks.len());
    let mut track_hdcd = Vec::with_capacity(rip.tracks.len());
    let mut disc_hdcd = HdcdInfo::default();
    let mut full_disc_crc = crc32fast::Hasher::new();

    let mut htoa_gain = None;
    let mut htoa_hdcd = HdcdInfo::default();
    if let Some(hidden) = rip.hidden.clone() {
        let pre = rip.htoa.as_ref().is_some_and(|h| h.pre_emphasis);
        let (gain, hdcd) = analyze_range(
            rip,
            hidden.start,
            hidden.end,
            options.compute_replaygain,
            options.deemphasize && pre,
            None,
        )?;
        htoa_gain = gain;
        htoa_hdcd = hdcd;
        disc_hdcd.merge(hdcd);
    }

    let ranges: Vec<(u32, u32, bool)> = rip
        .tracks
        .iter()
        .enumerate()
        .map(|(at, track)| {
            let (s, e) = cue::track_file_range(rip, at, options.gap_mode)
                .unwrap_or((track.entry.start, track.end));
            (s, e, options.deemphasize && track.pre_emphasis)
        })
        .collect();

    for (start, end, deemphasize) in ranges {
        let (gain, hdcd) = analyze_range(
            rip,
            start,
            end,
            options.compute_replaygain,
            deemphasize,
            Some(&mut full_disc_crc),
        )?;
        if let Some(g) = gain {
            album_rg.add_track(&g);
            track_gains.push(g);
        }
        disc_hdcd.merge(hdcd);
        track_hdcd.push(hdcd);
    }

    let album_gain = options.compute_replaygain.then(|| album_rg.finish());
    Ok(RipAnalysis {
        track_gains,
        track_hdcd,
        htoa_gain,
        htoa_hdcd,
        album_gain,
        disc_hdcd,
        full_disc_crc: full_disc_crc.finalize(),
    })
}

fn analyze_range(
    rip: &mut Rip,
    start: u32,
    end: u32,
    compute_rg: bool,
    deemphasize: bool,
    mut disc_crc: Option<&mut crc32fast::Hasher>,
) -> io::Result<(Option<TrackGain>, HdcdInfo)> {
    let mut rg = compute_rg.then(TrackAnalyzer::new);
    let mut hdcd = HdcdDetector::new();
    let mut filter = deemphasize.then(DeemphasisFilter::new);
    let mut filtered = Vec::new();
    let mut cursor = start;
    while cursor < end {
        let sectors = STREAM_CHUNK_SECTORS.min(end - cursor);
        let from = i64::from(cursor) * SECTOR_SAMPLES as i64;
        let count = sectors as usize * SECTOR_SAMPLES;
        let raw = bytes(&rip.spool.samples(from, count)?);
        // HDCD must always be detected on untouched original 16-bit PCM.
        hdcd.feed_pcm(&raw);
        let effective = if let Some(f) = filter.as_mut() {
            filtered.clear();
            f.process_pcm(&raw, &mut filtered);
            filtered.as_slice()
        } else {
            raw.as_slice()
        };
        if let Some(analyzer) = rg.as_mut() {
            analyzer.feed_pcm(effective);
        }
        if let Some(crc) = disc_crc.as_deref_mut() {
            crc.update(effective);
        }
        cursor += sectors;
    }
    Ok((rg.map(TrackAnalyzer::finish), hdcd.finish()))
}

fn read_single_file_pcm(
    rip: &mut Rip,
    start: u32,
    end: u32,
    deemphasize: bool,
) -> io::Result<Vec<u8>> {
    let total_bytes = end.saturating_sub(start) as usize * SECTOR_SAMPLES * 4;
    let mut out = Vec::with_capacity(total_bytes);
    if !deemphasize {
        let mut cursor = start;
        while cursor < end {
            let sectors = STREAM_CHUNK_SECTORS.min(end - cursor);
            let from = i64::from(cursor) * SECTOR_SAMPLES as i64;
            let count = sectors as usize * SECTOR_SAMPLES;
            out.extend_from_slice(&bytes(&rip.spool.samples(from, count)?));
            cursor += sectors;
        }
        return Ok(out);
    }

    // Apply de-emphasis selectively per pre-emphasized region.
    let mut cursor = start;
    if let Some(hidden) = &rip.hidden
        && cursor < hidden.end
    {
        let seg_end = hidden.end.min(end);
        let pre = rip.htoa.as_ref().is_some_and(|h| h.pre_emphasis);
        append_segment(rip, cursor, seg_end, pre, &mut out)?;
        cursor = seg_end;
    }
    let track_spans: Vec<(u32, u32, bool)> = rip
        .tracks
        .iter()
        .map(|t| (t.entry.start, t.end, t.pre_emphasis))
        .collect();
    for (t_start, t_end, pre) in track_spans {
        if cursor < t_start {
            append_segment(rip, cursor, t_start.min(end), false, &mut out)?;
            cursor = t_start.min(end);
        }
        if cursor < t_end {
            append_segment(rip, cursor, t_end.min(end), pre, &mut out)?;
            cursor = t_end.min(end);
        }
    }
    if cursor < end {
        append_segment(rip, cursor, end, false, &mut out)?;
    }
    Ok(out)
}

fn append_segment(
    rip: &mut Rip,
    start: u32,
    end: u32,
    deemphasize: bool,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    let mut filter = deemphasize.then(DeemphasisFilter::new);
    let mut cursor = start;
    while cursor < end {
        let sectors = STREAM_CHUNK_SECTORS.min(end - cursor);
        let from = i64::from(cursor) * SECTOR_SAMPLES as i64;
        let count = sectors as usize * SECTOR_SAMPLES;
        let raw = bytes(&rip.spool.samples(from, count)?);
        if let Some(f) = filter.as_mut() {
            f.process_pcm(&raw, out);
        } else {
            out.extend_from_slice(&raw);
        }
        cursor += sectors;
    }
    Ok(())
}

fn slice_digests(pcm: &[u8], img_start: u32, seg_start: u32, seg_end: u32) -> (String, u32) {
    let byte_start = seg_start.saturating_sub(img_start) as usize * SECTOR_SAMPLES * 4;
    let byte_end = seg_end.saturating_sub(img_start) as usize * SECTOR_SAMPLES * 4;
    let slice = pcm
        .get(byte_start..byte_end.min(pcm.len()))
        .unwrap_or_default();
    let crc = crc32fast::hash(slice);
    let md5 = format!("{:x}", md5::compute(slice));
    (md5, crc)
}

struct EncodedFile {
    crc32: u32,
    md5_hex: String,
}

/// Encodes one audio file (FLAC or WAV) and performs independent dual
/// readback verification (CRC-32 + MD5 + FLAC `STREAMINFO` MD5).
fn encode_file(
    audio: &[u8],
    tags: &[(&str, String)],
    picture: Option<&Picture>,
    cuesheet: Option<&Cuesheet>,
    path: &Path,
    options: &WriteOptions,
) -> io::Result<EncodedFile> {
    let source_crc = crc32fast::hash(audio);
    let source_md5 = md5::compute(audio).0;
    let md5_hex = hex_bytes(&source_md5);

    match options.output_format {
        OutputFormat::Flac => {
            let mut flac_opts = options.flac_compression.into_options();
            flac_opts = flac_opts
                .padding(options.flac_padding_bytes)
                .map_err(io::Error::other)?;
            for (field, value) in tags {
                flac_opts = flac_opts.tag(field, value);
            }
            if let Some(picture) = picture {
                flac_opts = flac_opts.picture(picture.clone());
            }
            if let Some(cs) = cuesheet {
                flac_opts = flac_opts.cuesheet(cs.clone());
            }
            let length = Some(audio.len() as u64);
            let mut flac = FlacByteWriter::<_, LittleEndian>::create_cdda(path, flac_opts, length)
                .map_err(io::Error::other)?;
            flac.write_all(audio)?;
            flac.finalize().map_err(io::Error::other)?;
            sync_file(path)?;

            let streaminfo_md5 = read_flac_streaminfo_md5(path)?;
            if streaminfo_md5 != source_md5 {
                return Err(io::Error::other(format!(
                    "{} FLAC STREAMINFO MD5 does not match source PCM",
                    path.display()
                )));
            }
            let (decoded_crc, decoded_md5) = decode_audio_digests(path, OutputFormat::Flac)?;
            if decoded_crc != source_crc || decoded_md5 != source_md5 {
                return Err(io::Error::other(format!(
                    "{} does not read back as it was ripped",
                    path.display()
                )));
            }
        }
        OutputFormat::Wav => {
            write_wav(path, audio)?;
            let (read_crc, read_md5) = decode_audio_digests(path, OutputFormat::Wav)?;
            if read_crc != source_crc || read_md5 != source_md5 {
                return Err(io::Error::other(format!(
                    "{} WAV readback does not match source PCM",
                    path.display()
                )));
            }
        }
    }

    Ok(EncodedFile {
        crc32: source_crc,
        md5_hex,
    })
}

/// Parses the 16-byte `STREAMINFO` MD5 digest (bytes 26..42) directly from a
/// FLAC file header.
pub(crate) fn read_flac_streaminfo_md5(path: &Path) -> io::Result<[u8; 16]> {
    let mut file = File::open(path)?;
    let mut header = [0_u8; 42];
    file.read_exact(&mut header)?;
    if header.get(0..4) != Some(b"fLaC") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing fLaC stream marker",
        ));
    }
    let block_type = header.get(4).copied().unwrap_or(0xFF) & 0x7F;
    let block_len = u32::from_be_bytes([
        0,
        header.get(5).copied().unwrap_or(0),
        header.get(6).copied().unwrap_or(0),
        header.get(7).copied().unwrap_or(0),
    ]);
    if block_type != 0 || block_len != 34 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing or malformed FLAC STREAMINFO block",
        ));
    }
    let mut md5 = [0_u8; 16];
    let slice = header
        .get(26..42)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "truncated FLAC STREAMINFO"))?;
    md5.copy_from_slice(slice);
    Ok(md5)
}

/// Streams decoded 16-bit stereo 44.1 kHz little-endian PCM chunks from a FLAC
/// or WAV file, validating strict format headers on WAV and independent
/// Symphonia decoding on FLAC.
pub(crate) fn decode_audio_stream(
    path: &Path,
    format: OutputFormat,
    mut on_pcm: impl FnMut(&[u8]),
) -> io::Result<()> {
    match format {
        OutputFormat::Flac => decode_flac_stream(path, &mut on_pcm).map_err(io::Error::other),
        OutputFormat::Wav => decode_wav_stream(path, &mut on_pcm),
    }
}

/// Decodes a FLAC or WAV file through [`decode_audio_stream`] and returns its
/// `(crc32, md5)` digests over the decoded PCM bytes.
pub(crate) fn decode_audio_digests(
    path: &Path,
    format: OutputFormat,
) -> io::Result<(u32, [u8; 16])> {
    let mut crc = crc32fast::Hasher::new();
    let mut md5 = md5::Context::new();
    decode_audio_stream(path, format, |pcm| {
        crc.update(pcm);
        md5.consume(pcm);
    })?;
    Ok((crc.finalize(), md5.finalize().0))
}

/// Decodes a FLAC file via Symphonia (independent of `flac-codec`), feeding
/// interleaved 16-bit LE PCM bytes to `on_pcm`.
fn decode_flac_stream(path: &Path, on_pcm: &mut impl FnMut(&[u8])) -> Result<(), Symphonia> {
    let stream = MediaSourceStream::new(
        Box::new(File::open(path)?),
        MediaSourceStreamOptions::default(),
    );
    let mut format = symphonia::default::get_probe().probe(
        &Hint::new(),
        stream,
        FormatOptions::default(),
        MetadataOptions::default(),
    )?;
    let params = format
        .default_track(TrackType::Audio)
        .and_then(|track| track.codec_params.as_ref()?.audio())
        .ok_or(Symphonia::Unsupported("a file with no audio in it"))?;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())?;
    let (mut samples, mut raw) = (Vec::<i16>::new(), Vec::new());
    while let Some(packet) = format.next_packet()? {
        decoder
            .decode(&packet)?
            .copy_to_vec_interleaved(&mut samples);
        raw.clear();
        raw.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
        on_pcm(&raw);
    }
    Ok(())
}

/// Writes a standard 44-byte RIFF/WAVE header (16-bit, 2 ch, 44.1 kHz LE PCM)
/// followed by `pcm`, flushing and fsyncing to disk.
fn write_wav(path: &Path, pcm: &[u8]) -> io::Result<()> {
    let data_len = u32::try_from(pcm.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "WAV exceeds 4 GiB limit"))?;
    let riff_len = data_len
        .checked_add(36)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "WAV exceeds 4 GiB limit"))?;
    let mut file = File::create_new(path)?;
    let mut hdr = Vec::with_capacity(44);
    hdr.extend_from_slice(b"RIFF");
    hdr.extend_from_slice(&riff_len.to_le_bytes());
    hdr.extend_from_slice(b"WAVE");
    hdr.extend_from_slice(b"fmt ");
    hdr.extend_from_slice(&16_u32.to_le_bytes());
    hdr.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    hdr.extend_from_slice(&2_u16.to_le_bytes()); // stereo
    hdr.extend_from_slice(&44_100_u32.to_le_bytes());
    hdr.extend_from_slice(&176_400_u32.to_le_bytes());
    hdr.extend_from_slice(&4_u16.to_le_bytes()); // block align
    hdr.extend_from_slice(&16_u16.to_le_bytes()); // bits per sample
    hdr.extend_from_slice(b"data");
    hdr.extend_from_slice(&data_len.to_le_bytes());
    file.write_all(&hdr)?;
    file.write_all(pcm)?;
    file.sync_all()
}

fn read_u16_le(buf: &[u8], start: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(start..start + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_u32_le(buf: &[u8], start: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(start..start + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// Strictly validates a CD-DA RIFF/WAVE file (16-bit, stereo, 44.1 kHz PCM,
/// non-empty, 4-byte frame-aligned, exact RIFF and `data` chunk lengths) and
/// streams its PCM payload to `on_pcm`.
fn decode_wav_stream(path: &Path, on_pcm: &mut impl FnMut(&[u8])) -> io::Result<()> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg);
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len < 44 {
        return Err(invalid("WAV file is shorter than 44-byte RIFF/WAVE header"));
    }

    let mut riff = [0_u8; 12];
    file.read_exact(&mut riff)?;
    let riff_id = riff.first_chunk::<4>();
    let riff_size = read_u32_le(&riff, 4).ok_or_else(|| invalid("missing RIFF size"))?;
    let wave_id = riff.get(8..12);
    if riff_id != Some(b"RIFF") || wave_id != Some(b"WAVE") {
        return Err(invalid("invalid RIFF/WAVE header"));
    }
    if u64::from(riff_size).checked_add(8) != Some(file_len) {
        return Err(invalid("RIFF chunk size does not match file length"));
    }

    let mut pos = 12_u64;
    let mut saw_fmt = false;
    let mut saw_data = false;
    let mut chunk_count = 0_u32;

    while pos < file_len {
        chunk_count += 1;
        if chunk_count > 64 {
            return Err(invalid("too many chunks in WAV file"));
        }
        if file_len - pos < 8 {
            return Err(invalid("truncated WAV chunk header"));
        }
        let mut chdr = [0_u8; 8];
        file.read_exact(&mut chdr)?;
        pos += 8;
        let id = *chdr
            .first_chunk::<4>()
            .ok_or_else(|| invalid("truncated chunk id"))?;
        let chunk_len = read_u32_le(&chdr, 4).ok_or_else(|| invalid("truncated chunk size"))?;
        let padded_len = u64::from(chunk_len) + u64::from(chunk_len & 1);
        if pos
            .checked_add(u64::from(chunk_len))
            .is_none_or(|e| e > file_len)
        {
            return Err(invalid("WAV chunk extends past end of file"));
        }

        match &id {
            b"fmt " => {
                if saw_fmt {
                    return Err(invalid("duplicate WAV fmt chunk"));
                }
                if chunk_len != 16 && chunk_len != 18 {
                    return Err(invalid("unsupported WAV fmt chunk length"));
                }
                let mut fmt = vec![0_u8; chunk_len as usize];
                file.read_exact(&mut fmt)?;
                let audio_format = read_u16_le(&fmt, 0);
                let channels = read_u16_le(&fmt, 2);
                let sample_rate = read_u32_le(&fmt, 4);
                let byte_rate = read_u32_le(&fmt, 8);
                let block_align = read_u16_le(&fmt, 12);
                let bits_per_sample = read_u16_le(&fmt, 14);
                let extra_zero = chunk_len == 16 || read_u16_le(&fmt, 16) == Some(0);
                if audio_format != Some(1)
                    || channels != Some(2)
                    || sample_rate != Some(44_100)
                    || byte_rate != Some(176_400)
                    || block_align != Some(4)
                    || bits_per_sample != Some(16)
                    || !extra_zero
                {
                    return Err(invalid(
                        "WAV is not standard CD-DA 16-bit stereo 44.1 kHz PCM",
                    ));
                }
                saw_fmt = true;
                pos += u64::from(chunk_len);
            }
            b"data" => {
                if !saw_fmt {
                    return Err(invalid("WAV data chunk precedes fmt chunk"));
                }
                if saw_data {
                    return Err(invalid("duplicate WAV data chunk"));
                }
                if chunk_len == 0 {
                    return Err(invalid("WAV data chunk is empty"));
                }
                if !chunk_len.is_multiple_of(4) {
                    return Err(invalid("WAV data chunk is not 4-byte frame-aligned"));
                }
                let mut buf = vec![0_u8; 64 * 1024];
                let mut remaining = chunk_len as usize;
                while remaining > 0 {
                    let want = remaining.min(buf.len());
                    let slice = buf.get_mut(..want).unwrap_or_default();
                    let n = file.read(slice)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "truncated WAV audio payload",
                        ));
                    }
                    on_pcm(slice.get(..n).unwrap_or_default());
                    remaining -= n;
                }
                saw_data = true;
                pos += u64::from(chunk_len);
            }
            _ => {
                let skip = padded_len.min(file_len - pos);
                file.seek(SeekFrom::Current(
                    i64::try_from(skip).map_err(|_| invalid("WAV chunk skip overflow"))?,
                ))?;
                pos += skip;
            }
        }
    }

    if !saw_fmt || !saw_data {
        return Err(invalid("WAV file is missing fmt or data chunk"));
    }
    Ok(())
}

/// Validates cover art via magic-byte sniffing and image header parsing,
/// rejecting unknown, corrupt, or MIME-spoofed bytes.
pub fn validate_cover(cover: &Cover) -> io::Result<(&'static str, &'static str, Picture)> {
    let (sniffed_mime, ext) = if cover.bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ("image/png", "png")
    } else if cover.bytes.starts_with(b"\xFF\xD8\xFF") {
        ("image/jpeg", "jpg")
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cover art bytes are not valid PNG or JPEG",
        ));
    };
    let claimed = cover
        .mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let normalized_claimed = match claimed.as_str() {
        "image/jpg" => "image/jpeg",
        other => other,
    };
    if !normalized_claimed.is_empty() && normalized_claimed != sniffed_mime {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "cover art MIME type '{}' disagrees with sniffed '{}'",
                cover.mime, sniffed_mime
            ),
        ));
    }
    let picture =
        Picture::new(PictureType::FrontCover, "", cover.bytes.as_slice()).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupt cover image header: {err}"),
            )
        })?;
    Ok((sniffed_mime, ext, picture))
}

fn artifact_of_file(
    path: &Path,
    rel_path: String,
    pcm_md5: Option<String>,
) -> io::Result<WrittenArtifact> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let size = io::copy(&mut file, &mut hasher)?;
    Ok(WrittenArtifact {
        rel_path,
        size,
        blake3: hasher.finalize().to_hex().to_string(),
        pcm_md5,
    })
}

pub(crate) fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn is_compilation(album: &Album) -> bool {
    if album.artist.text.eq_ignore_ascii_case("various artists")
        || album
            .kinds
            .iter()
            .any(|k| k.eq_ignore_ascii_case("compilation"))
    {
        return true;
    }
    let distinct: HashSet<&str> = album
        .songs
        .iter()
        .map(|s| s.artist.text.trim())
        .filter(|t| !t.is_empty())
        .collect();
    distinct.len() > 1 && distinct.iter().any(|&a| a != album.artist.text.trim())
}

fn valid_year(album: &Album) -> Option<&str> {
    album
        .first_date
        .as_deref()
        .or(album.date.as_deref())
        .map(str::trim)
        .and_then(|date| date.get(..4))
        .filter(|y| y.bytes().all(|b| b.is_ascii_digit()))
}

fn file_name_with_options(
    rip: &Rip,
    album: Option<&Album>,
    track: usize,
    naming: &NamingTemplate,
    ext: &str,
) -> String {
    let number = rip.tracks.get(track).map_or(0, |t| t.entry.number);
    let song = cue::song_for_track(rip, album, number);
    let title = song.map_or_else(|| format!("Track {number:02}"), |s| s.title.clone());
    let track_artist = song
        .map(|s| s.artist.text.as_str())
        .filter(|a| !a.trim().is_empty())
        .or_else(|| album.map(|a| a.artist.text.as_str()))
        .unwrap_or("Unknown artist");
    let album_artist = album
        .map(|a| a.artist.text.as_str())
        .filter(|a| !a.trim().is_empty())
        .unwrap_or("Unknown artist");
    let album_title = album
        .map(|a| a.title.as_str())
        .filter(|a| !a.trim().is_empty())
        .unwrap_or("Unknown album");
    let year = album.and_then(valid_year).unwrap_or("");
    let disc = album.map_or(1, |a| a.disc.max(1));

    let template = match naming {
        NamingTemplate::Auto => {
            if album.is_some_and(is_compilation) {
                "{track:02} {track_artist} - {title}"
            } else {
                "{track:02} {title}"
            }
        }
        NamingTemplate::Standard => "{track:02} {title}",
        NamingTemplate::Compilation => "{track:02} {track_artist} - {title}",
        NamingTemplate::Custom(pattern) => pattern.as_str(),
    };

    let stem = template
        .replace("{track:02}", &format!("{number:02}"))
        .replace("{track}", &number.to_string())
        .replace("{title}", &plain(&title))
        .replace("{track_artist}", &plain(track_artist))
        .replace("{artist}", &plain(album_artist))
        .replace("{album}", &plain(album_title))
        .replace("{year}", year)
        .replace("{disc}", &disc.to_string());
    format!("{}.{ext}", plain(&stem))
}

/// `Artist/Album (Year)`, with a folder for each disc of a set.
pub(crate) fn folder(rip: &Rip, album: Option<&Album>) -> PathBuf {
    let Some(album) = album else {
        let id = rip.toc.musicbrainz().unwrap_or_default();
        return Path::new("Unknown artist").join(format!("Unknown album {}", plain(&id)));
    };
    let name = match valid_year(album) {
        Some(year) => format!("{} ({year})", album.title),
        None => album.title.clone(),
    };
    let folder = Path::new(&plain(&album.artist.text)).join(plain(&name));
    if album.discs > 1 {
        folder.join(format!("Disc {}", album.disc))
    } else {
        folder
    }
}

/// A name every system can hold: no separators or reserved characters, not
/// too long, no leading dots (hidden dotfiles) or trailing spaces/dots, and no
/// Windows device names.
pub fn plain(name: &str) -> String {
    let mut clean: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '|' => '-',
            '"' => '\'',
            '*' | '?' | '<' | '>' => '_',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    while clean.len() > 180 {
        clean.pop();
    }
    let trimmed = clean.trim().trim_end_matches([' ', '.']);
    let had_leading_dot = trimmed.starts_with('.');
    let body = trimmed.trim_start_matches('.').trim_end_matches([' ', '.']);
    // Names Windows keeps for devices, whatever follows a dot (including
    // legacy superscript port digits COM¹/²/³ and LPT¹/²/³).
    let stem = body.split('.').next().unwrap_or_default().trim_end();
    let mut chars = stem.chars();
    let prefix = [
        chars.next().map(|c| c.to_ascii_uppercase()),
        chars.next().map(|c| c.to_ascii_uppercase()),
        chars.next().map(|c| c.to_ascii_uppercase()),
    ];
    let fourth = chars.next();
    let no_fifth = chars.next().is_none();
    let is_com_lpt = matches!(
        prefix,
        [Some('C'), Some('O'), Some('M')] | [Some('L'), Some('P'), Some('T')]
    );
    let is_port_digit =
        fourth.is_some_and(|c| matches!(c, '0'..='9' | '\u{00B9}' | '\u{00B2}' | '\u{00B3}'));
    let device = match stem.to_ascii_uppercase().as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        _ => no_fifth && is_com_lpt && is_port_digit,
    };
    if body.is_empty() {
        "_".to_owned()
    } else if had_leading_dot || device {
        format!("_{body}")
    } else {
        body.to_owned()
    }
}

fn push_credit(
    tags: &mut Vec<(&'static str, String)>,
    single_field: &'static str,
    multi_field: &'static str,
    sort_field: &'static str,
    mbid_field: &'static str,
    credit: &Credit,
    allow_mbid: bool,
) {
    if !credit.text.is_empty() {
        tags.push((single_field, credit.text.clone()));
    }
    if !credit.sort.is_empty() {
        tags.push((sort_field, credit.sort.clone()));
    }
    if credit.names.is_empty() {
        if !credit.text.is_empty() {
            tags.push((multi_field, credit.text.clone()));
        }
    } else {
        for name in &credit.names {
            if !name.is_empty() {
                tags.push((multi_field, name.clone()));
            }
        }
    }
    if allow_mbid {
        for id in &credit.ids {
            if !id.is_empty() {
                tags.push((mbid_field, id.clone()));
            }
        }
    }
}

fn push_tag(tags: &mut Vec<(&'static str, String)>, field: &'static str, value: Option<String>) {
    tags.extend(value.filter(|v| !v.is_empty()).map(|v| (field, v)));
}

fn common_album_tags(
    rip: &Rip,
    album: Option<&Album>,
    options: &WriteOptions,
    album_gain: Option<AlbumGain>,
) -> Vec<(&'static str, String)> {
    let mut tags: Vec<(&'static str, String)> = Vec::new();
    let is_mb = album.is_some_and(|a| a.source == MetadataSource::MusicBrainz);
    let is_discogs = album.is_some_and(|a| a.source == MetadataSource::Discogs);

    if let Some(album) = album {
        push_tag(&mut tags, "ALBUM", Some(album.title.clone()));
        push_credit(
            &mut tags,
            "ALBUMARTIST",
            "ALBUMARTISTS",
            "ALBUMARTISTSORT",
            "MUSICBRAINZ_ALBUMARTISTID",
            &album.artist,
            is_mb,
        );
        if is_compilation(album) {
            push_tag(&mut tags, "COMPILATION", Some("1".to_owned()));
        }
        push_tag(&mut tags, "DATE", album.date.clone());
        push_tag(&mut tags, "ORIGINALDATE", album.first_date.clone());
        if let Some(orig_year) = album
            .first_date
            .as_deref()
            .map(str::trim)
            .and_then(|d| d.get(..4))
            .filter(|y| y.bytes().all(|b| b.is_ascii_digit()))
        {
            push_tag(&mut tags, "ORIGINALYEAR", Some(orig_year.to_owned()));
        }
        push_tag(&mut tags, "DISCNUMBER", Some(album.disc.to_string()));
        push_tag(&mut tags, "DISCTOTAL", Some(album.discs.to_string()));
        push_tag(&mut tags, "DISCSUBTITLE", album.disc_subtitle.clone());
        for (label, catno) in &album.labels {
            push_tag(&mut tags, "LABEL", Some(label.clone()));
            push_tag(&mut tags, "CATALOGNUMBER", catno.clone());
        }
        for genre in &album.genres {
            push_tag(&mut tags, "GENRE", Some(genre.clone()));
        }
        for kind in &album.kinds {
            push_tag(&mut tags, "RELEASETYPE", Some(kind.to_lowercase()));
        }
        push_tag(
            &mut tags,
            "RELEASESTATUS",
            album.status.clone().map(|s| s.to_lowercase()),
        );
        push_tag(&mut tags, "RELEASECOUNTRY", album.country.clone());
        push_tag(&mut tags, "RELEASECOMMENT", album.note.clone());
        if is_mb {
            push_tag(
                &mut tags,
                "MUSICBRAINZ_ALBUMID",
                Some(album.release_id.clone()),
            );
            push_tag(
                &mut tags,
                "MUSICBRAINZ_RELEASEGROUPID",
                album.group_id.clone(),
            );
        } else if is_discogs {
            push_tag(
                &mut tags,
                "DISCOGS_RELEASE_ID",
                Some(album.release_id.clone()),
            );
        }
    }

    let media = album
        .and_then(|a| a.media_format.as_deref())
        .filter(|m| !m.trim().is_empty())
        .unwrap_or("CD");
    push_tag(&mut tags, "MEDIA", Some(media.to_owned()));
    push_tag(
        &mut tags,
        "ENCODER",
        Some(format!("Ritornel {}", env!("CARGO_PKG_VERSION"))),
    );
    if is_mb {
        push_tag(&mut tags, "MUSICBRAINZ_DISCID", rip.toc.musicbrainz());
    }
    let barcode = rip
        .barcode
        .clone()
        .or_else(|| album.and_then(|a| a.barcode.clone()));
    push_tag(&mut tags, "BARCODE", barcode);

    let track_total = rip
        .toc
        .audio()
        .last()
        .map(|(entry, _)| entry.number)
        .unwrap_or_else(|| {
            rip.tracks
                .last()
                .map_or(rip.tracks.len() as u8, |t| t.entry.number)
        });
    push_tag(&mut tags, "TRACKTOTAL", Some(track_total.to_string()));

    if options.compute_replaygain {
        push_tag(
            &mut tags,
            "REPLAYGAIN_REFERENCE_LOUDNESS",
            Some(replaygain::REFERENCE_LOUDNESS.to_owned()),
        );
        if let Some(ag) = album_gain {
            if let Some(db) = ag.gain_db {
                push_tag(
                    &mut tags,
                    "REPLAYGAIN_ALBUM_GAIN",
                    Some(replaygain::format_gain(db)),
                );
            }
            push_tag(
                &mut tags,
                "REPLAYGAIN_ALBUM_PEAK",
                Some(replaygain::format_peak(ag.true_peak)),
            );
        }
    }

    tags
}

fn track_tags(
    rip: &Rip,
    album: Option<&Album>,
    at: usize,
    options: &WriteOptions,
    track_gain: Option<&TrackGain>,
    album_gain: Option<AlbumGain>,
    hdcd: HdcdInfo,
) -> Vec<(&'static str, String)> {
    let mut tags = common_album_tags(rip, album, options, album_gain);
    let is_mb = album.is_some_and(|a| a.source == MetadataSource::MusicBrainz);
    let track_number = rip.tracks.get(at).map_or(0, |t| t.entry.number);
    let song = cue::song_for_track(rip, album, track_number);

    if let Some(song) = song {
        push_tag(&mut tags, "TITLE", Some(song.title.clone()));
        push_credit(
            &mut tags,
            "ARTIST",
            "ARTISTS",
            "ARTISTSORT",
            "MUSICBRAINZ_ARTISTID",
            &song.artist,
            is_mb,
        );
        push_tag(&mut tags, "COMPOSER", song.composer.clone());
        if is_mb {
            push_tag(
                &mut tags,
                "MUSICBRAINZ_TRACKID",
                Some(song.recording_id.clone()),
            );
            push_tag(
                &mut tags,
                "MUSICBRAINZ_RELEASETRACKID",
                Some(song.track_id.clone()),
            );
        }
    } else if let Some(album) = album {
        push_credit(
            &mut tags,
            "ARTIST",
            "ARTISTS",
            "ARTISTSORT",
            "MUSICBRAINZ_ARTISTID",
            &album.artist,
            is_mb,
        );
    }

    if let Some(track) = rip.tracks.get(at) {
        push_tag(
            &mut tags,
            "TRACKNUMBER",
            Some(track.entry.number.to_string()),
        );
        let isrc = track
            .isrc
            .clone()
            .or_else(|| song.and_then(|s| s.isrcs.first().cloned()));
        push_tag(&mut tags, "ISRC", isrc);
        if track.pre_emphasis {
            if options.deemphasize {
                push_tag(&mut tags, "DEEMPHASIZED", Some("1".to_owned()));
            } else {
                push_tag(&mut tags, "PRE_EMPHASIS", Some("1".to_owned()));
            }
        }
    }

    if options.compute_replaygain
        && let Some(tg) = track_gain
    {
        if let Some(db) = tg.gain_db {
            push_tag(
                &mut tags,
                "REPLAYGAIN_TRACK_GAIN",
                Some(replaygain::format_gain(db)),
            );
        }
        push_tag(
            &mut tags,
            "REPLAYGAIN_TRACK_PEAK",
            Some(replaygain::format_peak(tg.true_peak)),
        );
    }

    if hdcd.detected {
        push_tag(&mut tags, "HDCD", Some("1".to_owned()));
    }

    tags
}

fn htoa_tags(
    rip: &Rip,
    album: Option<&Album>,
    options: &WriteOptions,
    htoa_gain: Option<&TrackGain>,
    album_gain: Option<AlbumGain>,
    hdcd: HdcdInfo,
    pre_emphasis: bool,
) -> Vec<(&'static str, String)> {
    let mut tags = common_album_tags(rip, album, options, album_gain);
    let is_mb = album.is_some_and(|a| a.source == MetadataSource::MusicBrainz);
    let pregap_song = album.and_then(|a| a.pregap.as_ref());

    let title = pregap_song
        .map(|s| s.title.clone())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| "Hidden track".to_owned());
    push_tag(&mut tags, "TITLE", Some(title));
    push_tag(&mut tags, "TRACKNUMBER", Some("0".to_owned()));
    push_tag(&mut tags, "PREGAP", Some("1".to_owned()));

    if let Some(song) = pregap_song {
        push_credit(
            &mut tags,
            "ARTIST",
            "ARTISTS",
            "ARTISTSORT",
            "MUSICBRAINZ_ARTISTID",
            &song.artist,
            is_mb,
        );
        push_tag(&mut tags, "COMPOSER", song.composer.clone());
        if is_mb {
            push_tag(
                &mut tags,
                "MUSICBRAINZ_TRACKID",
                Some(song.recording_id.clone()),
            );
            push_tag(
                &mut tags,
                "MUSICBRAINZ_RELEASETRACKID",
                Some(song.track_id.clone()),
            );
        }
    } else if let Some(album) = album {
        push_credit(
            &mut tags,
            "ARTIST",
            "ARTISTS",
            "ARTISTSORT",
            "MUSICBRAINZ_ARTISTID",
            &album.artist,
            is_mb,
        );
    }

    if pre_emphasis {
        if options.deemphasize {
            push_tag(&mut tags, "DEEMPHASIZED", Some("1".to_owned()));
        } else {
            push_tag(&mut tags, "PRE_EMPHASIS", Some("1".to_owned()));
        }
    }
    if options.compute_replaygain
        && let Some(tg) = htoa_gain
    {
        if let Some(db) = tg.gain_db {
            push_tag(
                &mut tags,
                "REPLAYGAIN_TRACK_GAIN",
                Some(replaygain::format_gain(db)),
            );
        }
        push_tag(
            &mut tags,
            "REPLAYGAIN_TRACK_PEAK",
            Some(replaygain::format_peak(tg.true_peak)),
        );
    }
    if hdcd.detected {
        push_tag(&mut tags, "HDCD", Some("1".to_owned()));
    }
    tags
}

fn image_tags(
    rip: &Rip,
    album: Option<&Album>,
    options: &WriteOptions,
    album_gain: Option<AlbumGain>,
    disc_hdcd: HdcdInfo,
) -> Vec<(&'static str, String)> {
    let mut tags = common_album_tags(rip, album, options, album_gain);
    let is_mb = album.is_some_and(|a| a.source == MetadataSource::MusicBrainz);
    if let Some(album) = album {
        tags.push(("TITLE", album.title.clone()));
        push_credit(
            &mut tags,
            "ARTIST",
            "ARTISTS",
            "ARTISTSORT",
            "MUSICBRAINZ_ARTISTID",
            &album.artist,
            is_mb,
        );
    }
    if options.deemphasize && rip.tracks.iter().any(|t| t.pre_emphasis) {
        tags.push(("DEEMPHASIZED", "1".to_owned()));
    }
    if disc_hdcd.detected {
        tags.push(("HDCD", "1".to_owned()));
    }
    tags
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use flac_codec::metadata::{BlockList, Cuesheet, VorbisComment};
    use ritornel_domain::layout::{self, AudioFile, Folder, Method, Sidecar};
    use ritornel_domain::{SidecarRevisionKey, SourceItemKey};

    use super::*;
    use crate::album::Song;
    use crate::drive::{Drive, Extras};
    use crate::extract::{Event, Known, Options, Watch, rip};
    use crate::sim::SimDrive;
    use crate::toc::{DiscToc, Entry};

    fn log(rip: &Rip, about: &About<'_>, names: &[String]) -> String {
        log::format_log(rip, about, names, &LogContext::default())
    }

    fn cue(rip: &Rip, album: Option<&Album>, names: &[String]) -> String {
        cue::format_cue(rip, album, names, &CueOptions::default())
    }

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

    fn ripped_toc(toc: DiscToc) -> (Rip, Model) {
        let audio = synth_audio(toc.lead_out);
        let extras = Extras {
            c2: true,
            subcode: true,
        };
        let mut drive = SimDrive::new(toc.clone(), audio, 0, extras);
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

    fn ripped(starts: [u32; 3]) -> (Rip, Model) {
        let entry = |(number, start)| Entry {
            number,
            start,
            data: false,
            pre_emphasis: number == 2,
        };
        let toc = DiscToc::checked((1..).zip(starts).map(entry).collect(), 1200).unwrap();
        ripped_toc(toc)
    }

    fn album() -> Album {
        let artist = Credit {
            text: "Orla Finch".to_owned(),
            sort: "Finch, Orla".to_owned(),
            names: vec!["Orla Finch".to_owned()],
            ids: vec!["11111111-1111-4111-8111-111111111111".to_owned()],
        };
        let song = |title: &str| Song {
            title: title.to_owned(),
            artist: artist.clone(),
            recording_id: "22222222-2222-4222-8222-222222222222".to_owned(),
            track_id: "33333333-3333-4333-8333-333333333333".to_owned(),
            isrcs: vec!["USABC0412345".to_owned()],
            composer: Some("O. Finch".to_owned()),
        };
        Album {
            release_id: "44444444-4444-4444-8444-444444444444".to_owned(),
            group_id: Some("55555555-5555-4555-8555-555555555555".to_owned()),
            title: "Is It: \"Tides\"?".to_owned(),
            artist: artist.clone(),
            date: Some("2001-02-03".to_owned()),
            first_date: Some("1999".to_owned()),
            country: Some("XE".to_owned()),
            barcode: Some("0123456789012".to_owned()),
            status: Some("Official".to_owned()),
            kinds: vec!["Album".to_owned()],
            note: Some("deluxe edition".to_owned()),
            disc: 2,
            discs: 2,
            has_cover: false,
            songs: vec![song("Low/High"), song("...And Out"), song("Ebb")],
            labels: vec![("Harbour Press".to_owned(), Some("HAR-01".to_owned()))],
            genres: vec!["Folk".to_owned()],
            disc_subtitle: Some("Second Tide".to_owned()),
            media_format: Some("CD".to_owned()),
            source: MetadataSource::MusicBrainz,
            ..Default::default()
        }
    }

    fn names(rip: &Rip, album: &Album) -> Vec<String> {
        (0..rip.tracks.len())
            .map(|n| file_name_with_options(rip, Some(album), n, &NamingTemplate::Auto, "flac"))
            .collect()
    }

    /// Runs `ritornel_domain::layout::layouts` against a ripped directory's
    /// audio files and one chosen sidecar, asserting `provisional == false`.
    fn scanned_files(files: Vec<AudioFile>, sidecar_name: &str, text: String) -> layout::Layout {
        let folder = Folder {
            path: "a".to_owned(),
            files,
        };
        let sidecar = Sidecar {
            revision: SidecarRevisionKey::from_raw(1),
            name: sidecar_name.to_owned(),
            bytes: text.into_bytes(),
        };
        let sidecars = BTreeMap::from([("a".to_owned(), vec![sidecar])]);
        let found = layout::layouts(&[folder], &sidecars);
        assert_eq!(
            found.len(),
            1,
            "expected 1 folder layout for {sidecar_name}"
        );
        let layout = found[0].layouts[0].clone();
        assert!(
            !layout.provisional,
            "layout from {sidecar_name} must not be provisional"
        );
        layout
    }

    fn audio_files_for(rip: &Rip, names: &[String], include_hidden: bool) -> Vec<AudioFile> {
        let mut files = Vec::new();
        let mut key = 1_i64;
        if include_hidden && let Some(hidden) = &rip.hidden {
            files.push(AudioFile {
                item: SourceItemKey::from_raw(key),
                name: "00 Hidden track.flac".to_owned(),
                track: Some(0),
                title: Some("Hidden track".to_owned()),
                sectors: Some(u64::from(hidden.end - hidden.start)),
                present: true,
            });
            key += 1;
        }
        for (ripped, name) in rip.tracks.iter().zip(names) {
            files.push(AudioFile {
                item: SourceItemKey::from_raw(key),
                name: name.clone(),
                track: Some(u64::from(ripped.entry.number)),
                title: None,
                sectors: Some(u64::from(ripped.end - ripped.entry.start)),
                present: true,
            });
            key += 1;
        }
        files
    }

    #[test]
    fn wave2b_layout_round_trip_standard_and_htoa_log_and_cue() {
        for starts in [[0, 300, 700], [200, 500, 900]] {
            let (rip, model) = ripped(starts);
            let album = album();
            let names = names(&rip, &album);
            let about = About {
                album: Some(&album),
                cover: None,
                drive: &model,
                when: "2026-12-26 04:00 +00:00",
            };
            let expected_id = rip.toc.musicbrainz().unwrap();
            let include_hidden = rip.hidden.is_some();
            let files = audio_files_for(&rip, &names, include_hidden);

            let log_layout = scanned_files(files.clone(), "a.log", log(&rip, &about, &names));
            assert_eq!(log_layout.disc_id, expected_id);
            assert_eq!(log_layout.found[0].0, Method::Log);
            assert_eq!(log_layout.tracks.len(), 3);

            let cue_layout = scanned_files(files, "a.cue", cue(&rip, Some(&album), &names));
            assert_eq!(cue_layout.disc_id, expected_id);
            assert_eq!(cue_layout.found[0].0, Method::Cue);
            assert_eq!(cue_layout.tracks.len(), 3);
        }
    }

    #[test]
    fn wave2b_layout_round_trip_enhanced_cd_log_and_cue() {
        // Session 1: Track 1 (0..400), Track 2 (400..800), audio_end = 800.
        // Session 2: Track 3 data at 800 + 11_400 = 12_200, lead_out = 13_000.
        let entries = vec![
            Entry {
                number: 1,
                start: 0,
                data: false,
                pre_emphasis: false,
            },
            Entry {
                number: 2,
                start: 400,
                data: false,
                pre_emphasis: false,
            },
            Entry {
                number: 3,
                start: 12_200,
                data: true,
                pre_emphasis: false,
            },
        ];
        let mut toc = DiscToc::checked(entries, 13_000).unwrap();
        toc.audio_end = Some(800);
        let (rip, model) = ripped_toc(toc);
        let expected_id = rip.toc.musicbrainz().unwrap();
        let names = vec!["01 First.flac".to_owned(), "02 Second.flac".to_owned()];
        let about = About {
            album: None,
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let files = audio_files_for(&rip, &names, false);

        let log_text = log(&rip, &about, &names);
        assert!(log_text.contains("| Data"), "{log_text}");
        let log_layout = scanned_files(files.clone(), "a.log", log_text);
        assert_eq!(log_layout.disc_id, expected_id);
        assert_eq!(log_layout.leading_data, 0);
        assert_eq!(log_layout.tracks.len(), 2);

        let cue_text = cue(&rip, None, &names);
        assert!(
            cue_text.contains("REM RITORNEL_DATA_TRACK 3 12200 12999"),
            "{cue_text}"
        );
        assert!(!cue_text.contains("MODE1/2352"), "{cue_text}");
        let cue_layout = scanned_files(files, "a.cue", cue_text);
        assert_eq!(cue_layout.disc_id, expected_id);
        assert_eq!(cue_layout.leading_data, 0);
        assert_eq!(cue_layout.tracks.len(), 2);
    }

    #[test]
    fn wave2b_layout_round_trip_mixed_mode_cd_log_and_cue() {
        let entries = vec![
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
        let toc = DiscToc::checked(entries, 1200).unwrap();
        let (rip, model) = ripped_toc(toc);
        let expected_id = rip.toc.musicbrainz().unwrap();
        let names = vec!["02 First.flac".to_owned(), "03 Second.flac".to_owned()];
        let about = About {
            album: None,
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let files = audio_files_for(&rip, &names, false);

        let log_text = log(&rip, &about, &names);
        assert!(log_text.contains("299   | Data"), "{log_text}");
        let log_layout = scanned_files(files.clone(), "a.log", log_text);
        assert_eq!(log_layout.disc_id, expected_id);
        assert_eq!(log_layout.leading_data, 1);
        assert_eq!(log_layout.tracks.len(), 2);

        let cue_text = cue(&rip, None, &names);
        assert!(
            cue_text.contains("REM RITORNEL_DATA_TRACK 1 0 299"),
            "{cue_text}"
        );
        let cue_layout = scanned_files(files, "a.cue", cue_text);
        assert_eq!(cue_layout.disc_id, expected_id);
        assert_eq!(cue_layout.leading_data, 1);
        assert_eq!(cue_layout.tracks.len(), 2);
    }

    #[test]
    fn single_file_image_embeds_flac_cuesheet_and_round_trips_layout() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("lib");
        let (mut rip, model) = ripped([0, 300, 700]);
        rip.barcode = Some("0123456789012".to_owned());
        let album = album();
        let about = About {
            album: Some(&album),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let opts = WriteOptions {
            gap_mode: GapMode::SingleFile,
            ..WriteOptions::default()
        };
        let outcome = write_with_options(&mut rip, &about, &library, &opts).unwrap();
        let image_name = format!("{}.flac", plain(&album.title));
        let image_path = outcome.folder.join(&image_name);
        assert!(image_path.exists());

        // Verify embedded FLAC CUESHEET block.
        let blocks = BlockList::open(&image_path).unwrap();
        let cs = blocks.get::<Cuesheet>().expect("embedded CUESHEET missing");
        assert!(cs.is_cdda());
        assert_eq!(cs.lead_in_samples(), Some(88_200));
        assert_eq!(cs.catalog_number().to_string(), "0123456789012");
        let tracks: Vec<_> = cs.tracks().collect();
        assert_eq!(tracks.len(), 4); // 3 audio tracks + lead-out
        assert_eq!(tracks[0].number, Some(1));
        assert_eq!(tracks[0].offset, 0);
        assert_eq!(tracks[1].number, Some(2));
        // SimDrive puts a 75-sector INDEX 00 pregap at sector 225 before Track 2 (300).
        assert_eq!(tracks[1].offset, 225 * SECTOR_SAMPLES as u64);
        assert_eq!(tracks[1].index_points.len(), 2);
        assert_eq!(tracks[1].index_points[0].number, 0);
        assert_eq!(tracks[1].index_points[0].offset, 0);
        assert_eq!(tracks[1].index_points[1].number, 1);
        assert_eq!(
            tracks[1].offset + tracks[1].index_points[1].offset,
            300 * SECTOR_SAMPLES as u64
        );
        assert!(tracks[1].pre_emphasis);
        assert_eq!(tracks[2].number, Some(3));
        assert_eq!(tracks[2].offset, 625 * SECTOR_SAMPLES as u64);
        assert_eq!(
            tracks[2].offset + tracks[2].index_points[1].offset,
            700 * SECTOR_SAMPLES as u64
        );
        assert_eq!(tracks[3].number, None); // lead-out 170
        assert_eq!(tracks[3].offset, 1200 * SECTOR_SAMPLES as u64);

        // The layout reader should recognize the single-file image.
        let image_file = AudioFile {
            item: SourceItemKey::from_raw(1),
            name: image_name,
            track: None,
            title: None,
            sectors: Some(1200),
            present: true,
        };
        let expected_id = rip.toc.musicbrainz().unwrap();
        let cue_layout = scanned_files(vec![image_file.clone()], "a.cue", outcome.cue_text.clone());
        assert_eq!(cue_layout.disc_id, expected_id);
        assert_eq!(cue_layout.whole_file, Some(SourceItemKey::from_raw(1)));

        let log_layout = scanned_files(vec![image_file], "a.log", outcome.log_text.clone());
        assert_eq!(log_layout.disc_id, expected_id);
        assert_eq!(log_layout.whole_file, Some(SourceItemKey::from_raw(1)));
    }

    #[test]
    fn gap_modes_prepend_and_leave_out_round_trip_layout() {
        for mode in [GapMode::Prepend, GapMode::LeaveOut] {
            let dir = tempfile::tempdir().unwrap();
            let library = dir.path().join("lib");
            let (mut rip, model) = ripped([0, 300, 700]);
            rip.tracks[1].gap = Some(225);
            let album = album();
            let about = About {
                album: Some(&album),
                cover: None,
                drive: &model,
                when: "2026-12-26 04:00 +00:00",
            };
            let opts = WriteOptions {
                gap_mode: mode,
                ..WriteOptions::default()
            };
            let outcome = write_with_options(&mut rip, &about, &library, &opts).unwrap();
            if mode == GapMode::LeaveOut {
                assert!(
                    outcome
                        .cue_text
                        .contains("REM RITORNEL_LAYOUT lossy-gaps-omitted")
                );
            }
            let files: Vec<AudioFile> = outcome
                .track_reports
                .iter()
                .enumerate()
                .map(|(i, rep)| {
                    let (s, e) = cue::track_file_range(&rip, i, mode).unwrap();
                    AudioFile {
                        item: SourceItemKey::from_raw(i as i64 + 1),
                        name: rep.file_name.clone(),
                        track: Some(u64::from(rep.track_number)),
                        title: None,
                        sectors: Some(u64::from(e - s)),
                        present: true,
                    }
                })
                .collect();
            let layout = scanned_files(files, "a.cue", outcome.cue_text);
            assert_eq!(layout.disc_id, rip.toc.musicbrainz().unwrap());
        }
    }

    #[test]
    fn multi_artist_and_replaygain_and_discogs_tags_are_accurate() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("lib");
        let (mut rip, model) = ripped([0, 300, 700]);
        let mut multi = album();
        multi.artist = Credit {
            text: "Orla Finch & The Lanterns".to_owned(),
            sort: "Finch, Orla & Lanterns, The".to_owned(),
            names: vec!["Orla Finch".to_owned(), "The Lanterns".to_owned()],
            ids: vec![
                "11111111-1111-4111-8111-111111111111".to_owned(),
                "11111111-1111-4111-8111-111111111112".to_owned(),
            ],
        };
        multi.songs[0].artist = multi.artist.clone();

        let about = About {
            album: Some(&multi),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let outcome =
            write_with_options(&mut rip, &about, &library, &WriteOptions::default()).unwrap();
        let flac_path = outcome.folder.join(&outcome.track_reports[0].file_name);
        let blocks = BlockList::open(&flac_path).unwrap();
        let vc = blocks.get::<VorbisComment>().unwrap();
        assert_eq!(
            vc.all("ALBUMARTISTS").collect::<Vec<_>>(),
            ["Orla Finch", "The Lanterns"]
        );
        assert_eq!(
            vc.all("ARTISTS").collect::<Vec<_>>(),
            ["Orla Finch", "The Lanterns"]
        );
        assert_eq!(vc.get("DISCSUBTITLE"), Some("Second Tide"));
        assert_eq!(vc.get("LABEL"), Some("Harbour Press"));
        assert_eq!(vc.get("CATALOGNUMBER"), Some("HAR-01"));
        assert_eq!(vc.get("GENRE"), Some("Folk"));
        assert_eq!(vc.get("ORIGINALYEAR"), Some("1999"));
        assert_eq!(vc.get("COMPOSER"), Some("O. Finch"));
        assert_eq!(
            vc.get("REPLAYGAIN_REFERENCE_LOUDNESS"),
            Some(replaygain::REFERENCE_LOUDNESS)
        );
        assert!(vc.get("REPLAYGAIN_TRACK_PEAK").is_some());
        assert!(vc.get("REPLAYGAIN_ALBUM_PEAK").is_some());
        assert_eq!(
            vc.get("MUSICBRAINZ_ALBUMID"),
            Some("44444444-4444-4444-8444-444444444444")
        );

        // Now verify Discogs Album emits ZERO MUSICBRAINZ_* tags and emits DISCOGS_RELEASE_ID.
        let mut discogs = album();
        discogs.source = MetadataSource::Discogs;
        discogs.release_id = "9876543".to_owned();
        let about_d = About {
            album: Some(&discogs),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let lib_d = dir.path().join("lib-discogs");
        let outcome_d =
            write_with_options(&mut rip, &about_d, &lib_d, &WriteOptions::default()).unwrap();
        let d_path = outcome_d.folder.join(&outcome_d.track_reports[0].file_name);
        let d_blocks = BlockList::open(&d_path).unwrap();
        let d_vc = d_blocks.get::<VorbisComment>().unwrap();
        assert_eq!(d_vc.get("DISCOGS_RELEASE_ID"), Some("9876543"));
        for entry in &d_vc.fields {
            let field = entry.split('=').next().unwrap_or_default();
            assert!(
                !field.to_ascii_uppercase().starts_with("MUSICBRAINZ_"),
                "unexpected MusicBrainz tag on Discogs album: {entry}"
            );
        }
    }

    #[test]
    fn wav_export_and_deemphasis_derivative_behavior() {
        let dir = tempfile::tempdir().unwrap();
        let (mut rip, model) = ripped([0, 300, 700]);
        let album = album();
        let about = About {
            album: Some(&album),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };

        // WAV output with default pre-emphasis preservation.
        let wav_opts = WriteOptions {
            output_format: OutputFormat::Wav,
            ..WriteOptions::default()
        };
        let wav_out =
            write_with_options(&mut rip, &about, &dir.path().join("wav"), &wav_opts).unwrap();
        assert!(wav_out.track_reports[1].file_name.ends_with(".wav"));
        assert!(!wav_out.track_reports[1].deemphasized);
        assert!(wav_out.cue_text.contains("FLAGS PRE"));

        // FLAC output with opt-in de-emphasis.
        let raw_md5_t2 = wav_out.track_reports[1].pcm_md5.clone();
        let deemph_opts = WriteOptions {
            deemphasize: true,
            ..WriteOptions::default()
        };
        let de_out =
            write_with_options(&mut rip, &about, &dir.path().join("de"), &deemph_opts).unwrap();
        assert!(de_out.track_reports[1].deemphasized);
        assert_ne!(de_out.track_reports[1].pcm_md5, raw_md5_t2);
        assert!(!de_out.cue_text.contains("FLAGS PRE"));
        let flac_t2 = de_out.folder.join(&de_out.track_reports[1].file_name);
        let vc = BlockList::open(&flac_t2)
            .unwrap()
            .get::<VorbisComment>()
            .unwrap()
            .clone();
        assert_eq!(vc.get("DEEMPHASIZED"), Some("1"));
        assert_eq!(vc.get("PRE_EMPHASIS"), None);
    }

    #[test]
    fn cover_magic_byte_validation_and_16_mib_skip_embedding() {
        let valid_png =
            b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x03\0\0\0\x02\x08\x02\0\0\0\x12\x16\xF1\x4D";
        // Claiming JPEG for PNG bytes is rejected.
        let spoofed = Cover {
            bytes: valid_png.to_vec(),
            mime: "image/jpeg".to_owned(),
        };
        assert!(validate_cover(&spoofed).is_err());

        // Bogus bytes claiming PNG are rejected.
        let bogus = Cover {
            bytes: b"not an image at all".to_vec(),
            mime: "image/png".to_owned(),
        };
        assert!(validate_cover(&bogus).is_err());

        // Oversized valid PNG (> 16 MiB) writes cover.png on disk and skips FLAC embedding.
        let mut oversized = valid_png.to_vec();
        oversized.resize(MAX_FLAC_PICTURE_BYTES + 1024, 0);
        let big_cover = Cover {
            bytes: oversized,
            mime: "image/png".to_owned(),
        };
        let dir = tempfile::tempdir().unwrap();
        let (mut rip, model) = ripped([0, 300, 700]);
        let album = album();
        let about = About {
            album: Some(&album),
            cover: Some(&big_cover),
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let out = write_with_options(
            &mut rip,
            &about,
            &dir.path().join("lib"),
            &WriteOptions::default(),
        )
        .unwrap();
        assert!(out.folder.join("cover.png").exists());
        assert!(out.log_text.contains("16,000,000 bytes"));
        assert!(out.log_text.contains("skipped FLAC embedding"));
        let flac_path = out.folder.join(&out.track_reports[0].file_name);
        let blocks = BlockList::open(&flac_path).unwrap();
        assert!(blocks.get::<Picture>().is_none());
    }

    #[test]
    fn retry_leaves_markerless_stage_untouched() {
        let library = tempfile::tempdir().unwrap();
        let (mut rip, model) = ripped([0, 300, 700]);
        let about = About {
            album: None,
            cover: None,
            drive: &model,
            when: "2026-12-26",
        };
        let opts = WriteOptions {
            rip_id: Some("rip_retry".to_owned()),
            library_id: Some("lib-main".to_owned()),
            output_format: OutputFormat::Wav,
            ..WriteOptions::default()
        };
        let first = stage_to_dir(&mut rip, &about, library.path(), &opts).unwrap();
        let orphan = first.stage_dir().to_owned();
        fs::remove_file(orphan.join(STAGE_MARKER_FILE)).unwrap();
        first.disarm();
        let retry = stage_to_dir(&mut rip, &about, library.path(), &opts).unwrap();
        assert_ne!(retry.stage_dir(), orphan);
        assert!(orphan.is_dir());
        assert!(!orphan.join(STAGE_MARKER_FILE).exists());
        let bytes = fs::read(retry.stage_dir().join(STAGE_MARKER_FILE)).unwrap();
        let marker: StageMarker = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(marker.rip_id, "rip_retry");
        assert_eq!(marker.library_id, "lib-main");
    }

    #[test]
    fn ownership_marked_stage_and_exclusive_rename_collision_handling() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("rips");
        let (mut rip, model) = ripped([0, 300, 700]);
        let album = album();
        let about = About {
            album: Some(&album),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let opts = WriteOptions {
            rip_id: Some("rip-test-01".to_owned()),
            library_id: Some("lib-main".to_owned()),
            ..WriteOptions::default()
        };

        // Stage cleanup needs a nonempty library ID to identify the owner.
        let empty_lib_opts = WriteOptions {
            rip_id: Some("rip-empty-lib".to_owned()),
            library_id: Some(String::new()),
            ..WriteOptions::default()
        };
        assert_eq!(
            stage_to_dir(&mut rip, &about, &library, &empty_lib_opts)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // Stage first and verify `.ritornel-stage.json` schema and exclusion from artifacts.
        let staged = stage_to_dir(&mut rip, &about, &library, &opts).unwrap();
        let suffix = staged
            .stage_dir()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix(".ritornel-stage-rip-test-01-")
            .unwrap();
        assert!(!suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(
            staged
                .outcome()
                .artifacts
                .iter()
                .all(|a| a.rel_path != STAGE_MARKER_FILE)
        );
        let marker_bytes = fs::read(staged.stage_dir().join(STAGE_MARKER_FILE)).unwrap();
        let marker: StageMarker = serde_json::from_slice(&marker_bytes).unwrap();
        assert_eq!(marker.schema_version, 1);
        assert_eq!(marker.rip_id, "rip-test-01");
        assert_eq!(marker.library_id, "lib-main");

        let exact_dest = next_free_destination(&library.join(staged.target_rel())).unwrap();
        assert_eq!(exact_dest, library.join(folder(&rip, Some(&album))));
        let first = staged.publish_to(&exact_dest).unwrap();
        assert_eq!(first.folder, exact_dest);
        assert!(!first.folder.join(STAGE_MARKER_FILE).exists());
        assert_eq!(fs::read_dir(&first.folder).unwrap().count(), 5);

        // Direct `publish_staged_dir` to an existing destination returns AlreadyExists
        // (never silently picking `(2)` behind a caller's journal!) and preserves stage marker.
        let staged_dup = stage_to_dir(
            &mut rip,
            &about,
            &library,
            &WriteOptions {
                rip_id: Some("rip-test-dup".to_owned()),
                library_id: Some("lib-main".to_owned()),
                ..WriteOptions::default()
            },
        )
        .unwrap();
        let dup_err = publish_staged_dir(staged_dup.stage_dir(), &exact_dest).unwrap_err();
        assert_eq!(dup_err.kind(), io::ErrorKind::AlreadyExists);
        assert!(staged_dup.stage_dir().join(STAGE_MARKER_FILE).exists());
        let next_free = next_free_destination(&exact_dest).unwrap();
        assert!(
            next_free.ends_with("Disc 2 (2)"),
            "expected next free (2), got {}",
            next_free.display()
        );
        staged_dup.abort();

        // Standalone `write_with_options` retries to `(2)` and writes non-empty marker.
        let opts2 = WriteOptions {
            rip_id: Some("rip-test-02".to_owned()),
            ..WriteOptions::default()
        };
        let second = write_with_options(&mut rip, &about, &library, &opts2).unwrap();
        assert!(
            second.folder.ends_with("Disc 2 (2)"),
            "expected collision copy (2), got {}",
            second.folder.display()
        );
        assert!(!second.folder.join(STAGE_MARKER_FILE).exists());
        assert!(first.folder.exists());
    }

    #[test]
    fn plain_and_folder_sanitization_edge_cases() {
        let (rip, _) = ripped([0, 300, 700]);
        let mut alb = album();
        assert_eq!(
            folder(&rip, Some(&alb)),
            Path::new("Orla Finch/Is It- 'Tides'_ (1999)/Disc 2")
        );
        // Empty / non-4-digit dates never emit `()`.
        alb.first_date = Some("  ".to_owned());
        alb.date = Some("".to_owned());
        alb.discs = 1;
        assert_eq!(
            folder(&rip, Some(&alb)),
            Path::new("Orla Finch/Is It- 'Tides'_")
        );

        assert_eq!(plain("...And Out"), "_And Out");
        assert_eq!(plain("..hidden"), "_hidden");
        assert_eq!(plain("foo . "), "foo");
        assert_eq!(plain("Fin..."), "Fin");
        for device in [
            "Con",
            "aux.",
            "NUL.x",
            "Com1",
            "COM¹",
            "com².wav",
            "LPT³",
            "lpt¹.flac",
        ] {
            assert!(plain(device).starts_with('_'), "{device}");
        }
        assert_eq!(plain("Confetti"), "Confetti");
        assert_eq!(plain(" . "), "_");
        assert_eq!(plain("..."), "_");
        assert!(plain(&"é".repeat(300)).len() <= 180);
    }

    #[test]
    fn file_that_does_not_read_back_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.flac");
        let audio = bytes(&synth_audio(20));
        encode_file(&audio, &[], None, None, &path, &WriteOptions::default()).unwrap();
        let orig_md5 = read_flac_streaminfo_md5(&path).unwrap();
        let (orig_crc, decoded_md5) = decode_audio_digests(&path, OutputFormat::Flac).unwrap();
        assert_eq!(orig_md5, decoded_md5);
        assert_eq!(orig_crc, crc32fast::hash(&audio));

        let mut raw = fs::read(&path).unwrap();
        let mid = raw.len() / 2;
        raw[mid] ^= 0x10;
        fs::write(&path, raw).unwrap();
        assert_ne!(
            decode_audio_digests(&path, OutputFormat::Flac).ok(),
            Some((orig_crc, orig_md5))
        );
    }

    #[test]
    fn compilation_naming_and_cue_flags_and_injection_safety() {
        let (mut rip, model) = ripped([0, 300, 700]);
        rip.tracks[1].dcp = true;
        rip.tracks[1].four_channel = true;
        let mut comp = album();
        comp.artist = Credit::single("Various Artists");
        comp.songs[0].artist = Credit::single("Artist A");
        comp.songs[0].title = "First\nFILE \"injected.wav\" WAVE".to_owned();
        comp.songs[1].artist = Credit::single("Artist B");
        comp.songs[2].artist = Credit::single("Artist C");

        let dir = tempfile::tempdir().unwrap();
        let about = About {
            album: Some(&comp),
            cover: None,
            drive: &model,
            when: "2026-12-26 04:00 +00:00",
        };
        let out = write_with_options(
            &mut rip,
            &about,
            &dir.path().join("lib"),
            &WriteOptions::default(),
        )
        .unwrap();
        assert!(out.track_reports[1].file_name.starts_with("02 Artist B - "));
        assert!(out.cue_text.contains("FLAGS PRE DCP 4CH"));
        assert!(
            !out.cue_text
                .lines()
                .any(|l| l.trim_start().starts_with("FILE \"injected.wav\"")),
            "{}",
            out.cue_text
        );
        let flac_path = out.folder.join(&out.track_reports[0].file_name);
        let vc = BlockList::open(&flac_path)
            .unwrap()
            .get::<VorbisComment>()
            .unwrap()
            .clone();
        assert_eq!(vc.get("COMPILATION"), Some("1"));
    }

    #[test]
    fn partial_rip_maps_exact_song_metadata_and_rejects_single_file_and_unripped_prepend() {
        let starts = [0_u32, 300, 700];
        let entries: Vec<Entry> = (1_u8..)
            .zip(starts)
            .map(|(number, start)| Entry {
                number,
                start,
                data: false,
                pre_emphasis: false,
            })
            .collect();
        let toc = DiscToc::checked(entries, 1200).unwrap();
        let audio = synth_audio(1200);
        let extras = Extras {
            c2: true,
            subcode: true,
        };
        let mut drive = SimDrive::new(toc.clone(), audio.clone(), 0, extras);
        let mut partial_13 = rip(
            &mut drive,
            &toc,
            Options {
                cache: 0,
                selected_tracks: Some(vec![1, 3]),
                ..Options::default()
            },
            &Known::default(),
            &mut |_| None,
            &mut Quiet,
        )
        .unwrap();
        assert!(partial_13.partial);
        assert_eq!(partial_13.tracks.len(), 2);

        let mut alb = album();
        alb.songs[0].title = "First Song".to_owned();
        alb.songs[1].title = "Second Song".to_owned();
        alb.songs[2].title = "Third Song".to_owned();
        alb.songs[2].isrcs = vec!["GBXYZ9900003".to_owned()];

        let dir = tempfile::tempdir().unwrap();
        let about = About {
            album: Some(&alb),
            cover: None,
            drive: drive.model(),
            when: "2026-12-26 04:00 +00:00",
        };

        // SingleFile and Prepend (missing track 2) must fail with InvalidInput.
        assert_eq!(
            write_with_options(
                &mut partial_13,
                &about,
                &dir.path().join("sf"),
                &WriteOptions {
                    gap_mode: GapMode::SingleFile,
                    ..WriteOptions::default()
                },
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            write_with_options(
                &mut partial_13,
                &about,
                &dir.path().join("prep"),
                &WriteOptions {
                    gap_mode: GapMode::Prepend,
                    ..WriteOptions::default()
                },
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput
        );

        // Append writes tracks [1, 3] with Track 3 mapped to song[2] (NOT song[1]!).
        let out = write_with_options(
            &mut partial_13,
            &about,
            &dir.path().join("lib13"),
            &WriteOptions::default(),
        )
        .unwrap();
        assert_eq!(out.track_reports.len(), 2);
        assert_eq!(out.track_reports[0].file_name, "01 First Song.flac");
        assert_eq!(out.track_reports[1].file_name, "03 Third Song.flac");
        assert!(out.cue_text.contains("REM RITORNEL_PARTIAL true"));
        assert!(out.cue_text.contains("TITLE \"Third Song\""));
        assert!(!out.cue_text.contains("TITLE \"Second Song\""));
        assert!(out.log_text.contains("GBXYZ9900003"));

        let t3_blocks = BlockList::open(out.folder.join("03 Third Song.flac")).unwrap();
        let t3_vc = t3_blocks.get::<VorbisComment>().unwrap();
        assert_eq!(t3_vc.get("TITLE"), Some("Third Song"));
        assert_eq!(t3_vc.get("TRACKNUMBER"), Some("3"));
        assert_eq!(t3_vc.get("TRACKTOTAL"), Some("3"));

        // Selecting Track 2 alone must emit NO fictitious PREGAP and TRACKTOTAL=3.
        let mut drive2 = SimDrive::new(toc.clone(), audio, 0, extras);
        let mut partial_2 = rip(
            &mut drive2,
            &toc,
            Options {
                cache: 0,
                selected_tracks: Some(vec![2]),
                ..Options::default()
            },
            &Known::default(),
            &mut |_| None,
            &mut Quiet,
        )
        .unwrap();
        let about2 = About {
            album: Some(&alb),
            cover: None,
            drive: drive2.model(),
            when: "2026-12-26 04:00 +00:00",
        };
        let out2 = write_with_options(
            &mut partial_2,
            &about2,
            &dir.path().join("lib2"),
            &WriteOptions::default(),
        )
        .unwrap();
        assert!(out2.cue_text.contains("REM RITORNEL_PARTIAL true"));
        assert!(
            !out2.cue_text.contains("PREGAP"),
            "unexpected fictitious PREGAP in partial Track 2 CUE:\n{}",
            out2.cue_text
        );
        let t2_blocks = BlockList::open(out2.folder.join("02 Second Song.flac")).unwrap();
        let t2_vc = t2_blocks.get::<VorbisComment>().unwrap();
        assert_eq!(t2_vc.get("TITLE"), Some("Second Song"));
        assert_eq!(t2_vc.get("TRACKNUMBER"), Some("2"));
        assert_eq!(t2_vc.get("TRACKTOTAL"), Some("3"));
    }

    #[test]
    fn single_file_silent_initial_pregap_embeds_cuesheet_and_mixed_mode_flac_errors() {
        let dir = tempfile::tempdir().unwrap();

        // Disc with silent initial pregap (200 zeroed sectors before Track 1).
        let entries = vec![
            Entry {
                number: 1,
                start: 200,
                data: false,
                pre_emphasis: false,
            },
            Entry {
                number: 2,
                start: 500,
                data: false,
                pre_emphasis: false,
            },
            Entry {
                number: 3,
                start: 900,
                data: false,
                pre_emphasis: false,
            },
        ];
        let toc = DiscToc::checked(entries, 1200).unwrap();
        let mut audio = synth_audio(1200);
        // Zero sectors 0..200 so `rip.hidden` is None (silent initial pregap).
        for sample in audio.iter_mut().take(200 * SECTOR_SAMPLES) {
            *sample = 0;
        }
        let mut drive = SimDrive::new(
            toc.clone(),
            audio,
            0,
            Extras {
                c2: true,
                subcode: true,
            },
        );
        let mut ripped = rip(
            &mut drive,
            &toc,
            Options {
                cache: 0,
                ..Options::default()
            },
            &Known::default(),
            &mut |_| None,
            &mut Quiet,
        )
        .unwrap();
        assert!(ripped.hidden.is_none());

        let about = About {
            album: None,
            cover: None,
            drive: drive.model(),
            when: "2026-12-26 04:00 +00:00",
        };
        let sf_opts = WriteOptions {
            gap_mode: GapMode::SingleFile,
            ..WriteOptions::default()
        };
        let out =
            write_with_options(&mut ripped, &about, &dir.path().join("sf"), &sf_opts).unwrap();
        assert!(
            out.cue_text.contains("INDEX 00 00:00:00"),
            "{}",
            out.cue_text
        );
        assert!(
            out.cue_text.contains("INDEX 01 00:02:50"),
            "{}",
            out.cue_text
        );

        let image_path = out.folder.join("Unknown album.flac");
        let blocks = BlockList::open(&image_path).unwrap();
        let cs = blocks.get::<Cuesheet>().expect("embedded CUESHEET missing");
        assert!(cs.is_cdda());
        assert_eq!(cs.lead_in_samples(), Some(88_200));
        let tracks: Vec<_> = cs.tracks().collect();
        assert_eq!(tracks[0].number, Some(1));
        assert_eq!(tracks[0].offset, 0);
        assert_eq!(tracks[0].index_points.len(), 2);
        assert_eq!(tracks[0].index_points[0].number, 0);
        assert_eq!(tracks[0].index_points[0].offset, 0);
        assert_eq!(tracks[0].index_points[1].number, 1);
        assert_eq!(
            tracks[0].index_points[1].offset,
            200 * SECTOR_SAMPLES as u64
        );

        // Mixed-Mode SingleFile FLAC must NOT silently swallow build_flac_cuesheet errors.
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
        let (mut mm_rip, mm_model) = ripped_toc(mm_toc);
        let mm_about = About {
            album: None,
            cover: None,
            drive: &mm_model,
            when: "2026-12-26 04:00 +00:00",
        };
        let mm_err = write_with_options(
            &mut mm_rip,
            &mm_about,
            &dir.path().join("mm-flac"),
            &sf_opts,
        )
        .unwrap_err();
        assert_eq!(mm_err.kind(), io::ErrorKind::InvalidInput);

        // Mixed-Mode SingleFile WAV (no FLAC CUESHEET) succeeds cleanly.
        let wav_sf = WriteOptions {
            output_format: OutputFormat::Wav,
            gap_mode: GapMode::SingleFile,
            ..WriteOptions::default()
        };
        let mm_wav =
            write_with_options(&mut mm_rip, &mm_about, &dir.path().join("mm-wav"), &wav_sf)
                .unwrap();
        assert!(mm_wav.folder.join("Unknown album.wav").exists());
    }

    #[test]
    fn manual_and_cdtext_albums_emit_no_musicbrainz_tags() {
        let dir = tempfile::tempdir().unwrap();
        let (mut rip, model) = ripped([0, 300, 700]);
        for source in [MetadataSource::Manual, MetadataSource::CdText] {
            let mut alb = album();
            alb.source = source;
            let about = About {
                album: Some(&alb),
                cover: None,
                drive: &model,
                when: "2026-12-26 04:00 +00:00",
            };
            let lib = dir.path().join(format!("lib-{source:?}"));
            let out = write_with_options(&mut rip, &about, &lib, &WriteOptions::default()).unwrap();
            let flac_path = out.folder.join(&out.track_reports[0].file_name);
            let blocks = BlockList::open(&flac_path).unwrap();
            let vc = blocks.get::<VorbisComment>().unwrap();
            for entry in &vc.fields {
                let field = entry.split('=').next().unwrap_or_default();
                assert!(
                    !field.to_ascii_uppercase().starts_with("MUSICBRAINZ_"),
                    "unexpected MusicBrainz tag on {source:?} album: {entry}"
                );
            }
        }
    }
}
