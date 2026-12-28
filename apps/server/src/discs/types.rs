//! Conversions, validation helpers, and byte-bounded wire types for `discs.*`.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;

use ritornel_audio::cover;
use ritornel_contract::{
    DiscC2Mode, DiscDetail, DiscDriveDetail, DiscDriveProfile, DiscDriveState, DiscDrives,
    DiscEdition, DiscEffectiveOptions, DiscFlacCompression, DiscFlagSource, DiscGapMode,
    DiscLogIntegrity, DiscLookupState, DiscManualMetadata, DiscMetadataSource, DiscOutputFormat,
    DiscRipMode, DiscTimeRange, DiscTrackDetail, DiscTrackState, MAX_CLIENT_TEXT,
    MAX_DISC_COVER_BYTES, MAX_SUSPICIOUS_RANGES_PER_TRACK, ReleaseId, RippingSettings,
};
use ritornel_rip::accuraterip::Pressing;
use ritornel_rip::album::{Album, Credit, MetadataSource, Song};
use ritornel_rip::calibrate::C2Mode as RipC2Mode;
use ritornel_rip::cdtext::CdText;
use ritornel_rip::cue::GapMode as RipGapMode;
use ritornel_rip::drive::Model;
use ritornel_rip::extract::{self, HiddenTrack, Known, Rip, RipMode as RipRipMode, SectorRange};
use ritornel_rip::log::{LogIntegrity, LookupStatus};
use ritornel_rip::lookup::{Cover, LookupOutcome};
use ritornel_rip::subcode::FlagSource;
use ritornel_rip::toc::DiscToc;
use ritornel_rip::write::{
    FlacCompression as RipFlacCompression, NamingTemplate, OutputFormat as RipOutputFormat,
};
use serde::{Deserialize, Serialize};

use crate::discs_store::profiles::{C2Mode as StoreC2Mode, DriveProfile};
use crate::discs_store::workspace::{WorkspaceManifest, WorkspaceState};

/// Persisted rip metadata and track summary saved in `report.json` and
/// `TerminalResult.summary`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredRipReport {
    pub(crate) disc_id: String,
    pub(crate) accurate_rip_id: String,
    pub(crate) cddb_id: String,
    pub(crate) ctdb_tocid: Option<String>,
    pub(crate) barcode: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) artist: Option<String>,
    pub(crate) selected_edition: Option<String>,
    pub(crate) manual_metadata: Option<DiscManualMetadata>,
    pub(crate) editions: Vec<Album>,
    pub(crate) accuraterip_status: DiscLookupState,
    pub(crate) ctdb_status: DiscLookupState,
    pub(crate) metadata_status: DiscLookupState,
    pub(crate) known_rips: u32,
    pub(crate) submit_url: Option<String>,
    pub(crate) htoa: Option<DiscTrackDetail>,
    pub(crate) tracks: Vec<DiscTrackDetail>,
    pub(crate) effective_options: Option<DiscEffectiveOptions>,
    pub(crate) has_cover: bool,
    #[serde(default)]
    pub(crate) generation: Option<u32>,
    #[serde(default)]
    pub(crate) cover_edition: Option<String>,
    #[serde(default)]
    pub(crate) cover_cleared: bool,
    #[serde(default)]
    pub(crate) published_cover_file: Option<String>,
    #[serde(default)]
    pub(crate) published_cover_mime: Option<String>,
    pub(crate) log_available: bool,
    pub(crate) log_blake3: Option<String>,
    pub(crate) last_verify_ok: Option<bool>,
}

impl Default for StoredRipReport {
    fn default() -> Self {
        Self {
            disc_id: String::new(),
            accurate_rip_id: String::new(),
            cddb_id: String::new(),
            ctdb_tocid: None,
            barcode: None,
            title: None,
            artist: None,
            selected_edition: None,
            manual_metadata: None,
            editions: Vec::new(),
            accuraterip_status: DiscLookupState::NotChecked,
            ctdb_status: DiscLookupState::NotChecked,
            metadata_status: DiscLookupState::NotChecked,
            known_rips: 0,
            submit_url: None,
            htoa: None,
            tracks: Vec::new(),
            effective_options: None,
            has_cover: false,
            generation: None,
            cover_edition: None,
            cover_cleared: false,
            published_cover_file: None,
            published_cover_mime: None,
            log_available: false,
            log_blake3: None,
            last_verify_ok: None,
        }
    }
}

/// Sectors as milliseconds (75 CDDA sectors per second).
pub(crate) fn ms(sectors: u32) -> u64 {
    u64::from(sectors) * 1000 / 75
}

/// A drive's maker and its model number, stripping generic media-type prefixes.
pub(crate) fn drive_display_name(model: &Model) -> String {
    let keep = |word: &&str| {
        let kind = word
            .trim_end_matches(['W', 'M'])
            .trim_end_matches(['R', 'O', '-', '+', '/']);
        !matches!(kind, "DVD" | "CD" | "BD" | "DVD-RAM") || word.chars().any(|c| c.is_ascii_digit())
    };
    let product: Vec<&str> = model.product.split_whitespace().filter(keep).collect();
    let product = if product.is_empty() {
        model.product.trim().to_owned()
    } else {
        product.join(" ")
    };
    format!("{} {product}", model.vendor.trim())
        .trim()
        .to_owned()
}

/// Encodes a cover image as a small JPEG strictly within `MAX_DISC_COVER_BYTES`.
pub(crate) fn small_cover_jpeg(picture: &[u8]) -> Option<Vec<u8>> {
    let decoded = cover::decode(picture).ok()?;
    for side in [400_u32, 300, 220, 160, 120] {
        if let Ok(jpeg) = cover::scale_jpeg(Cow::Borrowed(&decoded), side)
            && jpeg.len() <= MAX_DISC_COVER_BYTES
        {
            return Some(jpeg);
        }
    }
    None
}

/// Formats an AccurateRip disc ID as `tracks-id1-id2-cddb`.
pub(crate) fn format_accurate_rip_id(toc: &DiscToc) -> String {
    let id = toc.accurate_rip();
    format!(
        "{:03}-{:08x}-{:08x}-{:08x}",
        id.tracks, id.id1, id.id2, id.cddb
    )
}

/// Formats a CDDB disc ID as 8 lowercase hex digits.
pub(crate) fn format_cddb_id(toc: &DiscToc) -> String {
    format!("{:08x}", toc.cddb())
}

/// Parses a UTC RFC-3339 timestamp (`YYYY-MM-DDTHH:MM:SS[.fff]Z`) into Unix
/// milliseconds (returns 0 on parse failure).
pub(crate) fn timestamp_ms(ts: &str) -> u64 {
    let ts = ts.strip_suffix('Z').unwrap_or(ts);
    let (date, time) = match ts.split_once('T') {
        Some(parts) => parts,
        None => return 0,
    };
    let mut d = date.split('-');
    let (Some(y), Some(m), Some(day)) = (
        d.next().and_then(|s| s.parse::<i64>().ok()),
        d.next().and_then(|s| s.parse::<i64>().ok()),
        d.next().and_then(|s| s.parse::<i64>().ok()),
    ) else {
        return 0;
    };
    let (hms, frac) = match time.split_once('.') {
        Some((h, f)) => (h, f),
        None => (time, "0"),
    };
    let mut t = hms.split(':');
    let (Some(hr), Some(min), Some(sec)) = (
        t.next().and_then(|s| s.parse::<i64>().ok()),
        t.next().and_then(|s| s.parse::<i64>().ok()),
        t.next().and_then(|s| s.parse::<i64>().ok()),
    ) else {
        return 0;
    };
    let ms_digits: String = frac.chars().take(3).collect();
    let ms_str = format!("{ms_digits:0<3}");
    let millis = ms_str.parse::<i64>().unwrap_or(0);
    // Howard Hinnant's days-from-civil algorithm.
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hr * 3_600 + min * 60 + sec;
    u64::try_from(secs.saturating_mul(1000).saturating_add(millis)).unwrap_or(0)
}

