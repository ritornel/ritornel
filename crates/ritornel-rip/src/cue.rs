//! CUE sheet generation (multi-file and single-file image) and embedded FLAC
//! `CUESHEET` metadata block builder.

use std::fmt::Write as _;
use std::num::NonZero;

use flac_codec::metadata::Cuesheet;
use flac_codec::metadata::contiguous::Contiguous;
use flac_codec::metadata::cuesheet::{
    CDDAOffset, Digit, ISRC, Index, IndexVec, LeadOutCDDA, TrackCDDA,
};
use serde::{Deserialize, Serialize};

use crate::album::{Album, MetadataSource, Song};
use crate::cdtext;
use crate::extract::{Rip, Track};
use crate::toc::{DiscToc, SECTOR_SAMPLES, msf};

/// CD-DA standard lead-in duration: 2 seconds (88,200 stereo samples).
const CDDA_LEAD_IN_SAMPLES: u64 = 44_100 * 2;

/// How inter-track pre-gaps (`INDEX 00`) and track files are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum GapMode {
    /// Default EAC noncompliant layout: Track N's `INDEX 00` gap is appended
    /// to the end of Track N-1's file; HTOA is written to `00 Hidden track`.
    #[default]
    Append,
    /// Track N's `INDEX 00` gap is prepended to the start of Track N's file.
    Prepend,
    /// Gaps are omitted from audio files and declared via `PREGAP` directives.
    LeaveOut,
    /// Entire audio program written to one image file with disc-relative times.
    SingleFile,
}

/// Options controlling CUE sheet generation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CueOptions<'a> {
    pub gap_mode: GapMode,
    /// Filename of the separate HTOA file (used in [`GapMode::Append`]).
    pub hidden_name: Option<&'a str>,
    /// Filename of the whole-disc image file (used in [`GapMode::SingleFile`]).
    pub image_name: Option<&'a str>,
    /// True when pre-emphasis tracks had de-emphasis applied to output PCM
    /// (suppresses `FLAGS PRE` on the de-emphasized derivative).
    pub deemphasize: bool,
}

/// Quotes a CUE string safely, stripping control characters and newlines and
/// replacing `"` with `'` so malformed tags or CD-Text cannot inject directives.
pub fn quote(text: &str) -> String {
    let clean: String = text
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == '"' { '\'' } else { c })
        .collect();
    format!("\"{clean}\"")
}

/// Sanitizes an unquoted single-line CUE token (strips control characters and
/// trims whitespace).
fn clean_token(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Whether `text` is a valid 13-digit CD-DA Media Catalog Number (UPC/EAN).
pub fn is_valid_catalog(text: &str) -> bool {
    text.len() == 13 && text.bytes().all(|b| b.is_ascii_digit())
}

/// Whether `text` is a valid 12-character ISRC (without hyphens).
fn clean_isrc(text: &str) -> Option<String> {
    let compact: String = text
        .chars()
        .filter(|c| !c.is_control() && *c != '-' && !c.is_whitespace())
        .collect();
    let bytes = compact.as_bytes();
    if bytes.len() != 12 {
        return None;
    }
    let valid = bytes
        .get(0..2)
        .is_some_and(|s| s.iter().all(u8::is_ascii_alphabetic))
        && bytes
            .get(2..5)
            .is_some_and(|s| s.iter().all(u8::is_ascii_alphanumeric))
        && bytes
            .get(5..12)
            .is_some_and(|s| s.iter().all(u8::is_ascii_digit));
    valid.then(|| compact.to_ascii_uppercase())
}

/// One data track's inclusive sector span for `REM RITORNEL_DATA_TRACK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DataTrackRow {
    pub(crate) number: u8,
    pub(crate) start: u32,
    pub(crate) last: u32,
}

