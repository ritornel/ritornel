//! Discogs as a [`ReleaseDetailsSource`]: fetches `/releases/<id>` over the
//! authenticated client and maps the JSON into neutral [`ReleaseDetails`].

use std::collections::{BTreeMap, HashSet};
use std::num::NonZeroU64;

use ritornel_source::{
    BoxFuture, Description, DetailArtist, DetailCredit, DetailLabel, DetailMedium, DetailTrack,
    Error, Priority, ReleaseDetails, ReleaseDetailsSource,
};
use serde::Deserialize;

use crate::reply::{length, parse, unexpected, usable, without_number};
use crate::{DESCRIPTION, Discogs, KEY, MAX_REPLY_BYTES};

#[derive(Deserialize)]
struct DiscogsRelease {
    id: NonZeroU64,
    title: String,
    #[serde(default)]
    artists: Vec<DiscogsArtist>,
    #[serde(default)]
    tracklist: Vec<DiscogsTrackLine>,
    #[serde(default, deserialize_with = "usable")]
    formats: Vec<DiscogsFormat>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    year: Option<u64>,
    #[serde(default)]
    released: Option<String>,
    #[serde(default)]
    master_id: Option<u64>,
    #[serde(default, deserialize_with = "usable")]
    identifiers: Vec<DiscogsIdentifier>,
    #[serde(default, deserialize_with = "usable")]
    images: Vec<DiscogsImage>,
    #[serde(default, deserialize_with = "usable")]
    labels: Vec<DiscogsLabel>,
    #[serde(default, deserialize_with = "usable")]
    genres: Vec<String>,
    #[serde(default, deserialize_with = "usable")]
    styles: Vec<String>,
}

#[derive(Deserialize)]
struct DiscogsArtist {
    #[serde(default)]
    id: u64,
    name: String,
    #[serde(default)]
    anv: String,
    #[serde(default)]
    join: String,
}

#[derive(Deserialize)]
struct DiscogsFormat {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    qty: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    descriptions: Vec<String>,
}

#[derive(Deserialize)]
struct DiscogsIdentifier {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    value: String,
}

#[derive(Deserialize)]
struct DiscogsImage {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    uri: String,
}