/// Encodes a pagination offset as an opaque cursor token.
pub(crate) fn encode_cursor(offset: usize) -> String {
    format!("o:{offset}")
}

/// Decodes a pagination cursor token.
pub(crate) fn decode_cursor(raw: &str) -> Option<usize> {
    raw.strip_prefix("o:")?.parse::<usize>().ok()
}

pub(crate) fn map_workspace_state(state: WorkspaceState) -> DiscDriveState {
    match state {
        WorkspaceState::Reading => DiscDriveState::Ripping,
        WorkspaceState::Held => DiscDriveState::Held,
        WorkspaceState::Publishing => DiscDriveState::Adding,
        WorkspaceState::SavedUnimported => DiscDriveState::SavedUnimported,
        WorkspaceState::Completed => DiscDriveState::Added,
        WorkspaceState::Discarded => DiscDriveState::Empty,
        WorkspaceState::Interrupted => DiscDriveState::Interrupted,
        WorkspaceState::Failed => DiscDriveState::Failed,
    }
}

pub(crate) fn map_log_integrity(integrity: LogIntegrity) -> DiscLogIntegrity {
    match integrity {
        LogIntegrity::Valid => DiscLogIntegrity::Valid,
        LogIntegrity::Invalid => DiscLogIntegrity::Invalid,
        LogIntegrity::MissingChecksum => DiscLogIntegrity::MissingChecksum,
    }
}

pub(crate) fn map_lookup_outcome<T>(outcome: &LookupOutcome<T>) -> DiscLookupState {
    match outcome {
        LookupOutcome::Matched(_) => DiscLookupState::Matched,
        LookupOutcome::NoMatch => DiscLookupState::NotFound,
        LookupOutcome::Disabled => DiscLookupState::Offline,
        LookupOutcome::Failed(_) => DiscLookupState::Failed,
    }
}

pub(crate) fn lookup_state_to_log_status(state: &DiscLookupState) -> LookupStatus {
    match state {
        DiscLookupState::Matched => LookupStatus::Matched,
        DiscLookupState::NotFound => LookupStatus::NotInDatabase,
        DiscLookupState::Offline => LookupStatus::Offline,
        DiscLookupState::Failed => LookupStatus::Failed("lookup failed".to_owned()),
        _ => LookupStatus::NotChecked,
    }
}

pub(crate) fn map_flag_source(src: FlagSource) -> DiscFlagSource {
    match src {
        FlagSource::Toc => DiscFlagSource::Toc,
        FlagSource::SubchannelQ => DiscFlagSource::Subcode,
        FlagSource::Both => DiscFlagSource::Both,
        _ => DiscFlagSource::None,
    }
}

pub(crate) fn map_c2_from_store(mode: StoreC2Mode) -> DiscC2Mode {
    match mode {
        StoreC2Mode::Auto => DiscC2Mode::Auto,
        StoreC2Mode::ForceOn => DiscC2Mode::ForceOn,
        StoreC2Mode::ForceOff => DiscC2Mode::ForceOff,
    }
}

pub(crate) fn map_c2_to_store(mode: DiscC2Mode) -> StoreC2Mode {
    match mode {
        DiscC2Mode::Auto => StoreC2Mode::Auto,
        DiscC2Mode::ForceOn => StoreC2Mode::ForceOn,
        DiscC2Mode::ForceOff => StoreC2Mode::ForceOff,
    }
}

pub(crate) fn map_c2_to_rip(mode: DiscC2Mode) -> RipC2Mode {
    match mode {
        DiscC2Mode::Auto | DiscC2Mode::ForceOn => RipC2Mode::Auto,
        DiscC2Mode::ForceOff => RipC2Mode::Off,
    }
}

pub(crate) fn map_rip_mode_to_rip(mode: DiscRipMode) -> RipRipMode {
    match mode {
        DiscRipMode::Secure => RipRipMode::Secure,
        DiscRipMode::TestAndCopy => RipRipMode::TestAndCopy,
        DiscRipMode::Burst => RipRipMode::Burst,
    }
}

pub(crate) fn rip_mode_str(mode: DiscRipMode) -> &'static str {
    match mode {
        DiscRipMode::Secure => "secure",
        DiscRipMode::TestAndCopy => "test_and_copy",
        DiscRipMode::Burst => "burst",
    }
}

pub(crate) fn parse_rip_mode(s: &str) -> DiscRipMode {
    match s {
        "test_and_copy" => DiscRipMode::TestAndCopy,
        "burst" => DiscRipMode::Burst,
        _ => DiscRipMode::Secure,
    }
}

pub(crate) fn map_output_format_to_rip(fmt: DiscOutputFormat) -> RipOutputFormat {
    match fmt {
        DiscOutputFormat::Flac => RipOutputFormat::Flac,
        DiscOutputFormat::Wav => RipOutputFormat::Wav,
    }
}

pub(crate) fn output_format_str(fmt: DiscOutputFormat) -> &'static str {
    match fmt {
        DiscOutputFormat::Flac => "flac",
        DiscOutputFormat::Wav => "wav",
    }
}

pub(crate) fn parse_output_format(s: &str) -> DiscOutputFormat {
    match s {
        "wav" => DiscOutputFormat::Wav,
        _ => DiscOutputFormat::Flac,
    }
}

pub(crate) fn map_flac_compression_to_rip(comp: DiscFlacCompression) -> RipFlacCompression {
    match comp {
        DiscFlacCompression::Fast => RipFlacCompression::Fast,
        DiscFlacCompression::Standard => RipFlacCompression::Standard,
        DiscFlacCompression::Best => RipFlacCompression::Best,
    }
}

pub(crate) fn flac_compression_str(comp: DiscFlacCompression) -> &'static str {
    match comp {
        DiscFlacCompression::Fast => "fast",
        DiscFlacCompression::Standard => "standard",
        DiscFlacCompression::Best => "best",
    }
}

pub(crate) fn parse_flac_compression(s: &str) -> DiscFlacCompression {
    match s {
        "fast" => DiscFlacCompression::Fast,
        "standard" => DiscFlacCompression::Standard,
        _ => DiscFlacCompression::Best,
    }
}

pub(crate) fn map_gap_mode_to_rip(mode: DiscGapMode) -> RipGapMode {
    match mode {
        DiscGapMode::Append => RipGapMode::Append,
        DiscGapMode::Prepend => RipGapMode::Prepend,
        DiscGapMode::LeaveOut => RipGapMode::LeaveOut,
        DiscGapMode::SingleFile => RipGapMode::SingleFile,
    }
}

pub(crate) fn gap_mode_str(mode: DiscGapMode) -> &'static str {
    match mode {
        DiscGapMode::Append => "append",
        DiscGapMode::Prepend => "prepend",
        DiscGapMode::LeaveOut => "leave_out",
        DiscGapMode::SingleFile => "single_file",
    }
}

pub(crate) fn parse_gap_mode(s: &str) -> DiscGapMode {
    match s {
        "prepend" => DiscGapMode::Prepend,
        "leave_out" => DiscGapMode::LeaveOut,
        "single_file" => DiscGapMode::SingleFile,
        _ => DiscGapMode::Append,
    }
}