/// Computes every data track's inclusive sector span in `toc`, split into
/// leading (Session 1 before audio) and trailing (after audio) runs.
pub(crate) fn data_track_rows(toc: &DiscToc) -> (Vec<DataTrackRow>, Vec<DataTrackRow>) {
    let mut leading = Vec::new();
    let mut trailing = Vec::new();
    let mut seen_audio = false;
    for (idx, entry) in toc.entries.iter().enumerate() {
        if !entry.data {
            seen_audio = true;
            continue;
        }
        let end = toc
            .entries
            .get(idx + 1)
            .map_or(toc.lead_out, |next| next.start);
        if end <= entry.start {
            continue;
        }
        let row = DataTrackRow {
            number: entry.number,
            start: entry.start,
            last: end - 1,
        };
        if seen_audio {
            trailing.push(row);
        } else {
            leading.push(row);
        }
    }
    (leading, trailing)
}

/// Returns the 0-based audio track index of `track_number` within
/// `rip.toc.audio()`, preserving exact metadata alignment even on partial rips.
pub(crate) fn audio_index(rip: &Rip, track_number: u8) -> Option<usize> {
    rip.toc
        .audio()
        .iter()
        .position(|(entry, _)| entry.number == track_number)
}

/// Returns the [`Song`] corresponding to physical audio track `track_number`.
pub(crate) fn song_for_track<'a>(
    rip: &Rip,
    album: Option<&'a Album>,
    track_number: u8,
) -> Option<&'a Song> {
    let idx = audio_index(rip, track_number)?;
    album?.songs.get(idx)
}

/// Returns the physical track number of the disc's first audio track.
pub(crate) fn first_audio_track_number(rip: &Rip) -> Option<u8> {
    rip.toc.audio().first().map(|(entry, _)| entry.number)
}

/// Validated pre-gap start sector for track index `at` (`at > 0`), lying
/// strictly before `track.entry.start` and within the immediately preceding
/// ripped track (never spanning an unripped track on partial rips).
pub(crate) fn valid_gap(rip: &Rip, at: usize) -> Option<u32> {
    let track = rip.tracks.get(at)?;
    let prev = at.checked_sub(1).and_then(|i| rip.tracks.get(i))?;
    if prev.end != track.entry.start {
        return None;
    }
    track
        .gap
        .filter(|&g| g >= prev.entry.start && g < track.entry.start)
}

/// Computes the inclusive-start, exclusive-end sector range written for audio
/// track index `at` under `mode`.
pub(crate) fn track_file_range(rip: &Rip, at: usize, mode: GapMode) -> Option<(u32, u32)> {
    let track = rip.tracks.get(at)?;
    let next_gap = valid_gap(rip, at + 1);
    let is_first_audio = Some(track.entry.number) == first_audio_track_number(rip);
    match mode {
        GapMode::Append => Some((track.entry.start, track.end)),
        GapMode::Prepend => {
            let start = if at == 0 {
                if rip.hidden.is_some() && is_first_audio {
                    0
                } else {
                    track.entry.start
                }
            } else {
                valid_gap(rip, at).unwrap_or(track.entry.start)
            };
            let end = next_gap.unwrap_or(track.end);
            Some((start, end))
        }
        GapMode::LeaveOut => {
            let end = next_gap.unwrap_or(track.end);
            Some((track.entry.start, end))
        }
        GapMode::SingleFile => None,
    }
}

/// Computes the sector range `[start, end)` of the whole-disc image in
/// [`GapMode::SingleFile`].
///
/// For discs with no leading data tracks (`leading_data == 0`), the image
/// starts at sector `0` even when Track 1's pregap is silent (`hidden` is
/// `None`) so Track 1's absolute `INDEX 01` offset is preserved verbatim.
pub(crate) fn single_file_range(rip: &Rip) -> Option<(u32, u32)> {
    if rip.partial {
        return None;
    }
    let first = rip.tracks.first()?;
    let last = rip.tracks.last()?;
    let (leading_data, _) = data_track_rows(&rip.toc);
    let start = if leading_data.is_empty() {
        0
    } else {
        first.entry.start
    };
    (last.end > start).then_some((start, last.end))
}