#[derive(Deserialize)]
struct DiscogsLabel {
    name: String,
    #[serde(default)]
    catno: String,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum LineKind {
    Track,
    Heading,
    Index,
}

#[derive(Deserialize)]
struct DiscogsTrackLine {
    #[serde(rename = "type_")]
    kind: LineKind,
    #[serde(default)]
    position: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    duration: String,
    #[serde(default)]
    artists: Vec<DiscogsArtist>,
    #[serde(default)]
    sub_tracks: Vec<DiscogsTrackLine>,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn is_release_number(id: &str) -> bool {
    !id.starts_with('0')
        && (1..=19).contains(&id.len())
        && id.bytes().all(|byte| byte.is_ascii_digit())
}

fn format_join(raw: &str, is_last: bool) -> String {
    if is_last {
        return String::new();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "," {
        return ", ".to_owned();
    }
    if trimmed.starts_with([',', ';']) {
        format!("{trimmed} ")
    } else {
        format!(" {trimmed} ")
    }
}

fn read_credit(parts: &[DiscogsArtist]) -> DetailCredit {
    let valid: Vec<_> = parts
        .iter()
        .filter_map(|artist| {
            let raw = if !artist.anv.trim().is_empty() {
                artist.anv.trim()
            } else {
                artist.name.trim()
            };
            let name = without_number(raw).trim();
            (!name.is_empty()).then_some((artist, name.to_owned()))
        })
        .collect();
    let len = valid.len();
    let artists = valid
        .into_iter()
        .enumerate()
        .map(|(idx, (artist, name))| DetailArtist {
            name,
            sort_name: None,
            join_phrase: format_join(&artist.join, idx + 1 == len),
            id: (artist.id != 0).then(|| artist.id.to_string()),
        })
        .collect();
    DetailCredit { artists }
}

fn normalize_date(released: Option<String>, year: Option<u64>) -> Option<String> {
    if let Some(raw) = non_empty(released)
        && raw != "0"
        && !raw.eq_ignore_ascii_case("unknown")
    {
        let mut parts: Vec<&str> = raw.split('-').collect();
        while parts.len() > 1 && parts.last().is_some_and(|p| *p == "00" || *p == "0") {
            parts.pop();
        }
        let cleaned = parts.join("-");
        if !cleaned.is_empty() && cleaned != "0" && cleaned != "0000" {
            return Some(cleaned);
        }
    }
    year.filter(|&y| (1000..=9999).contains(&y))
        .map(|y| y.to_string())
}

fn read_barcode(identifiers: &[DiscogsIdentifier]) -> Option<String> {
    identifiers.iter().find_map(|ident| {
        if !ident.kind.eq_ignore_ascii_case("barcode") {
            return None;
        }
        let trimmed = ident.value.trim();
        if trimmed.is_empty() {
            return None;
        }
        let compact: String = trimmed
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if !compact.is_empty() && compact.bytes().all(|b| b.is_ascii_digit()) {
            Some(compact)
        } else {
            Some(trimmed.to_owned())
        }
    })
}

fn read_types(formats: &[DiscogsFormat]) -> (Option<String>, Vec<String>) {
    let mut primary = None;
    let mut secondary = Vec::new();
    let mut seen = HashSet::new();
    for format in formats {
        for desc in &format.descriptions {
            let trimmed = desc.trim();
            match trimmed {
                "Album" | "EP" | "Single" if primary.is_none() => {
                    primary = Some(trimmed.to_owned());
                }
                "Compilation" | "Live" | "Remix" | "Soundtrack" | "Demo" | "Mixtape"
                | "Spokenword" | "Broadcast" | "Audiobook"
                    if seen.insert(trimmed.to_ascii_lowercase()) =>
                {
                    secondary.push(trimmed.to_owned());
                }
                _ => {}
            }
        }
    }
    (primary, secondary)
}

fn expand_formats(formats: &[DiscogsFormat]) -> Vec<String> {
    let mut out = Vec::new();
    for format in formats {
        let Some(name) = non_empty(format.name.clone()) else {
            continue;
        };
        let qty = format
            .qty
            .as_deref()
            .and_then(|q| q.trim().parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, 99);
        for _ in 0..qty {
            out.push(name.clone());
        }
    }
    out
}

/// Medium family derived from a Discogs position prefix, heading, or format
/// name so distinct physical media (e.g. `CD1-1` and `DVD1-1`) never merge
/// into one bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum MediumFamily {
    Audio,
    Vinyl,
    Cassette,
    Dvd,
    BluRay,
    Video,
    Vhs,
}

impl MediumFamily {
    fn is_non_audio_video(self) -> bool {
        matches!(self, Self::Dvd | Self::BluRay | Self::Video | Self::Vhs)
    }

    fn default_format(self) -> Option<&'static str> {
        match self {
            Self::Audio => None,
            Self::Vinyl => Some("Vinyl"),
            Self::Cassette => Some("Cassette"),
            Self::Dvd => Some("DVD"),
            Self::BluRay => Some("Blu-ray"),
            Self::Video => Some("Video"),
            Self::Vhs => Some("VHS"),
        }
    }