pub(crate) fn parse_naming_template(raw: &str) -> NamingTemplate {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => NamingTemplate::Auto,
        "standard" => NamingTemplate::Standard,
        "compilation" => NamingTemplate::Compilation,
        _ => NamingTemplate::Custom(raw.to_owned()),
    }
}

pub(crate) fn profile_to_wire(p: &DriveProfile) -> DiscDriveProfile {
    DiscDriveProfile {
        drive_key: p.drive_key.as_str().to_owned(),
        vendor: p.vendor.clone(),
        product: p.product.clone(),
        revision: p.revision.clone(),
        measured_offset: p.measured_offset,
        offset_source: p.offset_source.clone(),
        offset_confidence: p.offset_confidence,
        key_discs_verified: u32::try_from(p.key_discs.len()).unwrap_or(u32::MAX),
        cache_sectors: p.cache_sectors,
        accurate_stream: p.accurate_stream,
        c2_supported: p.c2_supported,
        c2_empirically_verified: p.c2_empirically_verified,
        overread_lead_in: p.overread_lead_in,
        overread_lead_out: p.overread_lead_out,
        max_speed: p.max_speed,
        override_read_offset: p.overrides.read_offset,
        override_c2_mode: p.overrides.c2_mode.map(map_c2_from_store),
        override_defeat_cache: p.overrides.defeat_cache,
        override_overread_lead_in: p.overrides.overread_lead_in,
        override_overread_lead_out: p.overrides.overread_lead_out,
        override_speed_limit: p.overrides.speed_limit,
        override_gap_mode: p.overrides.gap_handling.as_deref().map(parse_gap_mode),
        override_rip_mode: p.overrides.rip_mode.as_deref().map(parse_rip_mode),
        updated_at_ms: Some(timestamp_ms(&p.updated_at)),
    }
}

/// Computes effective ripping options from server defaults, drive profile
/// measurements/overrides, and cached AccurateRip drive offset.
pub(crate) fn effective_options_for(
    settings: &RippingSettings,
    profile: Option<&DriveProfile>,
    db_offset: Option<i32>,
) -> DiscEffectiveOptions {
    let (read_offset, offset_source) =
        if let Some(ov) = profile.and_then(|p| p.overrides.read_offset) {
            (ov, "manual".to_owned())
        } else if let Some(measured) = profile.and_then(|p| p.measured_offset) {
            (
                measured,
                profile
                    .and_then(|p| p.offset_source.clone())
                    .unwrap_or_else(|| "calibrated".to_owned()),
            )
        } else if let Some(db) = db_offset {
            (db, "accuraterip_db".to_owned())
        } else {
            (0, "unknown".to_owned())
        };
    let rip_mode = profile
        .and_then(|p| p.overrides.rip_mode.as_deref())
        .map(parse_rip_mode)
        .unwrap_or(settings.rip_mode.value);
    let gap_mode = profile
        .and_then(|p| p.overrides.gap_handling.as_deref())
        .map(parse_gap_mode)
        .unwrap_or(settings.gap_mode.value);
    let c2_mode = profile
        .and_then(|p| p.overrides.c2_mode)
        .map(map_c2_from_store)
        .unwrap_or(DiscC2Mode::Auto);
    let defeat_cache = profile
        .and_then(|p| p.overrides.defeat_cache)
        .unwrap_or_else(|| profile.and_then(|p| p.cache_sectors).is_none_or(|c| c > 0));
    let overread_lead_in = profile
        .and_then(|p| p.overrides.overread_lead_in)
        .or_else(|| profile.and_then(|p| p.overread_lead_in))
        .unwrap_or(false);
    let overread_lead_out = profile
        .and_then(|p| p.overrides.overread_lead_out)
        .or_else(|| profile.and_then(|p| p.overread_lead_out))
        .unwrap_or(false);
    let speed_limit = profile.and_then(|p| p.overrides.speed_limit);

    DiscEffectiveOptions {
        read_offset,
        offset_source,
        rip_mode,
        output_format: settings.output_format.value,
        flac_compression: settings.flac_compression.value,
        gap_mode,
        c2_mode,
        defeat_cache,
        overread_lead_in,
        overread_lead_out,
        speed_limit,
        compute_replaygain: settings.compute_replaygain.value,
        deemphasize: settings.deemphasize.value,
        write_cue: settings.write_cue.value,
        write_log: settings.write_log.value,
        strict_edges: settings.strict_edges.value,
        eject_after_rip: settings.eject_after_rip.value,
    }
}

/// Computes the deterministic `edition_id` for each candidate album.
pub(crate) fn edition_ids(albums: &[Album]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    albums
        .iter()
        .map(|album| {
            let base = if album.release_id.is_empty() {
                format!("{}:disc-{}", source_prefix(album.source), album.disc.max(1))
            } else {
                album.release_id.clone()
            };
            if seen.insert(base.clone()) {
                base
            } else {
                let mut candidate = format!("{base}#{}", album.disc.max(1));
                let mut n = 2_u32;
                while !seen.insert(candidate.clone()) {
                    candidate = format!("{base}#{}-{n}", album.disc.max(1));
                    n += 1;
                }
                candidate
            }
        })
        .collect()
}

fn source_prefix(src: MetadataSource) -> &'static str {
    match src {
        MetadataSource::MusicBrainz => "musicbrainz",
        MetadataSource::Discogs => "discogs",
        MetadataSource::CdText => "cd_text",
        MetadataSource::Manual => "manual",
    }
}

/// Truncates a string to at most `max_bytes` on a valid UTF-8 boundary.
pub(crate) fn truncate_utf8(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw.get(..end).unwrap_or_default().to_owned()
}

/// Returns whether a relative artifact path is a written audio file (`.flac` or `.wav`).
pub(crate) fn is_audio_artifact(rel_path: &str) -> bool {
    Path::new(rel_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("flac") || ext.eq_ignore_ascii_case("wav"))
}