/// Formats a complete, injection-safe CUE sheet for `rip` in the requested
/// [`GapMode`].
pub fn format_cue(
    rip: &Rip,
    album: Option<&Album>,
    names: &[String],
    options: &CueOptions<'_>,
) -> String {
    let mut text = String::new();
    let out = &mut text;

    let cd_text = rip.cd_text_raw.as_deref().and_then(cdtext::parse);

    // Header REM metadata.
    if let Some(genre) = album
        .and_then(|a| a.genres.first())
        .map(String::as_str)
        .or_else(|| cd_text.as_ref().and_then(|ct| ct.genre.as_deref()))
    {
        let clean = clean_token(genre);
        if !clean.is_empty() {
            let _ = writeln!(out, "REM GENRE {}", quote(&clean));
        }
    }
    if let Some(date) = album.and_then(|a| a.date.as_deref().or(a.first_date.as_deref())) {
        let clean = clean_token(date);
        if !clean.is_empty() {
            let _ = writeln!(out, "REM DATE {clean}");
        }
    }
    let _ = writeln!(out, "REM DISCID {:08X}", rip.toc.cddb());
    let _ = writeln!(
        out,
        "REM COMMENT {}",
        quote(&format!("Ritornel {}", env!("CARGO_PKG_VERSION")))
    );
    if let Some(album) = album {
        if album.disc > 0 {
            let _ = writeln!(out, "REM DISCNUMBER {}", album.disc);
        }
        if album.discs > 0 {
            let _ = writeln!(out, "REM TOTALDISCS {}", album.discs);
        }
    }
    let ar = rip.toc.accurate_rip();
    let _ = writeln!(
        out,
        "REM ACCURATERIPID {:03}-{:08x}-{:08x}-{:08x}",
        ar.tracks, ar.id1, ar.id2, ar.cddb
    );
    if album.is_some_and(|a| a.source == MetadataSource::MusicBrainz)
        && let Some(mb_id) = rip.toc.musicbrainz()
    {
        let _ = writeln!(out, "REM MUSICBRAINZ_DISCID {mb_id}");
    }
    if options.gap_mode == GapMode::LeaveOut {
        let _ = writeln!(out, "REM RITORNEL_LAYOUT lossy-gaps-omitted");
    }
    if rip.partial {
        let _ = writeln!(out, "REM RITORNEL_PARTIAL true");
    }

    let first_audio_num = first_audio_track_number(rip);
    let (leading_data, trailing_data) = data_track_rows(&rip.toc);
    let leading_data_end = leading_data
        .last()
        .map_or(0, |row| row.last.saturating_add(1));
    for row in &leading_data {
        let _ = writeln!(
            out,
            "REM RITORNEL_DATA_TRACK {} {} {}",
            row.number, row.start, row.last
        );
    }

    // CATALOG: valid 13-digit MCN/UPC only.
    let catalog = rip
        .barcode
        .as_deref()
        .filter(|b| is_valid_catalog(b))
        .or_else(|| {
            album
                .and_then(|a| a.barcode.as_deref())
                .filter(|b| is_valid_catalog(b))
        });
    if let Some(mcn) = catalog {
        let _ = writeln!(out, "CATALOG {mcn}");
    }

    if let Some(album) = album {
        if !album.artist.text.is_empty() {
            let _ = writeln!(out, "PERFORMER {}", quote(&album.artist.text));
        }
        if !album.title.is_empty() {
            let _ = writeln!(out, "TITLE {}", quote(&album.title));
        }
    } else if let Some(ct) = &cd_text {
        if let Some(perf) = &ct.performer {
            let _ = writeln!(out, "PERFORMER {}", quote(perf));
        }
        if let Some(title) = &ct.title {
            let _ = writeln!(out, "TITLE {}", quote(title));
        }
    }
    if let Some(writer) = cd_text
        .as_ref()
        .and_then(|ct| ct.songwriter.as_deref().or(ct.composer.as_deref()))
        && !writer.trim().is_empty()
    {
        let _ = writeln!(out, "SONGWRITER {}", quote(writer));
    }

    let write_track_header = |out: &mut String, track: &Track| {
        let _ = writeln!(out, "  TRACK {:02} AUDIO", track.entry.number);
        let ct_track = cd_text
            .as_ref()
            .and_then(|ct| ct.tracks.iter().find(|t| t.number == track.entry.number));
        let song = song_for_track(rip, album, track.entry.number);
        if let Some(song) = song {
            let _ = writeln!(out, "    TITLE {}", quote(&song.title));
            if !song.artist.text.is_empty() {
                let _ = writeln!(out, "    PERFORMER {}", quote(&song.artist.text));
            }
            if let Some(composer) = song.composer.as_deref().or_else(|| {
                ct_track.and_then(|t| t.songwriter.as_deref().or(t.composer.as_deref()))
            }) && !composer.trim().is_empty()
            {
                let _ = writeln!(out, "    SONGWRITER {}", quote(composer));
            }
        } else if let Some(ct_t) = ct_track {
            if let Some(title) = &ct_t.title {
                let _ = writeln!(out, "    TITLE {}", quote(title));
            }
            if let Some(perf) = &ct_t.performer {
                let _ = writeln!(out, "    PERFORMER {}", quote(perf));
            }
            if let Some(writer) = ct_t.songwriter.as_deref().or(ct_t.composer.as_deref()) {
                let _ = writeln!(out, "    SONGWRITER {}", quote(writer));
            }
        }
        let isrc = track
            .isrc
            .as_deref()
            .and_then(clean_isrc)
            .or_else(|| {
                song.and_then(|s| s.isrcs.first())
                    .and_then(|s| clean_isrc(s))
            })
            .or_else(|| {
                ct_track
                    .and_then(|t| t.isrc.as_deref())
                    .and_then(clean_isrc)
            });
        if let Some(isrc) = isrc {
            let _ = writeln!(out, "    ISRC {isrc}");
        }
        let mut flags: Vec<&'static str> = Vec::new();
        if track.pre_emphasis && !options.deemphasize {
            flags.push("PRE");
        }
        if track.dcp {
            flags.push("DCP");
        }
        if track.four_channel {
            flags.push("4CH");
        }
        if !flags.is_empty() {
            let _ = writeln!(out, "    FLAGS {}", flags.join(" "));
        }
    };

    let is_disc_first_audio = |track: &Track| Some(track.entry.number) == first_audio_num;

    match options.gap_mode {
        GapMode::Append => {
            if rip.hidden.is_some()
                && let Some(first) = rip.tracks.first()
                && is_disc_first_audio(first)
            {
                let hidden = options.hidden_name.unwrap_or("00 Hidden track.flac");
                let _ = writeln!(out, "FILE {} WAVE", quote(hidden));
                write_track_header(out, first);
                let _ = writeln!(out, "    INDEX 00 00:00:00");
            }
            for (at, (track, name)) in rip.tracks.iter().zip(names).enumerate() {
                let _ = writeln!(out, "FILE {} WAVE", quote(name));
                let begun = if at == 0 {
                    rip.hidden.is_some() && is_disc_first_audio(track)
                } else {
                    valid_gap(rip, at).is_some()
                };
                if !begun {
                    write_track_header(out, track);
                    if at == 0
                        && is_disc_first_audio(track)
                        && let Some(pregap) = track.entry.start.checked_sub(leading_data_end)
                        && pregap > 0
                    {
                        let _ = writeln!(out, "    PREGAP {}", msf(pregap));
                    }
                }
                let _ = writeln!(out, "    INDEX 01 00:00:00");
                let next_gap = valid_gap(rip, at + 1);
                let upper = next_gap.unwrap_or(track.end);
                for &(index, sector) in &track.indexes {
                    if index >= 2
                        && sector > track.entry.start
                        && sector < upper
                        && let Some(within) = sector.checked_sub(track.entry.start)
                    {
                        let _ = writeln!(out, "    INDEX {index:02} {}", msf(within));
                    }
                }
                if let Some(next) = rip.tracks.get(at + 1)
                    && let Some(gap) = next_gap
                    && let Some(within) = gap.checked_sub(track.entry.start)
                {
                    write_track_header(out, next);
                    let _ = writeln!(out, "    INDEX 00 {}", msf(within));
                }
            }
        }
        GapMode::Prepend => {
            for (at, (track, name)) in rip.tracks.iter().zip(names).enumerate() {
                let Some((file_start, file_end)) = track_file_range(rip, at, GapMode::Prepend)
                else {
                    continue;
                };
                let _ = writeln!(out, "FILE {} WAVE", quote(name));
                write_track_header(out, track);
                if file_start < track.entry.start {
                    let _ = writeln!(out, "    INDEX 00 00:00:00");
                    let _ = writeln!(out, "    INDEX 01 {}", msf(track.entry.start - file_start));
                } else {
                    if at == 0
                        && is_disc_first_audio(track)
                        && let Some(pregap) = track.entry.start.checked_sub(leading_data_end)
                        && pregap > 0
                    {
                        let _ = writeln!(out, "    PREGAP {}", msf(pregap));
                    }
                    let _ = writeln!(out, "    INDEX 01 00:00:00");
                }
                for &(index, sector) in &track.indexes {
                    if index >= 2
                        && sector > track.entry.start
                        && sector < file_end
                        && let Some(within) = sector.checked_sub(file_start)
                    {
                        let _ = writeln!(out, "    INDEX {index:02} {}", msf(within));
                    }
                }
            }
        }
        GapMode::LeaveOut => {
            for (at, (track, name)) in rip.tracks.iter().zip(names).enumerate() {
                let Some((_, file_end)) = track_file_range(rip, at, GapMode::LeaveOut) else {
                    continue;
                };
                let _ = writeln!(out, "FILE {} WAVE", quote(name));
                write_track_header(out, track);
                let omitted_gap = if at == 0 {
                    if is_disc_first_audio(track) {
                        track.entry.start.saturating_sub(leading_data_end)
                    } else {
                        0
                    }
                } else {
                    valid_gap(rip, at).map_or(0, |g| track.entry.start.saturating_sub(g))
                };
                if omitted_gap > 0 {
                    let _ = writeln!(out, "    PREGAP {}", msf(omitted_gap));
                }
                let _ = writeln!(out, "    INDEX 01 00:00:00");
                for &(index, sector) in &track.indexes {
                    if index >= 2
                        && sector > track.entry.start
                        && sector < file_end
                        && let Some(within) = sector.checked_sub(track.entry.start)
                    {
                        let _ = writeln!(out, "    INDEX {index:02} {}", msf(within));
                    }
                }
            }
        }
        GapMode::SingleFile => {
            let image_start = single_file_range(rip).map_or(0, |(start, _)| start);
            let image_name = options
                .image_name
                .or_else(|| names.first().map(String::as_str))
                .unwrap_or("Album.flac");
            let _ = writeln!(out, "FILE {} WAVE", quote(image_name));
            for (at, track) in rip.tracks.iter().enumerate() {
                write_track_header(out, track);
                if at == 0 {
                    if track.entry.start > image_start {
                        let _ = writeln!(out, "    INDEX 00 00:00:00");
                        let _ =
                            writeln!(out, "    INDEX 01 {}", msf(track.entry.start - image_start));
                    } else {
                        if is_disc_first_audio(track)
                            && let Some(pregap) = track.entry.start.checked_sub(leading_data_end)
                            && pregap > 0
                        {
                            let _ = writeln!(out, "    PREGAP {}", msf(pregap));
                        }
                        let _ = writeln!(out, "    INDEX 01 00:00:00");
                    }
                } else {
                    if let Some(gap) = valid_gap(rip, at)
                        && let Some(within) = gap.checked_sub(image_start)
                    {
                        let _ = writeln!(out, "    INDEX 00 {}", msf(within));
                    }
                    if let Some(within) = track.entry.start.checked_sub(image_start) {
                        let _ = writeln!(out, "    INDEX 01 {}", msf(within));
                    }
                }
                let upper = valid_gap(rip, at + 1).unwrap_or(track.end);
                for &(index, sector) in &track.indexes {
                    if index >= 2
                        && sector > track.entry.start
                        && sector < upper
                        && let Some(within) = sector.checked_sub(image_start)
                    {
                        let _ = writeln!(out, "    INDEX {index:02} {}", msf(within));
                    }
                }
            }
        }
    }

    for row in &trailing_data {
        let _ = writeln!(
            out,
            "REM RITORNEL_DATA_TRACK {} {} {}",
            row.number, row.start, row.last
        );
    }

    text
}