    fn from_format_name(name: &str) -> Self {
        let lower = name.trim().to_ascii_lowercase();
        if lower.starts_with("dvd") || lower.starts_with("hd-dvd") || lower.starts_with("hd dvd") {
            Self::Dvd
        } else if lower.starts_with("blu-ray")
            || lower.starts_with("bluray")
            || lower == "bd"
            || lower.starts_with("bd-")
            || lower.starts_with("bd ")
        {
            Self::BluRay
        } else if lower.starts_with("vhs") {
            Self::Vhs
        } else if lower.starts_with("video")
            || lower == "vcd"
            || lower == "svcd"
            || lower.starts_with("laserdisc")
        {
            Self::Video
        } else if lower.starts_with("vinyl") || lower == "lp" || lower.starts_with("lp ") {
            Self::Vinyl
        } else if lower.starts_with("cassette") || lower.starts_with("tape") {
            Self::Cassette
        } else {
            Self::Audio
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct BucketKey {
    family: MediumFamily,
    disc: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BucketHint {
    key: BucketKey,
    format: Option<&'static str>,
}

/// Matches a leading medium family keyword (longest match first) when followed
/// by a non-alphabetic boundary, returning `(family, format_hint, remainder)`.
fn strip_family_prefix(raw: &str) -> Option<(MediumFamily, Option<&'static str>, &str)> {
    const PREFIXES: &[(&str, MediumFamily, Option<&'static str>)] = &[
        ("blu-ray", MediumFamily::BluRay, Some("Blu-ray")),
        ("bluray", MediumFamily::BluRay, Some("Blu-ray")),
        ("dvd-rom", MediumFamily::Dvd, Some("DVD")),
        ("dvd-v", MediumFamily::Dvd, Some("DVD")),
        ("dvd-a", MediumFamily::Dvd, Some("DVD")),
        ("cassette", MediumFamily::Cassette, Some("Cassette")),
        ("shm-cd", MediumFamily::Audio, Some("SHM-CD")),
        ("video", MediumFamily::Video, Some("Video")),
        ("vinyl", MediumFamily::Vinyl, Some("Vinyl")),
        ("sacd", MediumFamily::Audio, Some("SACD")),
        ("hdcd", MediumFamily::Audio, Some("HDCD")),
        ("disc", MediumFamily::Audio, None),
        ("tape", MediumFamily::Cassette, Some("Cassette")),
        ("bd-r", MediumFamily::BluRay, Some("Blu-ray")),
        ("dvd", MediumFamily::Dvd, Some("DVD")),
        ("vhs", MediumFamily::Vhs, Some("VHS")),
        ("vid", MediumFamily::Video, Some("Video")),
        ("cd", MediumFamily::Audio, Some("CD")),
        ("bd", MediumFamily::BluRay, Some("Blu-ray")),
        ("lp", MediumFamily::Vinyl, Some("Vinyl")),
    ];
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    for &(prefix, family, format) in PREFIXES {
        if !lower.starts_with(prefix) {
            continue;
        }
        let rest = trimmed.get(prefix.len()..)?;
        if rest.bytes().next().is_some_and(|b| b.is_ascii_alphabetic()) {
            continue;
        }
        return Some((family, format, rest));
    }
    None
}

fn split_track_sep(text: &str) -> Option<(&str, &str)> {
    text.split_once('-').or_else(|| text.split_once('.'))
}

/// Parses a Discogs track position such as `"1-1"`, `"2.03"`, `"CD1-1"`,
/// `"Disc 2-1"`, `"DVD1-1"`, `"BD-1"`, or `"Video-1"` into its medium bucket
/// hint and track number. Plain positions such as `"1"` or `"A1"` return
/// `(None, trimmed)`.
fn parse_disc_position(raw: &str) -> (Option<BucketHint>, String) {
    let trimmed = raw.trim();
    if let Some((family, format, rest)) = strip_family_prefix(trimmed) {
        let rest = rest.trim();
        if let Some((disc_part, track_part)) = split_track_sep(rest) {
            let disc_part = disc_part.trim();
            let track_part = track_part.trim();
            if !track_part.is_empty() {
                if disc_part.is_empty() {
                    let hint = BucketHint {
                        key: BucketKey { family, disc: 1 },
                        format,
                    };
                    return (Some(hint), track_part.to_owned());
                }
                if disc_part.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(disc) = disc_part.parse::<u32>()
                    && disc > 0
                {
                    let hint = BucketHint {
                        key: BucketKey { family, disc },
                        format,
                    };
                    return (Some(hint), track_part.to_owned());
                }
            }
        }
        // Non-audio video positions frequently omit a separator (e.g. "Video",
        // "Video 1", "Video1", "DVD1"). Keep them isolated from audio CDs.
        if family.is_non_audio_video() {
            let hint = BucketHint {
                key: BucketKey { family, disc: 1 },
                format,
            };
            let track_num = if rest.is_empty() {
                trimmed.to_owned()
            } else {
                rest.to_owned()
            };
            return (Some(hint), track_num);
        }
        return (None, trimmed.to_owned());
    }

    let Some((prefix, rest)) = split_track_sep(trimmed) else {
        return (None, trimmed.to_owned());
    };
    let rest = rest.trim();
    let digits = prefix.trim();
    if !rest.is_empty()
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && let Ok(disc) = digits.parse::<u32>()
        && disc > 0
    {
        let hint = BucketHint {
            key: BucketKey {
                family: MediumFamily::Audio,
                disc,
            },
            format: None,
        };
        return (Some(hint), rest.to_owned());
    }
    (None, trimmed.to_owned())
}

/// Parses a Discogs heading such as `"Disc 1"`, `"CD 2: Live"`,
/// `"Disc 2 - Bonus"`, `"DVD"`, or `"Video: Extras"` into a medium bucket hint
/// and optional subtitle.
fn parse_heading_disc(title: &str) -> Option<(BucketHint, Option<String>)> {
    let trimmed = title.trim();
    let lower = trimmed.to_ascii_lowercase();
    let (family, format, rest) = if lower.starts_with("videos")
        && trimmed
            .get(6..)
            .is_some_and(|r| !r.bytes().next().is_some_and(|b| b.is_ascii_alphabetic()))
    {
        (MediumFamily::Video, Some("Video"), trimmed.get(6..)?)
    } else {
        strip_family_prefix(trimmed)?
    };
    let after_prefix = rest.trim_start();
    let digit_end = after_prefix.bytes().take_while(u8::is_ascii_digit).count();
    let (disc, remainder) = if digit_end > 0 {
        let disc: u32 = after_prefix.get(..digit_end)?.parse().ok()?;
        if disc == 0 {
            return None;
        }
        (disc, after_prefix.get(digit_end..)?.trim())
    } else if format.is_some() {
        // Bare or punctuated medium headings such as "CD", "DVD", "DVD: Live",
        // "Blu-ray - Bonus", "Video" default to disc 1; require either end of
        // text or explicit subtitle punctuation so song/section titles starting
        // with "Video ..." are not misclassified.
        if !after_prefix.is_empty()
            && !after_prefix.starts_with(':')
            && !after_prefix.starts_with('-')
            && !after_prefix.starts_with('–')
        {
            return None;
        }
        (1, after_prefix)
    } else {
        // Generic "Disc" heading requires an explicit disc number.
        return None;
    };
    let subtitle = remainder
        .strip_prefix(':')
        .or_else(|| remainder.strip_prefix('-'))
        .or_else(|| remainder.strip_prefix('–'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let hint = BucketHint {
        key: BucketKey { family, disc },
        format,
    };
    Some((hint, subtitle))
}

struct DiscBucket {
    title: Option<String>,
    format: Option<String>,
    tracks: Vec<DetailTrack>,
}

fn bucket_entry(
    buckets: &mut BTreeMap<BucketKey, DiscBucket>,
    hint: BucketHint,
) -> &mut DiscBucket {
    let bucket = buckets.entry(hint.key).or_insert_with(|| DiscBucket {
        title: None,
        format: None,
        tracks: Vec::new(),
    });
    if bucket.format.is_none()
        && let Some(format) = hint.format
    {
        bucket.format = Some(format.to_owned());
    }
    bucket
}

fn push_track(
    buckets: &mut BTreeMap<BucketKey, DiscBucket>,
    inherited: Option<BucketHint>,
    line: &DiscogsTrackLine,
) {
    let (pos_hint, track_num) = parse_disc_position(&line.position);
    let hint = pos_hint.or(inherited).unwrap_or(BucketHint {
        key: BucketKey {
            family: MediumFamily::Audio,
            disc: 1,
        },
        format: None,
    });
    let bucket = bucket_entry(buckets, hint);
    let position = bucket.tracks.len() as u32 + 1;
    let number = if track_num.is_empty() {
        position.to_string()
    } else {
        track_num
    };
    let duration_ms = length(&line.duration).map(|d| d.as_millis() as u64);
    bucket.tracks.push(DetailTrack {
        position,
        number,
        title: line.title.trim().to_owned(),
        artist: read_credit(&line.artists),
        duration_ms,
        recording_id: None,
        track_id: None,
        isrcs: Vec::new(),
    });
}

fn push_index(
    buckets: &mut BTreeMap<BucketKey, DiscBucket>,
    inherited: Option<BucketHint>,
    line: &DiscogsTrackLine,
) {
    let parent_hint = parse_disc_position(&line.position)
        .0
        .or_else(|| parse_heading_disc(&line.position).map(|(hint, _)| hint))
        .or_else(|| parse_heading_disc(&line.title).map(|(hint, _)| hint))
        .or(inherited);
    for sub in &line.sub_tracks {
        match sub.kind {
            LineKind::Track => push_track(buckets, parent_hint, sub),
            LineKind::Index => push_index(buckets, parent_hint, sub),
            LineKind::Heading => {}
        }
    }
}

fn take_format_for_bucket(
    remaining: &mut [Option<String>],
    fallback: Option<&str>,
    key: BucketKey,
    explicit: Option<String>,
) -> Option<String> {
    if let Some(slot) = remaining.iter_mut().find(|slot| {
        slot.as_deref()
            .is_some_and(|name| MediumFamily::from_format_name(name) == key.family)
    }) {
        return slot.take();
    }
    if explicit.is_some() {
        return explicit;
    }
    if let Some(default_fmt) = key.family.default_format() {
        return Some(default_fmt.to_owned());
    }
    if let Some(slot) = remaining.iter_mut().find(|slot| slot.is_some()) {
        return slot.take();
    }
    fallback.map(str::to_owned)
}

fn read_media(tracklist: &[DiscogsTrackLine], formats: &[DiscogsFormat]) -> Vec<DetailMedium> {
    let mut buckets: BTreeMap<BucketKey, DiscBucket> = BTreeMap::new();
    let mut heading_hint: Option<BucketHint> = None;

    for line in tracklist {
        match line.kind {
            LineKind::Heading => {
                if let Some((hint, subtitle)) = parse_heading_disc(&line.title) {
                    heading_hint = Some(hint);
                    let bucket = bucket_entry(&mut buckets, hint);
                    if bucket.title.is_none() {
                        bucket.title = subtitle;
                    }
                }
            }
            LineKind::Track => push_track(&mut buckets, heading_hint, line),
            LineKind::Index => push_index(&mut buckets, heading_hint, line),
        }
    }

    let format_list = expand_formats(formats);
    let fallback_format = format_list.first().cloned();
    let mut remaining: Vec<Option<String>> = format_list.into_iter().map(Some).collect();
    buckets
        .into_iter()
        .filter(|(_, bucket)| !bucket.tracks.is_empty())
        .enumerate()
        .map(|(idx, (key, bucket))| {
            let format = take_format_for_bucket(
                &mut remaining,
                fallback_format.as_deref(),
                key,
                bucket.format,
            );
            DetailMedium {
                position: idx as u32 + 1,
                title: bucket.title,
                format,
                disc_ids: Vec::new(),
                pregap: None,
                tracks: bucket.tracks,
            }
        })
        .collect()
}

/// Parses a Discogs `/releases/<id>` JSON body into neutral [`ReleaseDetails`].
pub fn read_release_details(body: &str) -> Result<ReleaseDetails, Error> {
    let release: DiscogsRelease = parse("release", body)?;
    let title =
        non_empty(Some(release.title)).ok_or_else(|| unexpected("release", "title is empty"))?;

    let mut seen_labels = HashSet::new();
    let mut labels = Vec::new();
    for label in release.labels {
        let name = without_number(label.name.trim()).trim().to_owned();
        if name.is_empty() {
            continue;
        }
        let catalog_number =
            non_empty(Some(label.catno)).filter(|c| !c.eq_ignore_ascii_case("none"));
        let key = (
            name.to_ascii_lowercase(),
            catalog_number.as_ref().map(|c| c.to_ascii_lowercase()),
        );
        if seen_labels.insert(key) {
            labels.push(DetailLabel {
                name,
                catalog_number,
            });
        }
    }

    let mut seen_genres = HashSet::new();
    let mut genres = Vec::new();
    for item in release.genres.into_iter().chain(release.styles) {
        let trimmed = item.trim();
        if !trimmed.is_empty() && seen_genres.insert(trimmed.to_ascii_lowercase()) {
            genres.push(trimmed.to_owned());
        }
    }

    let mut primary_urls = Vec::new();
    let mut secondary_urls = Vec::new();
    for image in release.images {
        let uri = image.uri.trim();
        if uri.is_empty() {
            continue;
        }
        if image.kind == "primary" {
            primary_urls.push(uri.to_owned());
        } else {
            secondary_urls.push(uri.to_owned());
        }
    }
    let has_front_cover = !primary_urls.is_empty();
    let mut cover_urls = primary_urls;
    cover_urls.extend(secondary_urls);

    let packaging = release
        .formats
        .iter()
        .find_map(|f| non_empty(f.text.clone()));
    let (primary_type, secondary_types) = read_types(&release.formats);
    let media = read_media(&release.tracklist, &release.formats);

    Ok(ReleaseDetails {
        source: KEY,
        release_id: release.id.to_string(),
        group_id: release
            .master_id
            .filter(|&id| id != 0)
            .map(|id| id.to_string()),
        title,
        artist: read_credit(&release.artists),
        date: normalize_date(release.released, release.year),
        first_date: None,
        country: non_empty(release.country),
        barcode: read_barcode(&release.identifiers),
        status: None,
        disambiguation: None,
        packaging,
        primary_type,
        secondary_types,
        labels,
        genres,
        has_front_cover,
        cover_urls,
        media,
    })
}

impl ReleaseDetailsSource for Discogs {
    fn description(&self) -> &Description {
        &DESCRIPTION
    }

    fn release_details<'a>(
        &'a self,
        release_id: &'a str,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseDetails>, Error>> {
        self.client
            .operation(self.ask_release_details(release_id, priority))
    }

    fn stop(&self) {
        self.client.stop();
    }
}

impl Discogs {
    async fn ask_release_details(
        &self,
        release_id: &str,
        priority: Priority,
    ) -> Result<Option<ReleaseDetails>, Error> {
        if !is_release_number(release_id) {
            return Err(Error::unreadable(
                "Discogs release ID must be a positive integer",
            ));
        }
        let path = format!("releases/{release_id}");
        let mut lookup = self.client.join(priority);
        let reply = lookup.get(&path, MAX_REPLY_BYTES).await?;
        drop(lookup);
        if reply.status == 404 {
            return Ok(None);
        }
        if reply.status != 200 {
            return Err(unexpected(
                "release",
                format_args!("status {}", reply.status),
            ));
        }
        read_release_details(&reply.body).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::fake::FakeDiscogs;
    use crate::token::Token;

    fn sample_multi_disc() -> String {
        json!({
            "id": 70010099,
            "master_id": 70020088,
            "title": "Salt & Glass",
            "country": "UK",
            "year": 2018,
            "released": "2018-04-00",
            "artists": [
                {"id": 501, "name": "Orla Finch (2)", "anv": "", "join": "&"},
                {"id": 502, "name": "The Lanterns", "anv": "Lanterns", "join": ""}
            ],
            "formats": [
                {
                    "name": "CD",
                    "qty": "2",
                    "text": "Digipak",
                    "descriptions": ["Album", "Live"]
                }
            ],
            "identifiers": [
                {"type": "Matrix / Runout", "value": "ABC-123"},
                {"type": "Barcode", "value": "0 12345 67890 1"}
            ],
            "labels": [
                {"name": "Harbour Press (3)", "catno": "HAR-042"},
                {"name": "North Wind", "catno": "none"}
            ],
            "genres": ["Folk, World, & Country"],
            "styles": ["Chamber Folk", "Folk, World, & Country"],
            "images": [
                {"type": "secondary", "uri": "https://img.example/back.jpg"},
                {"type": "primary", "uri": "https://img.example/front.jpg"}
            ],
            "tracklist": [
                {"type_": "heading", "position": "", "title": "Disc 1: Harbour Side"},
                {"type_": "track", "position": "1-1", "title": "Low Tide", "duration": "3:32"},
                {"type_": "track", "position": "1-2", "title": "Drift", "duration": "4:05"},
                {"type_": "heading", "position": "", "title": "CD 2 - Night Watch"},
                {
                    "type_": "track",
                    "position": "CD2-1",
                    "title": "Fog Bell",
                    "duration": "5:00",
                    "artists": [{"id": 502, "name": "The Lanterns", "anv": "", "join": ""}]
                }
            ]
        })
        .to_string()
    }

    #[test]
    fn parses_multi_disc_discogs_release_details() {
        let details = read_release_details(&sample_multi_disc()).unwrap();
        assert_eq!(details.source, "discogs");
        assert_eq!(details.release_id, "70010099");
        assert_eq!(details.group_id.as_deref(), Some("70020088"));
        assert_eq!(details.title, "Salt & Glass");
        assert_eq!(details.artist.text(), "Orla Finch & Lanterns");
        assert_eq!(details.artist.names(), ["Orla Finch", "Lanterns"]);
        assert_eq!(details.artist.ids(), ["501", "502"]);
        assert_eq!(details.date.as_deref(), Some("2018-04"));
        assert_eq!(details.country.as_deref(), Some("UK"));
        assert_eq!(details.barcode.as_deref(), Some("012345678901"));
        assert_eq!(details.packaging.as_deref(), Some("Digipak"));
        assert_eq!(details.primary_type.as_deref(), Some("Album"));
        assert_eq!(details.secondary_types, ["Live"]);
        assert_eq!(
            details.labels,
            vec![
                DetailLabel {
                    name: "Harbour Press".to_owned(),
                    catalog_number: Some("HAR-042".to_owned()),
                },
                DetailLabel {
                    name: "North Wind".to_owned(),
                    catalog_number: None,
                },
            ]
        );
        assert_eq!(details.genres, ["Folk, World, & Country", "Chamber Folk"]);
        assert!(details.has_front_cover);
        assert_eq!(
            details.cover_urls,
            [
                "https://img.example/front.jpg",
                "https://img.example/back.jpg"
            ]
        );
        assert_eq!(details.media.len(), 2);
        assert_eq!(details.media[0].position, 1);
        assert_eq!(details.media[0].title.as_deref(), Some("Harbour Side"));
        assert_eq!(details.media[0].format.as_deref(), Some("CD"));
        assert_eq!(details.media[0].tracks.len(), 2);
        assert_eq!(details.media[0].tracks[0].duration_ms, Some(212_000));
        assert_eq!(details.media[1].position, 2);
        assert_eq!(details.media[1].title.as_deref(), Some("Night Watch"));
        assert_eq!(details.media[1].tracks.len(), 1);
        assert_eq!(details.media[1].tracks[0].artist.text(), "The Lanterns");
    }

    #[test]
    fn parses_single_disc_release_without_disc_prefixes() {
        let body = json!({
            "id": 70010100,
            "title": "Single Disc",
            "year": 2020,
            "artists": [{"id": 10, "name": "Ada Wren", "anv": "", "join": ""}],
            "formats": [{"name": "CD", "qty": "1"}],
            "tracklist": [
                {"type_": "track", "position": "1", "title": "First", "duration": "2:00"},
                {"type_": "track", "position": "2", "title": "Second", "duration": "3:00"}
            ]
        })
        .to_string();
        let details = read_release_details(&body).unwrap();
        assert_eq!(details.media.len(), 1);
        assert_eq!(details.media[0].position, 1);
        assert_eq!(details.media[0].tracks.len(), 2);
        assert_eq!(details.date.as_deref(), Some("2020"));
    }

    #[test]
    fn separates_cd_dvd_and_video_media_and_inherits_index_buckets() {
        let body = json!({
            "id": 70010101,
            "title": "Deluxe Edition",
            "year": 2021,
            "artists": [{"id": 10, "name": "Ada Wren", "anv": "", "join": ""}],
            "formats": [
                {"name": "CD", "qty": "2"},
                {"name": "DVD", "qty": "1"}
            ],
            "tracklist": [
                {"type_": "track", "position": "CD1-1", "title": "Track One", "duration": "3:00"},
                {"type_": "track", "position": "CD1-2", "title": "Track Two", "duration": "3:10"},
                {
                    "type_": "index",
                    "position": "CD2-1",
                    "title": "Harbour Suite",
                    "sub_tracks": [
                        {"type_": "track", "position": "a", "title": "Part I", "duration": "2:00"},
                        {"type_": "track", "position": "b", "title": "Part II", "duration": "2:30"}
                    ]
                },
                {
                    "type_": "track",
                    "position": "DVD1-1",
                    "title": "Concert Film",
                    "duration": "45:00"
                },
                {"type_": "track", "position": "Video-1", "title": "Promo Clip", "duration": "4:00"}
            ]
        })
        .to_string();
        let details = read_release_details(&body).unwrap();
        assert_eq!(details.media.len(), 4);

        // CD1: 2 tracks, never merged with DVD1-1.
        assert_eq!(details.media[0].position, 1);
        assert_eq!(details.media[0].format.as_deref(), Some("CD"));
        assert_eq!(details.media[0].tracks.len(), 2);
        assert_eq!(details.media[0].tracks[0].title, "Track One");
        assert_eq!(details.media[0].tracks[1].title, "Track Two");

        // CD2: index sub-tracks inherited parent's CD2 bucket.
        assert_eq!(details.media[1].position, 2);
        assert_eq!(details.media[1].format.as_deref(), Some("CD"));
        assert_eq!(details.media[1].tracks.len(), 2);
        assert_eq!(details.media[1].tracks[0].title, "Part I");
        assert_eq!(details.media[1].tracks[1].title, "Part II");

        // DVD1: isolated non-audio medium with DVD format.
        assert_eq!(details.media[2].position, 3);
        assert_eq!(details.media[2].format.as_deref(), Some("DVD"));
        assert_eq!(details.media[2].tracks.len(), 1);
        assert_eq!(details.media[2].tracks[0].title, "Concert Film");

        // Video: isolated non-audio medium with Video format (not labeled CD).
        assert_eq!(details.media[3].position, 4);
        assert_eq!(details.media[3].format.as_deref(), Some("Video"));
        assert_eq!(details.media[3].tracks.len(), 1);
        assert_eq!(details.media[3].tracks[0].title, "Promo Clip");
    }

    #[test]
    fn secondary_only_images_do_not_set_has_front_cover() {
        let body = json!({
            "id": 70010102,
            "title": "Back Cover Only",
            "year": 2022,
            "artists": [{"id": 10, "name": "Ada Wren", "anv": "", "join": ""}],
            "formats": [{"name": "CD", "qty": "1"}],
            "images": [
                {"type": "secondary", "uri": "https://img.example/back.jpg"},
                {"type": "secondary", "uri": "https://img.example/disc.jpg"}
            ],
            "tracklist": [
                {"type_": "track", "position": "1", "title": "Only Track", "duration": "3:00"}
            ]
        })
        .to_string();
        let details = read_release_details(&body).unwrap();
        assert!(!details.has_front_cover);
        assert_eq!(
            details.cover_urls,
            [
                "https://img.example/back.jpg",
                "https://img.example/disc.jpg"
            ]
        );
    }

    #[tokio::test]
    async fn fetches_discogs_details_and_rejects_non_numeric_ids() {
        let fake = FakeDiscogs::start();
        fake.release(70010099, &sample_multi_disc());
        let token = Token::find(|_| Some("SENTINEL".to_owned()), std::path::Path::new("")).unwrap();
        let discogs = Discogs::new(&token, Some(&fake.base_url())).unwrap();

        let fetched = discogs
            .release_details("70010099", Priority::Interactive)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fetched.title, "Salt & Glass");

        let missing = discogs
            .release_details("70010999", Priority::Interactive)
            .await
            .unwrap();
        assert!(missing.is_none());

        for bad in ["", "0", "0123", "abc", "123/../456"] {
            let err = discogs
                .release_details(bad, Priority::Interactive)
                .await
                .unwrap_err();
            assert!(err.is_unreadable(), "{bad}");
        }
        assert_eq!(fake.seen().len(), 2);
    }
}