/// Sniffs an image MIME type from raw cover bytes (PNG, WebP, or JPEG).
pub(crate) fn sniff_image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.get(..4) == Some(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

/// Normalizes a cover image for persistence and publishing: transcodes WebP
/// covers to JPEG via `ritornel_audio::cover` so `write.rs` never rejects
/// WebP bytes, and aligns `mime` with the sniffed format.
pub(crate) fn normalize_cover_for_publish(raw: Cover) -> Option<Cover> {
    match sniff_image_mime(&raw.bytes) {
        "image/webp" => {
            let decoded = cover::decode(&raw.bytes).ok()?;
            let jpeg = cover::encode_jpeg(&decoded).ok()?;
            Some(Cover {
                bytes: jpeg,
                mime: "image/jpeg".to_owned(),
            })
        }
        sniffed => Some(Cover {
            bytes: raw.bytes,
            mime: sniffed.to_owned(),
        }),
    }
}

/// Sanitizes an error/problem message, stripping any host filesystem paths
/// when `show_paths` is false. Checks host-path syntax BEFORE known-root
/// substitution so path suffixes after a known root can never leak.
pub(crate) fn sanitize_problem(raw: &str, show_paths: bool, known_paths: &[&Path]) -> String {
    if show_paths {
        return truncate_utf8(raw, 512);
    }
    if contains_host_path(raw) {
        return "A storage error occurred.".to_owned();
    }
    for path in known_paths {
        let display = path.to_string_lossy();
        if !display.is_empty() && raw.contains(display.as_ref()) {
            return "A storage error occurred.".to_owned();
        }
        if let Ok(canon) = std::fs::canonicalize(path) {
            let canon_str = canon.to_string_lossy();
            if !canon_str.is_empty() && raw.contains(canon_str.as_ref()) {
                return "A storage error occurred.".to_owned();
            }
        }
    }
    truncate_utf8(raw, 512)
}

pub(crate) fn contains_host_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        // Windows UNC path: `\\<non-space>`
        if b == b'\\'
            && bytes.get(i + 1) == Some(&b'\\')
            && bytes.get(i + 2).is_some_and(|c| !c.is_ascii_whitespace())
        {
            return true;
        }
        // Windows drive path: `[A-Za-z]:\` or `[A-Za-z]:/` not preceded by alphanumeric
        if b.is_ascii_alphabetic()
            && !i
                .checked_sub(1)
                .and_then(|p| bytes.get(p))
                .is_some_and(u8::is_ascii_alphanumeric)
            && bytes.get(i + 1) == Some(&b':')
            && matches!(bytes.get(i + 2), Some(b'\\' | b'/'))
        {
            return true;
        }
        // Unix absolute path or multi-segment `/seg1/seg2` path
        if b == b'/'
            && bytes
                .get(i + 1)
                .is_some_and(|c| !c.is_ascii_whitespace() && *c != b'/')
        {
            let at_boundary = i.checked_sub(1).and_then(|p| bytes.get(p)).is_none_or(|c| {
                matches!(
                    c,
                    b' ' | b'\t'
                        | b'\n'
                        | b'\r'
                        | b'\''
                        | b'"'
                        | b'('
                        | b'['
                        | b']'
                        | b'='
                        | b':'
                        | b','
                )
            });
            if at_boundary {
                return true;
            }
            if let Some(rest) = text.get(i + 1..) {
                let first_token = rest.split_whitespace().next().unwrap_or("");
                if let Some((seg1, seg2)) = first_token.split_once('/')
                    && !seg1.is_empty()
                    && !seg2.is_empty()
                    && !text.get(..i).is_some_and(|p| p.ends_with(":/"))
                {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn album_to_edition(album: &Album, edition_id: String) -> DiscEdition {
    const FIELD_MAX: usize = 256;
    const NOTE_MAX: usize = 512;
    let source = match album.source {
        MetadataSource::MusicBrainz => DiscMetadataSource::MusicBrainz,
        MetadataSource::Discogs => DiscMetadataSource::Discogs,
        MetadataSource::CdText => DiscMetadataSource::CdText,
        MetadataSource::Manual => DiscMetadataSource::Manual,
    };
    let (label, catalog_number) = album
        .labels
        .first()
        .map(|(l, c)| {
            (
                Some(truncate_utf8(l, FIELD_MAX)),
                c.as_deref().map(|s| truncate_utf8(s, FIELD_MAX)),
            )
        })
        .unwrap_or((None, None));
    let any_diff_artist = album
        .songs
        .iter()
        .any(|s| !s.artist.text.is_empty() && s.artist.text != album.artist.text);
    let track_artists = if any_diff_artist {
        album
            .songs
            .iter()
            .take(99)
            .map(|s| truncate_utf8(&s.artist.text, FIELD_MAX))
            .collect()
    } else {
        Vec::new()
    };
    DiscEdition {
        edition_id: truncate_utf8(&edition_id, FIELD_MAX),
        source,
        title: truncate_utf8(&album.title, FIELD_MAX),
        artist: truncate_utf8(&album.artist.text, FIELD_MAX),
        date: album.date.as_deref().map(|s| truncate_utf8(s, 64)),
        country: album.country.as_deref().map(|s| truncate_utf8(s, 64)),
        label,
        catalog_number,
        barcode: album.barcode.as_deref().map(|s| truncate_utf8(s, 64)),
        media_format: album.media_format.as_deref().map(|s| truncate_utf8(s, 64)),
        disc_number: album.disc.max(1),
        disc_total: album.discs.max(1),
        disc_subtitle: album
            .disc_subtitle
            .as_deref()
            .map(|s| truncate_utf8(s, FIELD_MAX)),
        packaging: album.packaging.as_deref().map(|s| truncate_utf8(s, 64)),
        note: album.note.as_deref().map(|s| truncate_utf8(s, NOTE_MAX)),
        has_cover: album.has_cover,
        approximate: album.approximate,
        titles: album
            .songs
            .iter()
            .take(99)
            .map(|s| truncate_utf8(&s.title, FIELD_MAX))
            .collect(),
        track_artists,
    }
}

fn check_opt_text(
    value: Option<&str>,
    field: &'static str,
) -> Result<(), (&'static str, &'static str)> {
    if let Some(text) = value
        && text.chars().count() > MAX_CLIENT_TEXT
    {
        return Err((field, "text exceeds maximum allowed length"));
    }
    Ok(())
}

/// Validates user-supplied manual metadata (required fields, track bounds, and
/// `MAX_CLIENT_TEXT` length limits on every text field).
pub(crate) fn validate_manual_metadata(
    meta: &DiscManualMetadata,
) -> Result<(), (&'static str, &'static str)> {
    if meta.title.trim().is_empty() {
        return Err((
            "manualMetadata.title",
            "manual metadata title must not be empty",
        ));
    }
    if meta.title.chars().count() > MAX_CLIENT_TEXT {
        return Err((
            "manualMetadata.title",
            "manual metadata title exceeds maximum allowed length",
        ));
    }
    if meta.artist.trim().is_empty() {
        return Err((
            "manualMetadata.artist",
            "manual metadata artist must not be empty",
        ));
    }
    if meta.artist.chars().count() > MAX_CLIENT_TEXT {
        return Err((
            "manualMetadata.artist",
            "manual metadata artist exceeds maximum allowed length",
        ));
    }
    check_opt_text(meta.date.as_deref(), "manualMetadata.date")?;
    check_opt_text(meta.disc_subtitle.as_deref(), "manualMetadata.discSubtitle")?;
    check_opt_text(meta.genre.as_deref(), "manualMetadata.genre")?;
    check_opt_text(meta.label.as_deref(), "manualMetadata.label")?;
    check_opt_text(
        meta.catalog_number.as_deref(),
        "manualMetadata.catalogNumber",
    )?;
    check_opt_text(meta.barcode.as_deref(), "manualMetadata.barcode")?;
    if meta.tracks.is_empty() || meta.tracks.len() > 99 {
        return Err((
            "manualMetadata.tracks",
            "manual metadata must include 1 to 99 tracks",
        ));
    }
    let mut seen = HashSet::new();
    for track in &meta.tracks {
        if track.number == 0 || track.number > 99 || !seen.insert(track.number) {
            return Err((
                "manualMetadata.tracks",
                "manual metadata track numbers must be unique values from 1 to 99",
            ));
        }
        if track.title.trim().is_empty() {
            return Err((
                "manualMetadata.tracks",
                "manual metadata track title must not be empty",
            ));
        }
        if track.title.chars().count() > MAX_CLIENT_TEXT {
            return Err((
                "manualMetadata.tracks",
                "manual metadata track title exceeds maximum allowed length",
            ));
        }
        check_opt_text(track.artist.as_deref(), "manualMetadata.tracks")?;
        check_opt_text(track.composer.as_deref(), "manualMetadata.tracks")?;
        check_opt_text(track.isrc.as_deref(), "manualMetadata.tracks")?;
    }
    Ok(())
}

/// Builds a `ritornel_rip::album::Album` from user-supplied `DiscManualMetadata`,
/// matching each audio track in `toc.audio()` by its physical track number.
pub(crate) fn manual_to_album(meta: &DiscManualMetadata, toc: &DiscToc) -> Album {
    let album_artist = Credit::single(meta.artist.trim());
    let audio = toc.audio();
    let mut songs = Vec::with_capacity(audio.len());
    for (entry, _) in audio {
        let num = u32::from(entry.number);
        if let Some(t) = meta.tracks.iter().find(|t| t.number == num) {
            let artist = t
                .artist
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(Credit::single)
                .unwrap_or_else(|| album_artist.clone());
            let isrcs = t
                .isrc
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| vec![s.to_owned()])
                .unwrap_or_default();
            songs.push(Song {
                title: t.title.trim().to_owned(),
                artist,
                recording_id: String::new(),
                track_id: String::new(),
                isrcs,
                composer: t.composer.clone(),
            });
        } else {
            songs.push(Song {
                title: format!("Track {num}"),
                artist: album_artist.clone(),
                ..Song::default()
            });
        }
    }
    let labels = meta
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|l| vec![(l.to_owned(), meta.catalog_number.clone())])
        .unwrap_or_default();
    let genres = meta
        .genre
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|g| vec![g.to_owned()])
        .unwrap_or_default();
    Album {
        release_id: "manual".to_owned(),
        group_id: None,
        title: meta.title.trim().to_owned(),
        artist: album_artist,
        date: meta.date.clone(),
        first_date: None,
        country: None,
        barcode: meta.barcode.clone(),
        status: None,
        kinds: Vec::new(),
        note: None,
        disc: meta.disc_number.unwrap_or(1).max(1),
        discs: meta.disc_total.unwrap_or(1).max(1),
        has_cover: false,
        songs,
        labels,
        genres,
        disc_subtitle: meta.disc_subtitle.clone(),
        media_format: Some("CD".to_owned()),
        packaging: None,
        pregap: None,
        approximate: false,
        source: MetadataSource::Manual,
    }
}

/// Converts parsed CD-Text into a candidate `Album` when usable.
pub(crate) fn cdtext_to_album(cdtext: &CdText, audio_tracks: usize) -> Option<Album> {
    if cdtext.is_empty() {
        return None;
    }
    let title = cdtext.title.as_deref()?.trim();
    if title.is_empty() {
        return None;
    }
    let artist_text = cdtext
        .performer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Unknown Artist");
    let album_artist = Credit::single(artist_text);
    let songs = (1..=audio_tracks)
        .map(|n| {
            let num = n as u8;
            let track_info = cdtext.tracks.iter().find(|t| t.number == num);
            let song_title = track_info
                .and_then(|t| t.title.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Track {n}"));
            let song_artist = track_info
                .and_then(|t| t.performer.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(Credit::single)
                .unwrap_or_else(|| album_artist.clone());
            let composer = track_info.and_then(|t| t.composer.clone());
            let isrcs = track_info
                .and_then(|t| t.isrc.clone())
                .into_iter()
                .collect();
            Song {
                title: song_title,
                artist: song_artist,
                recording_id: String::new(),
                track_id: String::new(),
                isrcs,
                composer,
            }
        })
        .collect();
    Some(Album {
        release_id: "cd-text".to_owned(),
        title: title.to_owned(),
        artist: album_artist,
        barcode: cdtext.upc.clone(),
        disc: 1,
        discs: 1,
        songs,
        genres: cdtext.genre.clone().into_iter().collect(),
        media_format: Some("CD".to_owned()),
        source: MetadataSource::CdText,
        ..Album::default()
    })
}

/// Counts total independent database rips known for a disc.
pub(crate) fn known_rips_count(known: &Known) -> u32 {
    let pressing =
        |p: &Pressing| u32::from(p.tracks.iter().map(|t| t.confidence).max().unwrap_or(0));
    let ar: u32 = known.pressings.iter().map(pressing).sum();
    let ctdb: u32 = known
        .entries
        .iter()
        .map(|e| e.confidence)
        .fold(0, u32::saturating_add);
    ar.max(ctdb)
}

/// Builds initial track details (audio + data + optional HTOA) from a TOC.
pub(crate) fn initial_tracks_from_toc(
    toc: &DiscToc,
) -> (Option<DiscTrackDetail>, Vec<DiscTrackDetail>) {
    let htoa = (toc.hidden_sectors() > 0).then(|| {
        let dur = ms(toc.hidden_sectors());
        DiscTrackDetail {
            number: 0,
            is_data: false,
            duration_ms: dur,
            read_duration_ms: 0,
            pregap_duration_ms: 0,
            state: DiscTrackState::Waiting,
            pre_emphasis: false,
            pre_emphasis_source: DiscFlagSource::None,
            copy_permitted: false,
            four_channel: false,
            hdcd: false,
            isrc: None,
            accurate_rip_v1: None,
            accurate_rip_v2: None,
            accurate_rip_total: 0,
            accurate_rip_shift: None,
            ctdb: 0,
            ctdb_total: 0,
            test_copy_verified: None,
            test_copy_inconclusive: false,
            reread_sectors: 0,
            voted_sectors: 0,
            repaired_samples: 0,
            missing_edge_samples: 0,
            damaged_duration_ms: 0,
            suspicious_ranges: Vec::new(),
            suspicious_ranges_total: 0,
        }
    });
    let mut tracks = Vec::with_capacity(toc.entries.len());
    for (idx, entry) in toc.entries.iter().enumerate() {
        let next_start = toc
            .entries
            .get(idx + 1)
            .map(|e| e.start)
            .unwrap_or(toc.lead_out);
        let end = if !entry.data && toc.entries.get(idx + 1).is_some_and(|e| e.data) {
            toc.audio_end.unwrap_or(next_start)
        } else {
            next_start
        };
        let duration_ms = ms(end.saturating_sub(entry.start));
        let flags = toc.control_flags(entry.number);
        tracks.push(DiscTrackDetail {
            number: u32::from(entry.number),
            is_data: entry.data,
            duration_ms,
            read_duration_ms: 0,
            pregap_duration_ms: 0,
            state: if entry.data {
                DiscTrackState::Data
            } else {
                DiscTrackState::Waiting
            },
            pre_emphasis: flags.pre_emphasis,
            pre_emphasis_source: if flags.pre_emphasis {
                DiscFlagSource::Toc
            } else {
                DiscFlagSource::None
            },
            copy_permitted: flags.digital_copy_permitted,
            four_channel: flags.four_channel,
            hdcd: false,
            isrc: None,
            accurate_rip_v1: None,
            accurate_rip_v2: None,
            accurate_rip_total: 0,
            accurate_rip_shift: None,
            ctdb: 0,
            ctdb_total: 0,
            test_copy_verified: None,
            test_copy_inconclusive: false,
            reread_sectors: 0,
            voted_sectors: 0,
            repaired_samples: 0,
            missing_edge_samples: 0,
            damaged_duration_ms: 0,
            suspicious_ranges: Vec::new(),
            suspicious_ranges_total: 0,
        });
    }
    (htoa, tracks)
}

fn cap_suspicious_ranges(ranges: &[SectorRange], track_start: u32) -> (Vec<DiscTimeRange>, u32) {
    let total = u32::try_from(ranges.len()).unwrap_or(u32::MAX);
    let capped = ranges
        .iter()
        .take(MAX_SUSPICIOUS_RANGES_PER_TRACK)
        .map(|r| DiscTimeRange {
            position_ms: ms(r.start_sector.saturating_sub(track_start)),
            duration_ms: ms(r.end_sector.saturating_sub(r.start_sector)),
        })
        .collect();
    (capped, total)
}

pub(crate) fn judged_track(
    track: &extract::Track,
    mode: RipRipMode,
    ctdb_total: u32,
    hdcd: bool,
) -> DiscTrackDetail {
    let tc_ok = mode != RipRipMode::TestAndCopy
        || (track.test_copy_verified && !track.test_copy_inconclusive);
    let state = if !track.sure() || !tc_ok {
        DiscTrackState::Uncertain
    } else if track.repaired > 0 {
        DiscTrackState::Repaired
    } else if track.proof.found() {
        DiscTrackState::Verified
    } else {
        DiscTrackState::Consistent
    };
    let duration_ms = ms(track.end.saturating_sub(track.entry.start));
    let pregap_duration_ms = track
        .gap
        .map(|g| ms(track.entry.start.saturating_sub(g)))
        .unwrap_or(0);
    let ar = track.proof.accurate_rip;
    let (suspicious_ranges, suspicious_ranges_total) =
        cap_suspicious_ranges(&track.doubtful_ranges, track.entry.start);
    let tc_verified = (mode == RipRipMode::TestAndCopy).then_some(track.test_copy_verified);
    DiscTrackDetail {
        number: u32::from(track.entry.number),
        is_data: false,
        duration_ms,
        read_duration_ms: duration_ms,
        pregap_duration_ms,
        state,
        pre_emphasis: track.pre_emphasis,
        pre_emphasis_source: map_flag_source(track.pre_emphasis_source),
        copy_permitted: track.dcp,
        four_channel: track.four_channel,
        hdcd,
        isrc: track.isrc.clone(),
        accurate_rip_v1: ar.filter(|m| m.matched_v1).map(|m| m.v1_confidence),
        accurate_rip_v2: ar.filter(|m| m.matched_v2).map(|m| m.v2_confidence),
        accurate_rip_total: ar.map_or(0, |m| m.total_submissions),
        accurate_rip_shift: ar.map(|m| m.shift),
        ctdb: track.proof.ctdb,
        ctdb_total,
        test_copy_verified: tc_verified,
        test_copy_inconclusive: track.test_copy_inconclusive,
        reread_sectors: track.reread,
        voted_sectors: track.voted,
        repaired_samples: track.repaired,
        missing_edge_samples: track.missing_edge_samples,
        damaged_duration_ms: ms(track.doubtful) + u64::from(track.repaired) * 10 / 441,
        suspicious_ranges,
        suspicious_ranges_total,
    }
}

pub(crate) fn judged_htoa(htoa: &HiddenTrack, mode: RipRipMode, hdcd: bool) -> DiscTrackDetail {
    let tc_ok = mode != RipRipMode::TestAndCopy
        || (htoa.test_copy_verified && !htoa.test_copy_inconclusive);
    let state = if !htoa.sure() || !tc_ok {
        DiscTrackState::Uncertain
    } else if htoa.repaired > 0 {
        DiscTrackState::Repaired
    } else {
        DiscTrackState::Consistent
    };
    let duration_ms = ms(htoa.sectors.end.saturating_sub(htoa.sectors.start));
    let (suspicious_ranges, suspicious_ranges_total) =
        cap_suspicious_ranges(&htoa.doubtful_ranges, htoa.sectors.start);
    let tc_verified = (mode == RipRipMode::TestAndCopy).then_some(htoa.test_copy_verified);
    DiscTrackDetail {
        number: 0,
        is_data: false,
        duration_ms,
        read_duration_ms: duration_ms,
        pregap_duration_ms: 0,
        state,
        pre_emphasis: htoa.pre_emphasis,
        pre_emphasis_source: map_flag_source(htoa.pre_emphasis_source),
        copy_permitted: false,
        four_channel: false,
        hdcd,
        isrc: None,
        accurate_rip_v1: None,
        accurate_rip_v2: None,
        accurate_rip_total: 0,
        accurate_rip_shift: None,
        ctdb: 0,
        ctdb_total: 0,
        test_copy_verified: tc_verified,
        test_copy_inconclusive: htoa.test_copy_inconclusive,
        reread_sectors: htoa.reread,
        voted_sectors: htoa.voted,
        repaired_samples: htoa.repaired,
        missing_edge_samples: htoa.missing_edge_samples,
        damaged_duration_ms: ms(htoa.doubtful) + u64::from(htoa.repaired) * 10 / 441,
        suspicious_ranges,
        suspicious_ranges_total,
    }
}

/// Builds the full judged track list (preserving data and skipped tracks from
/// the TOC) from a completed [`Rip`].
pub(crate) fn judged_tracks_from_rip(
    rip: &Rip,
    hdcd_by_track: &std::collections::HashMap<u8, bool>,
) -> (Option<DiscTrackDetail>, Vec<DiscTrackDetail>) {
    let (_, mut tracks) = initial_tracks_from_toc(&rip.toc);
    let mode = rip.options.mode;
    for detail in &mut tracks {
        if detail.is_data {
            continue;
        }
        let num = detail.number as u8;
        if let Some(ripped) = rip.tracks.iter().find(|t| t.entry.number == num) {
            let hdcd = hdcd_by_track.get(&num).copied().unwrap_or(false);
            *detail = judged_track(ripped, mode, rip.ctdb_total_submissions, hdcd);
        } else if rip.partial {
            detail.state = DiscTrackState::Skipped;
        }
    }
    let htoa = rip.htoa.as_ref().map(|h| {
        let hdcd = hdcd_by_track.get(&0).copied().unwrap_or(false);
        judged_htoa(h, mode, hdcd)
    });
    (htoa, tracks)
}

/// Strict auto-add gate: ONLY auto-add when every track and any HTOA are sure,
/// non-partial, strict edges satisfied, and Test & Copy verified when enabled.
pub(crate) fn can_auto_add(rip: &Rip) -> bool {
    if rip.partial || !rip.sure() {
        return false;
    }
    if rip.options.mode == RipRipMode::TestAndCopy {
        let tracks_ok = rip
            .tracks
            .iter()
            .all(|t| t.test_copy_verified && !t.test_copy_inconclusive);
        let htoa_ok = rip
            .htoa
            .as_ref()
            .is_none_or(|h| h.test_copy_verified && !h.test_copy_inconclusive);
        if !tracks_ok || !htoa_ok {
            return false;
        }
    }
    true
}

/// Counts uncertain tracks (including HTOA if uncertain).
pub(crate) fn count_uncertain(htoa: Option<&DiscTrackDetail>, tracks: &[DiscTrackDetail]) -> u32 {
    let track_uncertain = tracks
        .iter()
        .filter(|t| t.state == DiscTrackState::Uncertain)
        .count();
    let htoa_uncertain = usize::from(htoa.is_some_and(|h| h.state == DiscTrackState::Uncertain));
    u32::try_from(track_uncertain + htoa_uncertain).unwrap_or(u32::MAX)
}

/// Paginates editions for `DiscDetail` and returns `(page, total, next_cursor)`.
pub(crate) fn paginate_editions(
    albums: &[Album],
    limit: usize,
    offset: usize,
) -> (Vec<DiscEdition>, u32, Option<String>) {
    let ids = edition_ids(albums);
    let total = u32::try_from(albums.len()).unwrap_or(u32::MAX);
    let end = offset.saturating_add(limit).min(albums.len());
    let page = albums
        .get(offset..end)
        .unwrap_or_default()
        .iter()
        .zip(ids.get(offset..end).unwrap_or_default())
        .map(|(album, id)| album_to_edition(album, id.clone()))
        .collect();
    let next = (end < albums.len()).then(|| encode_cursor(end));
    (page, total, next)
}

/// Context for building a `DiscDetail` from a `StoredRipReport`.
pub(crate) struct ReportDetailContext {
    pub(crate) media_rev: Option<u64>,
    pub(crate) in_library: bool,
    pub(crate) release_id: Option<ReleaseId>,
    pub(crate) destination_dir: Option<String>,
    pub(crate) editions_limit: usize,
    pub(crate) editions_offset: usize,
}

/// Builds a `DiscDetail` from a `StoredRipReport` and context.
pub(crate) fn disc_detail_from_report(
    report: &StoredRipReport,
    ctx: ReportDetailContext,
) -> DiscDetail {
    let (editions, editions_total, next_editions_cursor) =
        paginate_editions(&report.editions, ctx.editions_limit, ctx.editions_offset);
    DiscDetail {
        media_rev: ctx.media_rev,
        disc_id: report.disc_id.clone(),
        accurate_rip_id: report.accurate_rip_id.clone(),
        cddb_id: report.cddb_id.clone(),
        ctdb_tocid: report.ctdb_tocid.clone(),
        barcode: report.barcode.clone(),
        in_library: ctx.in_library,
        release_id: ctx.release_id,
        known_rips: report.known_rips,
        accuraterip_status: report.accuraterip_status.clone(),
        ctdb_status: report.ctdb_status.clone(),
        metadata_status: report.metadata_status.clone(),
        has_cover: report.has_cover,
        editions,
        editions_total,
        next_editions_cursor,
        selected_edition: report.selected_edition.clone(),
        manual_metadata: report.manual_metadata.clone(),
        submit_url: report.submit_url.clone(),
        htoa: report.htoa.clone(),
        tracks: report.tracks.clone(),
        destination_dir: ctx.destination_dir,
        log_available: report.log_available,
        log_blake3: report.log_blake3.clone(),
        last_verify_ok: report.last_verify_ok,
    }
}

/// Ensures a `DiscDriveDetail` fits strictly within `max_bytes` while
/// preserving forward cursor progress whenever possible. Returns
/// `Err(RpcError)` if even after stripping all optional/display fields the
/// serialized payload cannot fit within `max_bytes`.
pub(crate) fn shrink_detail_to_fit(
    mut detail: DiscDriveDetail,
    max_bytes: usize,
) -> Result<DiscDriveDetail, ritornel_contract::RpcError> {
    let fits = |d: &DiscDriveDetail| serde_json::to_vec(d).is_ok_and(|b| b.len() <= max_bytes);
    if fits(&detail) {
        return Ok(detail);
    }

    // 1. Pop extra editions down to 1 while updating next_editions_cursor so
    //    pagination strictly advances.
    if let Some((base_offset, total)) = detail.disc.as_ref().and_then(|disc| {
        (disc.editions.len() > 1).then(|| {
            let initial_len = disc.editions.len();
            let base = disc
                .next_editions_cursor
                .as_deref()
                .and_then(decode_cursor)
                .map(|end| end.saturating_sub(initial_len))
                .unwrap_or_else(|| (disc.editions_total as usize).saturating_sub(initial_len));
            (base, disc.editions_total as usize)
        })
    }) {
        while detail
            .disc
            .as_ref()
            .is_some_and(|disc| disc.editions.len() > 1)
        {
            if let Some(ref mut disc) = detail.disc {
                disc.editions.pop();
                let new_end = base_offset.saturating_add(disc.editions.len());
                disc.next_editions_cursor = (new_end < total).then(|| encode_cursor(new_end));
            }
            if fits(&detail) {
                return Ok(detail);
            }
        }
    }

    // 2. Shrink edition display fields and problem text.
    for cap in [128_usize, 64, 32, 16] {
        if let Some(ref mut disc) = detail.disc {
            for ed in &mut disc.editions {
                ed.note = ed.note.as_deref().map(|s| truncate_utf8(s, cap));
                ed.title = truncate_utf8(&ed.title, cap);
                ed.artist = truncate_utf8(&ed.artist, cap);
                ed.disc_subtitle = ed.disc_subtitle.as_deref().map(|s| truncate_utf8(s, cap));
                ed.label = ed.label.as_deref().map(|s| truncate_utf8(s, cap));
                ed.catalog_number = ed.catalog_number.as_deref().map(|s| truncate_utf8(s, cap));
                for t in &mut ed.titles {
                    *t = truncate_utf8(t, cap);
                }
                for a in &mut ed.track_artists {
                    *a = truncate_utf8(a, cap);
                }
            }
        }
        if let Some(ref mut summary) = detail.summary {
            summary.problem = summary.problem.as_deref().map(|s| truncate_utf8(s, cap));
        }
        if let Some(ref mut ws) = detail.workspace {
            ws.problem = ws.problem.as_deref().map(|s| truncate_utf8(s, cap));
        }
        if fits(&detail) {
            return Ok(detail);
        }
    }
    if let Some(ref mut disc) = detail.disc {
        for ed in &mut disc.editions {
            ed.note = None;
            ed.track_artists.clear();
            ed.titles.clear();
        }
    }
    if fits(&detail) {
        return Ok(detail);
    }

    // 3. Progressively cap suspicious_ranges per track (8 -> 4 -> 1 -> 0)
    //    while keeping suspicious_ranges_total accurate.
    for cap in [8_usize, 4, 1, 0] {
        if let Some(ref mut disc) = detail.disc {
            if let Some(ref mut htoa) = disc.htoa {
                let len = u32::try_from(htoa.suspicious_ranges.len()).unwrap_or(u32::MAX);
                htoa.suspicious_ranges_total = htoa.suspicious_ranges_total.max(len);
                htoa.suspicious_ranges.truncate(cap);
            }
            for track in &mut disc.tracks {
                let len = u32::try_from(track.suspicious_ranges.len()).unwrap_or(u32::MAX);
                track.suspicious_ranges_total = track.suspicious_ranges_total.max(len);
                track.suspicious_ranges.truncate(cap);
            }
        }
        if fits(&detail) {
            return Ok(detail);
        }
    }

    // 4. Truncate manual_metadata album/track display strings cleanly.
    for cap in [128_usize, 64, 32, 16, 8, 4] {
        if let Some(ref mut disc) = detail.disc
            && let Some(ref mut mm) = disc.manual_metadata
        {
            mm.title = truncate_utf8(&mm.title, cap);
            mm.artist = truncate_utf8(&mm.artist, cap);
            mm.date = mm.date.as_deref().map(|s| truncate_utf8(s, cap));
            mm.disc_subtitle = mm.disc_subtitle.as_deref().map(|s| truncate_utf8(s, cap));
            mm.genre = mm.genre.as_deref().map(|s| truncate_utf8(s, cap));
            mm.label = mm.label.as_deref().map(|s| truncate_utf8(s, cap));
            mm.catalog_number = mm.catalog_number.as_deref().map(|s| truncate_utf8(s, cap));
            mm.barcode = mm.barcode.as_deref().map(|s| truncate_utf8(s, cap));
            for track in &mut mm.tracks {
                track.title = truncate_utf8(&track.title, cap);
                track.artist = track.artist.as_deref().map(|s| truncate_utf8(s, cap));
                track.composer = track.composer.as_deref().map(|s| truncate_utf8(s, cap));
                track.isrc = track.isrc.as_deref().map(|s| truncate_utf8(s, cap));
            }
        }
        if fits(&detail) {
            return Ok(detail);
        }
    }

    // 5. Strip optional fields including uncapped strings (`selected_edition`,
    //    `barcode`, `profile`, `summary` / `workspace` display fields) so the
    //    `<= max_bytes` post-condition is verified before returning `Ok`.
    if let Some(ref mut disc) = detail.disc {
        if let Some(ref mut mm) = disc.manual_metadata {
            mm.date = None;
            mm.disc_subtitle = None;
            mm.genre = None;
            mm.label = None;
            mm.catalog_number = None;
            mm.barcode = None;
            for track in &mut mm.tracks {
                track.artist = None;
                track.composer = None;
                track.isrc = None;
            }
        }
        disc.destination_dir = None;
        disc.submit_url = None;
        disc.barcode = None;
        disc.ctdb_tocid = None;
        disc.log_blake3 = None;
        for track in &mut disc.tracks {
            track.isrc = None;
        }
    }
    if let Some(ref mut summary) = detail.summary {
        summary.problem = None;
        summary.title = None;
        summary.artist = None;
        summary.edition = None;
    }
    if let Some(ref mut ws) = detail.workspace {
        ws.problem = None;
        ws.title = None;
        ws.artist = None;
        ws.destination_dir = None;
    }
    if fits(&detail) {
        return Ok(detail);
    }
    if let Some(ref mut disc) = detail.disc {
        disc.selected_edition = None;
        disc.manual_metadata = None;
        disc.editions.clear();
        disc.next_editions_cursor = None;
        disc.htoa = None;
    }
    detail.profile = None;
    if let Some(ref mut summary) = detail.summary {
        summary.name.clear();
        summary.vendor.clear();
        summary.product.clear();
        summary.revision.clear();
        summary.disc_id = None;
    }
    if fits(&detail) {
        return Ok(detail);
    }
    if let Some(ref mut disc) = detail.disc {
        disc.disc_id.clear();
        disc.accurate_rip_id.clear();
        disc.cddb_id.clear();
    }
    if fits(&detail) {
        return Ok(detail);
    }
    Err(ritornel_contract::RpcError::new(
        ritornel_contract::ErrorCode::Internal,
        "disc detail exceeds response size limit",
    ))
}

/// Ensures a `DiscDrives` response fits strictly within `max_bytes` while
/// preserving ALL attached drives (never silently dropping drives) and forward
/// cursor progress whenever possible.
pub(crate) fn shrink_list_to_fit(
    mut list: DiscDrives,
    max_bytes: usize,
) -> Result<DiscDrives, ritornel_contract::RpcError> {
    let fits = |l: &DiscDrives| serde_json::to_vec(l).is_ok_and(|b| b.len() <= max_bytes);
    if fits(&list) {
        return Ok(list);
    }
    if list.recoverable_rips.len() > 1 {
        let mut cursor_end = list.next_cursor.as_deref().and_then(decode_cursor);
        while list.recoverable_rips.len() > 1 {
            list.recoverable_rips.pop();
            if let Some(ref mut end) = cursor_end {
                *end = end.saturating_sub(1);
                list.next_cursor = Some(encode_cursor(*end));
            }
            if fits(&list) {
                return Ok(list);
            }
        }
    }
    for cap in [128_usize, 64, 32, 16, 8] {
        for rip in &mut list.recoverable_rips {
            rip.title = rip.title.as_deref().map(|s| truncate_utf8(s, cap));
            rip.artist = rip.artist.as_deref().map(|s| truncate_utf8(s, cap));
            rip.problem = rip.problem.as_deref().map(|s| truncate_utf8(s, cap));
            rip.destination_dir = rip
                .destination_dir
                .as_deref()
                .map(|s| truncate_utf8(s, cap));
        }
        for drive in &mut list.drives {
            drive.name = truncate_utf8(&drive.name, cap);
            drive.vendor = truncate_utf8(&drive.vendor, cap);
            drive.product = truncate_utf8(&drive.product, cap);
            drive.revision = truncate_utf8(&drive.revision, cap);
            drive.title = drive.title.as_deref().map(|s| truncate_utf8(s, cap));
            drive.artist = drive.artist.as_deref().map(|s| truncate_utf8(s, cap));
            drive.problem = drive.problem.as_deref().map(|s| truncate_utf8(s, cap));
            drive.edition = drive.edition.as_deref().map(|s| truncate_utf8(s, cap));
        }
        if fits(&list) {
            return Ok(list);
        }
    }
    for rip in &mut list.recoverable_rips {
        rip.title = None;
        rip.artist = None;
        rip.problem = None;
        rip.destination_dir = None;
    }
    for drive in &mut list.drives {
        drive.title = None;
        drive.artist = None;
        drive.problem = None;
        drive.edition = None;
        drive.disc_id = None;
    }
    if fits(&list) {
        return Ok(list);
    }
    // Recoverable rips are paginated, whereas attached drives must never be
    // silently omitted from `discs.list`.
    if !list.recoverable_rips.is_empty() {
        let mut cursor_end = list.next_cursor.as_deref().and_then(decode_cursor);
        while list.recoverable_rips.pop().is_some() {
            if let Some(ref mut end) = cursor_end {
                *end = end.saturating_sub(1);
                list.next_cursor = Some(encode_cursor(*end));
            }
            if fits(&list) {
                return Ok(list);
            }
        }
    }
    for drive in &mut list.drives {
        drive.name.clear();
        drive.vendor.clear();
        drive.product.clear();
        drive.revision.clear();
    }
    if fits(&list) {
        return Ok(list);
    }
    Err(ritornel_contract::RpcError::new(
        ritornel_contract::ErrorCode::Internal,
        "drive list exceeds response size limit",
    ))
}

/// Parses a `ReleaseId` string stored in workspace manifests or results.
pub(crate) fn parse_release_id(raw: Option<&str>) -> Option<ReleaseId> {
    raw?.parse::<ReleaseId>().ok()
}

/// Reconstructs `DiscEffectiveOptions` strictly from a workspace's `FrozenPlan`
/// and optional committed `report.json` effective options (never from current
/// mutated server settings).
pub(crate) fn effective_options_from_plan(
    manifest: &WorkspaceManifest,
    saved: Option<&DiscEffectiveOptions>,
) -> DiscEffectiveOptions {
    let base = saved.cloned().unwrap_or(DiscEffectiveOptions {
        read_offset: 0,
        offset_source: "unknown".to_owned(),
        rip_mode: parse_rip_mode(&manifest.plan.rip_mode),
        output_format: parse_output_format(&manifest.plan.output_format),
        flac_compression: parse_flac_compression(&manifest.plan.flac_compression),
        gap_mode: parse_gap_mode(&manifest.plan.gap_mode),
        c2_mode: DiscC2Mode::Auto,
        defeat_cache: true,
        overread_lead_in: false,
        overread_lead_out: false,
        speed_limit: None,
        compute_replaygain: manifest.plan.compute_replaygain,
        deemphasize: manifest.plan.deemphasize,
        write_cue: manifest.plan.write_cue,
        write_log: manifest.plan.write_log,
        strict_edges: manifest.plan.strict_edges,
        eject_after_rip: manifest.plan.eject_after_rip,
    });
    DiscEffectiveOptions {
        rip_mode: parse_rip_mode(&manifest.plan.rip_mode),
        output_format: parse_output_format(&manifest.plan.output_format),
        flac_compression: parse_flac_compression(&manifest.plan.flac_compression),
        gap_mode: parse_gap_mode(&manifest.plan.gap_mode),
        compute_replaygain: manifest.plan.compute_replaygain,
        deemphasize: manifest.plan.deemphasize,
        write_cue: manifest.plan.write_cue,
        write_log: manifest.plan.write_log,
        strict_edges: manifest.plan.strict_edges,
        eject_after_rip: manifest.plan.eject_after_rip,
        ..base
    }
}