/// Builds an RFC 9639 §8.7 CD-DA FLAC `CUESHEET` metadata block for a
/// [`GapMode::SingleFile`] image.
///
/// Requires audio tracks numbered consecutively starting from track 1 and
/// `total_samples` divisible by 588 (one CD-DA frame).
pub fn build_flac_cuesheet(
    rip: &Rip,
    image_start_sector: u32,
    total_samples: u64,
    deemphasize: bool,
) -> Result<Cuesheet, String> {
    if rip.partial {
        return Err("cannot build FLAC CUESHEET for a partial rip".to_owned());
    }
    let lead_out_offset = CDDAOffset::try_from(total_samples)
        .map_err(|_| "total samples must be a multiple of 588 for CD-DA CUESHEET".to_owned())?;
    if rip.tracks.is_empty() {
        return Err("cannot build FLAC CUESHEET with no audio tracks".to_owned());
    }
    let (leading_data, _) = data_track_rows(&rip.toc);
    if !leading_data.is_empty() {
        return Err(
            "FLAC CUESHEET requires consecutive tracks starting at track 1 and cannot represent \
             a mixed-mode single-file audio image"
                .to_owned(),
        );
    }
    let catalog_number = rip
        .barcode
        .as_deref()
        .filter(|b| is_valid_catalog(b))
        .and_then(|b| {
            let digits: Vec<Digit> = b
                .chars()
                .map(Digit::try_from)
                .collect::<Result<_, _>>()
                .ok()?;
            <[Digit; 13]>::try_from(digits).ok()
        });

    let sector_samples = SECTOR_SAMPLES as u64;
    let mut tracks: Contiguous<99, TrackCDDA> = Contiguous::with_capacity(rip.tracks.len());
    let mut prev_last_abs: Option<u64> = None;

    for (at, track) in rip.tracks.iter().enumerate() {
        let number = NonZero::new(track.entry.number)
            .ok_or_else(|| "invalid track number 0 in CUESHEET".to_owned())?;
        let index_01_sector = track
            .entry
            .start
            .checked_sub(image_start_sector)
            .ok_or_else(|| "track start precedes single-file image start".to_owned())?;
        let index_00_sector = if at == 0 {
            (index_01_sector > 0).then_some(0_u32)
        } else {
            valid_gap(rip, at).and_then(|g| g.checked_sub(image_start_sector))
        };

        let first_sector = index_00_sector.unwrap_or(index_01_sector);
        let track_abs = u64::from(first_sector) * sector_samples;
        if let Some(prev) = prev_last_abs
            && track_abs <= prev
        {
            return Err("non-monotonic track offsets in CUESHEET".to_owned());
        }
        if track_abs >= total_samples {
            return Err("track offset exceeds image length".to_owned());
        }

        let mut points: Contiguous<100, Index<CDDAOffset>> = Contiguous::default();
        let mut last_abs = track_abs;
        let mut next_idx_num: u8;

        if let Some(gap_sector) = index_00_sector {
            let zero = CDDAOffset::try_from(0).map_err(|_| "invalid offset".to_owned())?;
            points
                .try_push(Index {
                    offset: zero,
                    number: 0,
                })
                .map_err(|_| "failed to push INDEX 00".to_owned())?;
            let rel_samples = u64::from(index_01_sector - gap_sector) * sector_samples;
            let rel_off = CDDAOffset::try_from(rel_samples)
                .map_err(|_| "invalid INDEX 01 offset".to_owned())?;
            points
                .try_push(Index {
                    offset: rel_off,
                    number: 1,
                })
                .map_err(|_| "failed to push INDEX 01".to_owned())?;
            last_abs = track_abs + rel_samples;
            next_idx_num = 2;
        } else {
            let zero = CDDAOffset::try_from(0).map_err(|_| "invalid offset".to_owned())?;
            points
                .try_push(Index {
                    offset: zero,
                    number: 1,
                })
                .map_err(|_| "failed to push INDEX 01".to_owned())?;
            next_idx_num = 2;
        }

        let upper_sector = valid_gap(rip, at + 1)
            .unwrap_or(track.end)
            .saturating_sub(image_start_sector);
        let upper_abs = (u64::from(upper_sector) * sector_samples).min(total_samples);
        for &(idx, sector) in &track.indexes {
            if idx != next_idx_num {
                continue;
            }
            let Some(rel_sec) = sector.checked_sub(image_start_sector) else {
                continue;
            };
            let abs = u64::from(rel_sec) * sector_samples;
            if abs <= last_abs || abs >= upper_abs {
                continue;
            }
            let rel = CDDAOffset::try_from(abs - track_abs)
                .map_err(|_| "invalid sub-index offset".to_owned())?;
            if points
                .try_push(Index {
                    offset: rel,
                    number: idx,
                })
                .is_ok()
            {
                last_abs = abs;
                next_idx_num = next_idx_num.saturating_add(1);
            }
        }

        let index_points = IndexVec::try_from(points)
            .map_err(|err| format!("invalid CUESHEET index list: {err}"))?;
        let isrc = track
            .isrc
            .as_deref()
            .and_then(clean_isrc)
            .and_then(|s| s.parse::<ISRC>().ok())
            .unwrap_or(ISRC::None);
        let offset =
            CDDAOffset::try_from(track_abs).map_err(|_| "invalid track offset".to_owned())?;
        tracks
            .try_push(TrackCDDA {
                offset,
                number,
                isrc,
                non_audio: false,
                pre_emphasis: track.pre_emphasis && !deemphasize,
                index_points,
            })
            .map_err(|_| "CUESHEET tracks must start at track 1 and be consecutive".to_owned())?;
        prev_last_abs = Some(last_abs);
    }

    if prev_last_abs.is_some_and(|last| last >= total_samples) {
        return Err("CUESHEET lead-out must follow the final index point".to_owned());
    }
    let lead_out = LeadOutCDDA::new(tracks.last(), lead_out_offset)
        .map_err(|err| format!("invalid CUESHEET lead-out: {err}"))?;

    Ok(Cuesheet::CDDA {
        catalog_number,
        lead_in_samples: CDDA_LEAD_IN_SAMPLES,
        tracks,
        lead_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_strips_controls_and_escapes_double_quotes() {
        assert_eq!(
            quote("Title\nFILE \"evil.wav\" WAVE\r\x00"),
            "\"TitleFILE 'evil.wav' WAVE\""
        );
        assert_eq!(quote("Is It: \"Tides\"?"), "\"Is It: 'Tides'?\"");
    }

    #[test]
    fn catalog_and_isrc_validation_rejects_malformed_values() {
        assert!(is_valid_catalog("0123456789012"));
        assert!(!is_valid_catalog("012345678901"));
        assert!(!is_valid_catalog("012345678901A"));
        assert_eq!(
            clean_isrc("US-ABC-04-12345").as_deref(),
            Some("USABC0412345")
        );
        assert_eq!(clean_isrc("12ABC0412345"), None);
    }
}
