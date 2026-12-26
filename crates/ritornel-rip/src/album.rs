//! Which album a disc is, from MusicBrainz, Discogs, or manual metadata.

use std::collections::HashSet;
use std::fmt::Write as _;

use ritornel_source::{
    Contributor, DetailCredit, DetailTrack, DiscRelease, ReleaseDetails, TrackKind,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::toc::{DiscToc, LEAD_IN};

/// Where an [`Album`]'s metadata originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MetadataSource {
    #[default]
    MusicBrainz,
    Discogs,
    CdText,
    Manual,
}

/// Who something is credited to.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Credit {
    /// As it is printed, join phrases and all.
    pub text: String,
    pub sort: String,
    /// Individual artist names in credit order, matching `ids` where available.
    pub names: Vec<String>,
    pub ids: Vec<String>,
}

impl Credit {
    /// Builds a [`Credit`] from a neutral [`DetailCredit`].
    pub fn from_details(detail: &DetailCredit) -> Self {
        Self {
            text: detail.text(),
            sort: detail.sort(),
            names: detail.names(),
            ids: detail.ids(),
        }
    }

    /// Builds a single-artist [`Credit`] with no external identifier.
    pub fn single(name: impl Into<String>) -> Self {
        let name = name.into();
        let trimmed = name.trim().to_owned();
        if trimmed.is_empty() {
            return Self::default();
        }
        Self {
            text: trimmed.clone(),
            sort: trimmed.clone(),
            names: vec![trimmed],
            ids: Vec::new(),
        }
    }

    fn from_contributors(contributors: &[Contributor]) -> Self {
        let mut text = String::new();
        let mut names = Vec::with_capacity(contributors.len());
        let mut ids = Vec::new();
        let mut all_have_ids = true;
        for (idx, contributor) in contributors.iter().enumerate() {
            let name = contributor.name.trim();
            if name.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push_str(
                    if idx + 1 == contributors.len() && contributors.len() == 2 {
                        " & "
                    } else {
                        ", "
                    },
                );
            }
            text.push_str(name);
            names.push(name.to_owned());
            if let Some(id) = contributor.ids.first() {
                ids.push(id.value.clone());
            } else {
                all_have_ids = false;
            }
        }
        if !all_have_ids {
            ids.clear();
        }
        Self {
            sort: text.clone(),
            text,
            names,
            ids,
        }
    }
}

impl From<&DetailCredit> for Credit {
    fn from(detail: &DetailCredit) -> Self {
        Self::from_details(detail)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Song {
    pub title: String,
    pub artist: Credit,
    pub recording_id: String,
    pub track_id: String,
    pub isrcs: Vec<String>,
    pub composer: Option<String>,
}

/// One release that holds the disc.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Album {
    pub release_id: String,
    pub group_id: Option<String>,
    pub title: String,
    pub artist: Credit,
    pub date: Option<String>,
    /// When the album first came out, in any edition.
    pub first_date: Option<String>,
    pub country: Option<String>,
    pub barcode: Option<String>,
    pub status: Option<String>,
    pub kinds: Vec<String>,
    pub note: Option<String>,
    pub disc: u32,
    pub discs: u32,
    pub has_cover: bool,
    pub songs: Vec<Song>,
    pub labels: Vec<(String, Option<String>)>,
    pub genres: Vec<String>,
    pub disc_subtitle: Option<String>,
    pub media_format: Option<String>,
    pub packaging: Option<String>,
    pub pregap: Option<Song>,
    pub approximate: bool,
    pub source: MetadataSource,
}

impl Album {
    /// Builds candidate [`Album`] entries from neutral [`ReleaseDetails`],
    /// keeping only audio media whose track count equals `audio_tracks`
    /// (excluding non-audio video media such as DVD, Blu-ray, Video, or VHS).
    ///
    /// When `medium_pos` is given, only that medium position is considered.
    /// When `disc_id` is given and at least one candidate medium explicitly
    /// carries `disc_id`, selection narrows to those media before checking
    /// track count. If `disc_id` was requested but no medium carried it,
    /// fallback track-count matches are marked `approximate: true`.
    pub fn from_details(
        details: &ReleaseDetails,
        audio_tracks: usize,
        disc_id: Option<&str>,
        medium_pos: Option<u32>,
    ) -> Vec<Self> {
        let source = match details.source {
            "musicbrainz" => MetadataSource::MusicBrainz,
            "discogs" => MetadataSource::Discogs,
            _ => MetadataSource::Manual,
        };
        let album_artist = Credit::from_details(&details.artist);
        let mut kinds: Vec<String> = details.primary_type.clone().into_iter().collect();
        kinds.extend(details.secondary_types.iter().cloned());
        let labels: Vec<(String, Option<String>)> = details
            .labels
            .iter()
            .map(|l| (l.name.clone(), l.catalog_number.clone()))
            .collect();
        let discs = details.media.len() as u32;

        let filtered: Vec<_> = details
            .media
            .iter()
            .filter(|m| !is_non_audio_video_format(m.format.as_deref()))
            .filter(|m| medium_pos.is_none_or(|pos| m.position == pos))
            .collect();
        let exact_disc: Vec<_> = match disc_id {
            Some(id) => filtered
                .iter()
                .copied()
                .filter(|m| m.disc_ids.iter().any(|d| d == id))
                .collect(),
            None => Vec::new(),
        };
        let (candidates, approximate) = if !exact_disc.is_empty() {
            (exact_disc, false)
        } else {
            (filtered, disc_id.is_some())
        };

        candidates
            .into_iter()
            .filter(|medium| medium.tracks.len() == audio_tracks)
            .map(|medium| Self {
                release_id: details.release_id.clone(),
                group_id: details.group_id.clone(),
                title: details.title.clone(),
                artist: album_artist.clone(),
                date: details.date.clone(),
                first_date: details.first_date.clone(),
                country: details.country.clone(),
                barcode: details.barcode.clone(),
                status: details.status.clone(),
                kinds: kinds.clone(),
                note: details.disambiguation.clone(),
                disc: medium.position,
                discs,
                has_cover: details.has_front_cover,
                songs: medium
                    .tracks
                    .iter()
                    .map(|track| song_from_detail(track, &album_artist))
                    .collect(),
                labels: labels.clone(),
                genres: details.genres.clone(),
                disc_subtitle: medium.title.clone(),
                media_format: medium.format.clone(),
                packaging: details.packaging.clone(),
                pregap: medium
                    .pregap
                    .as_ref()
                    .map(|track| song_from_detail(track, &album_artist)),
                approximate,
                source,
            })
            .collect()
    }

    /// Builds candidate [`Album`] entries from a [`DiscRelease`] (e.g. a fuzzy
    /// TOC search result from [`ritornel_source::DiscSource::close_releases`]).
    pub fn from_disc_release(
        release: &DiscRelease,
        audio_tracks: usize,
        approximate: bool,
    ) -> Vec<Self> {
        let source = match release.edition.scheme.as_str() {
            "discogs:release" => MetadataSource::Discogs,
            _ => MetadataSource::MusicBrainz,
        };
        let artist = Credit::from_contributors(&release.artists);
        let discs = release.media.len() as u32;
        let date = release.pressing.year.map(|year| year.to_string());
        let media_format = release.pressing.formats.first().cloned();
        let note = (!release.version_notes.is_empty()).then(|| release.version_notes.join(", "));

        release
            .media
            .iter()
            .enumerate()
            .filter_map(|(idx, medium)| {
                let mut pregap = None;
                let mut songs = Vec::new();
                for track in &medium.tracks {
                    let song = Song {
                        title: track.title.clone(),
                        artist: artist.clone(),
                        recording_id: track
                            .recording
                            .as_ref()
                            .map(|id| id.value.clone())
                            .unwrap_or_default(),
                        track_id: String::new(),
                        isrcs: Vec::new(),
                        composer: None,
                    };
                    match track.kind {
                        TrackKind::Pregap => pregap = Some(song),
                        TrackKind::Ordinary => songs.push(song),
                        TrackKind::Data | TrackKind::Heading => {}
                    }
                }
                if songs.len() != audio_tracks {
                    return None;
                }
                Some(Self {
                    release_id: release.edition.value.clone(),
                    group_id: Some(release.album.value.clone()),
                    title: release.title.clone(),
                    artist: artist.clone(),
                    date: date.clone(),
                    first_date: None,
                    country: release.pressing.country.clone(),
                    barcode: None,
                    status: None,
                    kinds: Vec::new(),
                    note: note.clone(),
                    disc: idx as u32 + 1,
                    discs,
                    has_cover: false,
                    songs,
                    labels: Vec::new(),
                    genres: Vec::new(),
                    disc_subtitle: None,
                    media_format: media_format.clone(),
                    packaging: None,
                    pregap,
                    approximate,
                    source,
                })
            })
            .collect()
    }

    /// Constructs a manually entered [`Album`].
    pub fn from_manual(title: String, artist: String, track_titles: Vec<String>) -> Self {
        let artist_credit = Credit::single(artist);
        let songs = track_titles
            .into_iter()
            .map(|track_title| Song {
                title: track_title,
                artist: artist_credit.clone(),
                recording_id: String::new(),
                track_id: String::new(),
                isrcs: Vec::new(),
                composer: None,
            })
            .collect();
        Self {
            title,
            artist: artist_credit,
            disc: 1,
            discs: 1,
            songs,
            source: MetadataSource::Manual,
            ..Self::default()
        }
    }
}

fn song_from_detail(track: &DetailTrack, fallback_artist: &Credit) -> Song {
    let artist = if track.artist.is_empty() {
        fallback_artist.clone()
    } else {
        Credit::from_details(&track.artist)
    };
    Song {
        title: track.title.clone(),
        artist,
        recording_id: track.recording_id.clone().unwrap_or_default(),
        track_id: track.track_id.clone().unwrap_or_default(),
        isrcs: track.isrcs.clone(),
        composer: None,
    }
}

fn is_non_audio_video_format(format: Option<&str>) -> bool {
    let Some(raw) = format else {
        return false;
    };
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("dvd")
        || lower.starts_with("hd-dvd")
        || lower.starts_with("hd dvd")
        || lower.starts_with("blu-ray")
        || lower.starts_with("bluray")
        || lower == "bd"
        || lower.starts_with("bd-")
        || lower.starts_with("bd ")
        || lower.starts_with("video")
        || lower.starts_with("vhs")
        || lower == "vcd"
        || lower == "svcd"
        || lower.starts_with("laserdisc")
}

/// Strictly parses a MusicBrainz `/ws/2/discid/<disc_id>` JSON reply.
///
/// Rejects malformed JSON, missing or mismatched top-level `id`, missing
/// `releases` arrays, malformed release entries (missing valid `id`, `title`,
/// or `media`), and malformed tracks inside a matching disc medium rather than
/// silently dropping them into an empty match list.
pub fn parse_musicbrainz(body: &str, disc_id: &str, tracks: usize) -> Result<Vec<Album>, String> {
    let reply: Value = serde_json::from_str(body).map_err(|error| {
        format!(
            "invalid MusicBrainz JSON at line {}, column {}",
            error.line(),
            error.column()
        )
    })?;
    let reply_id = reply
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "MusicBrainz disc reply is missing top-level id".to_owned())?;
    if reply_id != disc_id {
        return Err("MusicBrainz disc reply is for a different disc ID".to_owned());
    }
    let releases = reply
        .get("releases")
        .and_then(Value::as_array)
        .ok_or_else(|| "MusicBrainz disc reply is missing releases array".to_owned())?;
    let mut albums = Vec::new();
    for release in releases {
        if let Some(parsed) = album_strict(release, disc_id, tracks)? {
            albums.push(parsed);
        }
    }
    Ok(albums)
}

/// The releases a reply names that list a song for each track, the likeliest
/// first. Kept permissive for existing callers and fixtures that omit top-level
/// `id`; new code should prefer [`parse_musicbrainz`].
pub fn read(reply: &str, disc_id: &str, tracks: usize) -> Vec<Album> {
    let Ok(reply) = serde_json::from_str::<Value>(reply) else {
        return Vec::new();
    };
    if let Some(reply_id) = reply.get("id").and_then(Value::as_str)
        && reply_id != disc_id
    {
        return Vec::new();
    }
    reply
        .get("releases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|release| album_strict(release, disc_id, tracks).ok().flatten())
        .collect()
}

/// Puts the likeliest release first: exact matches before approximate ones,
/// then the one with the barcode the disc itself carries, then an official
/// one, one with a cover, and the earliest.
pub fn rank(albums: &mut [Album], barcode: Option<&str>) {
    // A UPC of 12 digits is an EAN of 13 with a 0 before it.
    let plain = |code: &str| code.trim_start_matches('0').to_owned();
    let own = barcode.map(plain);
    albums.sort_by_cached_key(|album| {
        (
            album.approximate,
            own.is_none() || album.barcode.as_deref().map(plain) != own,
            album.status.as_deref() != Some("Official"),
            !album.has_cover,
            album.date.clone().unwrap_or_else(|| "9999".to_owned()),
            album.release_id.clone(),
        )
    });
}

/// Constructs the MusicBrainz DiscID attach URL for submitting a disc whose
/// TOC is not yet registered in MusicBrainz.
///
/// Per MusicBrainz's Disc ID Calculation specification, Session 1 tracks
/// include any Session 1 data tracks (such as Track 1 on a Mixed-Mode CD),
/// whereas a second-session trailing data track on an Enhanced CD (CD-Extra,
/// indicated by `toc.audio_end.is_some()`) is excluded and the lead-out is
/// `toc.audio_end + 150`.
///
/// Format:
/// `https://musicbrainz.org/cdtoc/attach?id={id}&tracks={last}&toc=...`
/// where `toc` is `{first}+{last}+{lead_out}+{offsets...}`, with the standard
/// 150-sector lead-in added to the lead-out and every Session 1 track start
/// offset.
///
/// Note: `DiscToc::musicbrainz` in `toc.rs` currently excludes Session 1 data
/// tracks and computes Enhanced CD lead-out via `data.start - SESSION_GAP`; it
/// should be aligned to this same Session 1 rule in Wave 2. Here we derive
/// `id` from the exact Session 1 TOC (falling back to `toc.musicbrainz()` only
/// if Session 1 does not start at track 1) so the `id` and `toc` query
/// parameters always agree.
pub fn musicbrainz_submit_url(toc: &DiscToc) -> Option<String> {
    const SESSION_GAP: u32 = 11_400;
    let audio = toc.audio();
    let (last_audio, _) = audio.last()?;
    let (session1, session1_lead_out): (&[_], u32) = match toc.audio_end {
        Some(audio_end) => {
            let cut = toc
                .entries
                .iter()
                .position(|entry| entry.number > last_audio.number)
                .unwrap_or(toc.entries.len());
            // Per MusicBrainz's Disc ID Calculation spec, an Enhanced CD's
            // Session 1 lead-out is `first_data_track.start - 11400`, matching
            // `DiscToc::musicbrainz` even when Session 1's A2 differs slightly.
            let lead_out = match toc.entries.get(cut) {
                Some(data) if data.data => data.start.checked_sub(SESSION_GAP)?,
                _ => audio_end,
            };
            (toc.entries.get(..cut)?, lead_out)
        }
        None => (toc.entries.as_slice(), toc.lead_out),
    };
    let first = session1.first()?;
    let last = session1.last()?;
    if !session1
        .windows(2)
        .all(|pair| matches!(pair, [a, b] if a.number + 1 == b.number))
    {
        return None;
    }
    let disc_id = if first.number == 1 {
        ritornel_domain::layout::Toc {
            starts: session1
                .iter()
                .map(|entry| u64::from(entry.start))
                .collect(),
            lead_out: u64::from(session1_lead_out),
        }
        .disc_id()?
    } else {
        toc.musicbrainz()?
    };
    let lead_out = u64::from(session1_lead_out) + u64::from(LEAD_IN);
    let mut toc_query = format!("{}+{}+{lead_out}", first.number, last.number);
    for entry in session1 {
        let offset = u64::from(entry.start) + u64::from(LEAD_IN);
        let _ = write!(toc_query, "+{offset}");
    }
    Some(format!(
        "https://musicbrainz.org/cdtoc/attach?id={disc_id}&tracks={}&toc={toc_query}",
        last.number
    ))
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// A MusicBrainz ID, which goes on into addresses and tags.
fn id(value: &Value) -> Option<String> {
    ritornel_domain::extract::mbid(value.get("id")?.as_str()?)
}

fn parse_track_strict(track: &Value, allow_zero_position: bool) -> Result<Song, String> {
    if !track.is_object() {
        return Err("MusicBrainz track entry is not an object".to_owned());
    }
    if let Some(pos) = track.get("position") {
        let valid = pos.as_u64().is_some_and(|n| allow_zero_position || n > 0);
        if !valid {
            return Err("MusicBrainz track has invalid position".to_owned());
        }
    }
    let recording = track
        .get("recording")
        .filter(|value| value.is_object())
        .ok_or_else(|| "MusicBrainz track is missing recording object".to_owned())?;
    let title = text(track, "title")
        .or_else(|| text(recording, "title"))
        .ok_or_else(|| "MusicBrainz track is missing title".to_owned())?;
    let recording_id = id(recording)
        .ok_or_else(|| "MusicBrainz track recording is missing a valid id".to_owned())?;
    let track_id = id(track).ok_or_else(|| "MusicBrainz track is missing a valid id".to_owned())?;
    let mut seen_isrc = HashSet::new();
    let isrcs = recording
        .get("isrcs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|s| seen_isrc.insert((*s).to_owned()))
        .map(str::to_owned)
        .collect();
    Ok(Song {
        title,
        artist: credit(
            track
                .get("artist-credit")
                .or_else(|| recording.get("artist-credit")),
        ),
        recording_id,
        track_id,
        isrcs,
        composer: None,
    })
}

fn parse_labels(release: &Value) -> Vec<(String, Option<String>)> {
    let mut seen = HashSet::new();
    let mut labels = Vec::new();
    for info in release
        .get("label-info")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = info.get("label").and_then(|l| text(l, "name")) else {
            continue;
        };
        let catno = text(info, "catalog-number");
        let key = (
            name.to_ascii_lowercase(),
            catno.as_ref().map(|c| c.to_ascii_lowercase()),
        );
        if seen.insert(key) {
            labels.push((name, catno));
        }
    }
    labels
}

fn parse_genres(release: &Value, group: Option<&Value>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut genres = Vec::new();
    let release_genres = release
        .get("genres")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let group_genres = group
        .and_then(|g| g.get("genres"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for item in release_genres.chain(group_genres) {
        if let Some(name) = text(item, "name")
            && seen.insert(name.to_ascii_lowercase())
        {
            genres.push(name);
        }
    }
    genres
}

fn album_strict(release: &Value, disc_id: &str, tracks: usize) -> Result<Option<Album>, String> {
    if !release.is_object() {
        return Err("MusicBrainz release entry is not an object".to_owned());
    }
    let release_id =
        id(release).ok_or_else(|| "MusicBrainz release is missing a valid id".to_owned())?;
    let title =
        text(release, "title").ok_or_else(|| "MusicBrainz release is missing title".to_owned())?;
    let media = release
        .get("media")
        .and_then(Value::as_array)
        .ok_or_else(|| "MusicBrainz release is missing media array".to_owned())?;
    let Some(medium) = media.iter().find(|medium| {
        medium
            .get("discs")
            .and_then(Value::as_array)
            .is_some_and(|discs| {
                discs
                    .iter()
                    .any(|d| text(d, "id").as_deref() == Some(disc_id))
            })
    }) else {
        return Ok(None);
    };
    let raw_tracks = medium
        .get("tracks")
        .and_then(Value::as_array)
        .ok_or_else(|| "MusicBrainz matching medium is missing tracks array".to_owned())?;
    let songs = raw_tracks
        .iter()
        .map(|track| parse_track_strict(track, false))
        .collect::<Result<Vec<_>, _>>()?;
    if songs.len() != tracks {
        return Ok(None);
    }
    let artist = credit(release.get("artist-credit"));
    let group = release.get("release-group");
    let mut kinds: Vec<String> = group
        .and_then(|g| text(g, "primary-type"))
        .into_iter()
        .collect();
    kinds.extend(
        group
            .and_then(|g| g.get("secondary-types")?.as_array())
            .into_iter()
            .flatten()
            .filter_map(|kind| kind.as_str().map(str::to_owned)),
    );
    let pregap = match medium.get("pregap") {
        Some(value) if !value.is_null() => Some(parse_track_strict(value, true)?),
        _ => None,
    };
    Ok(Some(Album {
        release_id,
        group_id: group.and_then(id),
        title,
        artist,
        date: text(release, "date"),
        first_date: group.and_then(|g| text(g, "first-release-date")),
        country: text(release, "country"),
        barcode: text(release, "barcode"),
        status: text(release, "status"),
        kinds,
        note: text(release, "disambiguation"),
        disc: medium
            .get("position")
            .and_then(Value::as_u64)
            .map_or(1, |n| n as u32),
        discs: media.len() as u32,
        has_cover: release
            .pointer("/cover-art-archive/front")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        songs,
        labels: parse_labels(release),
        genres: parse_genres(release, group),
        disc_subtitle: text(medium, "title"),
        media_format: text(medium, "format"),
        packaging: text(release, "packaging"),
        pregap,
        approximate: false,
        source: MetadataSource::MusicBrainz,
    }))
}

fn credit(value: Option<&Value>) -> Credit {
    let mut credit = Credit::default();
    let mut all_have_ids = true;
    for part in value.and_then(Value::as_array).into_iter().flatten() {
        let artist = part.get("artist");
        let name = text(part, "name")
            .or_else(|| text(artist?, "name"))
            .unwrap_or_default();
        // A join phrase's spaces matter.
        let join = part.get("joinphrase").and_then(Value::as_str).unwrap_or("");
        let sort = artist
            .and_then(|a| text(a, "sort-name"))
            .unwrap_or_else(|| name.clone());
        credit.text.push_str(&name);
        credit.text.push_str(join);
        credit.sort.push_str(&sort);
        credit.sort.push_str(join);
        if !name.is_empty() {
            credit.names.push(name);
            if let Some(artist_id) = artist.and_then(id) {
                credit.ids.push(artist_id);
            } else {
                all_have_ids = false;
            }
        }
    }
    if !all_have_ids {
        credit.ids.clear();
    }
    credit
}

#[cfg(test)]
mod tests {
    use ritornel_source::{DetailArtist, DetailLabel, DetailMedium};
    use serde_json::json;

    use super::*;
    use crate::toc::Entry;

    fn mbid(number: u32) -> String {
        format!("{number:08x}-0000-4000-8000-000000000000")
    }

    fn release(id: u32, barcode: &str, date: &str, status: &str) -> Value {
        json!({
            "id": mbid(id), "title": "Paper Tides", "date": date, "status": status,
            "barcode": barcode, "country": "XE", "packaging": "Digipak",
            "artist-credit": [
                {"name": "Orla Finch", "joinphrase": " & ",
                 "artist": {"id": mbid(11), "name": "Orla Finch", "sort-name": "Finch, Orla"}},
                {"name": "The Lanterns", "joinphrase": "",
                 "artist": {"id": mbid(12), "name": "The Lanterns", "sort-name": "Lanterns, The"}}
            ],
            "label-info": [
                {"catalog-number": "HAR-01", "label": {"name": "Harbour Press"}}
            ],
            "genres": [{"name": "Folk"}],
            "release-group": {"id": mbid(9), "primary-type": "Album",
                "secondary-types": ["Live"], "first-release-date": "1999-05-01",
                "genres": [{"name": "Ambient"}]},
            "cover-art-archive": {"front": true},
            "media": [
                {"position": 1, "discs": [{"id": "other"}], "tracks": []},
                {"position": 2, "title": "Second Tide", "format": "CD",
                 "discs": [{"id": "disc"}],
                 "pregap": {
                     "id": mbid(20), "title": "Hidden Intro",
                     "recording": {"id": mbid(30), "title": "Hidden Intro"}
                 },
                 "tracks": [
                    {"id": mbid(21), "title": "Low Water",
                     "recording": {"id": mbid(31), "title": "Low Water", "isrcs": ["USZZZ0100001"]}}
                ]}
            ]
        })
    }

    #[test]
    fn release_is_read_for_the_medium_the_disc_is() {
        let reply = json!({"releases": [release(1, "1", "2001", "Official")]}).to_string();
        let albums = read(&reply, "disc", 1);
        let album = &albums[0];
        assert_eq!((album.disc, album.discs), (2, 2));
        assert_eq!(album.artist.text, "Orla Finch & The Lanterns");
        assert_eq!(album.artist.sort, "Finch, Orla & Lanterns, The");
        assert_eq!(album.artist.names, ["Orla Finch", "The Lanterns"]);
        assert_eq!(album.artist.ids, [mbid(11), mbid(12)]);
        assert_eq!(album.kinds, ["Album", "Live"]);
        assert_eq!(
            album.labels,
            [("Harbour Press".to_owned(), Some("HAR-01".to_owned()))]
        );
        assert_eq!(album.genres, ["Folk", "Ambient"]);
        assert_eq!(album.disc_subtitle.as_deref(), Some("Second Tide"));
        assert_eq!(album.media_format.as_deref(), Some("CD"));
        assert_eq!(album.packaging.as_deref(), Some("Digipak"));
        assert_eq!(album.pregap.as_ref().unwrap().title, "Hidden Intro");
        assert_eq!(album.songs[0].recording_id, mbid(31));
        assert_eq!(album.songs[0].isrcs, ["USZZZ0100001"]);
        // A release that lists other tracks than the disc has says nothing.
        assert!(read(&reply, "disc", 2).is_empty());
        assert!(read(&reply, "unknown", 1).is_empty());
        // An ID goes on into addresses, so it is one or it is nothing.
        let reply = reply.replace(&mbid(1), "../1");
        assert!(read(&reply, "disc", 1).is_empty());
    }

    #[test]
    fn parse_musicbrainz_rejects_malformed_json_and_mismatched_disc_id() {
        assert!(parse_musicbrainz("{broken", "disc", 1).is_err());
        let missing_id = json!({"releases": []}).to_string();
        assert!(parse_musicbrainz(&missing_id, "disc", 1).is_err());
        let wrong_id = json!({"id": "other", "releases": []}).to_string();
        assert!(parse_musicbrainz(&wrong_id, "disc", 1).is_err());
        let ok =
            json!({"id": "disc", "releases": [release(1, "1", "2001", "Official")]}).to_string();
        let parsed = parse_musicbrainz(&ok, "disc", 1).unwrap();
        assert_eq!(parsed.len(), 1);
    }

    #[test]
    fn disc_with_a_barcode_picks_its_own_edition() {
        let reply = json!({"releases": [
            release(1, "111111111111", "1999", "Official"),
            release(2, "222222222222", "2005", "Official"),
            release(3, "", "1990", "Bootleg"),
        ]})
        .to_string();
        let mut albums = read(&reply, "disc", 1);
        rank(&mut albums, None);
        assert_eq!(albums[0].release_id, mbid(1));
        rank(&mut albums, Some("0222222222222"));
        assert_eq!(albums[0].release_id, mbid(2));
        assert_eq!(albums[2].release_id, mbid(3));
    }

    #[test]
    fn album_from_details_matches_disc_and_track_count() {
        let details = ReleaseDetails {
            source: "musicbrainz",
            release_id: mbid(1),
            group_id: Some(mbid(2)),
            title: "Salt & Glass".to_owned(),
            artist: DetailCredit {
                artists: vec![
                    DetailArtist {
                        name: "Orla Finch".to_owned(),
                        sort_name: Some("Finch, Orla".to_owned()),
                        join_phrase: " & ".to_owned(),
                        id: Some("a1".to_owned()),
                    },
                    DetailArtist {
                        name: "The Lanterns".to_owned(),
                        sort_name: Some("Lanterns, The".to_owned()),
                        join_phrase: String::new(),
                        id: Some("a2".to_owned()),
                    },
                ],
            },
            date: Some("2018-04-20".to_owned()),
            first_date: Some("2017-11-01".to_owned()),
            country: Some("XE".to_owned()),
            barcode: Some("0123456789012".to_owned()),
            status: Some("Official".to_owned()),
            disambiguation: Some("deluxe".to_owned()),
            packaging: Some("Digipak".to_owned()),
            primary_type: Some("Album".to_owned()),
            secondary_types: vec!["Live".to_owned()],
            labels: vec![DetailLabel {
                name: "Harbour Press".to_owned(),
                catalog_number: Some("HAR-042".to_owned()),
            }],
            genres: vec!["Folk".to_owned()],
            has_front_cover: true,
            cover_urls: Vec::new(),
            media: vec![
                DetailMedium {
                    position: 1,
                    title: Some("Disc One".to_owned()),
                    format: Some("CD".to_owned()),
                    disc_ids: vec!["disc-1".to_owned()],
                    pregap: None,
                    tracks: vec![DetailTrack {
                        position: 1,
                        number: "1".to_owned(),
                        title: "Track A".to_owned(),
                        artist: DetailCredit::default(),
                        duration_ms: Some(180_000),
                        recording_id: Some("rec-a".to_owned()),
                        track_id: Some("trk-a".to_owned()),
                        isrcs: vec!["USZZZ1800001".to_owned()],
                    }],
                },
                DetailMedium {
                    position: 2,
                    title: Some("Disc Two".to_owned()),
                    format: Some("CD".to_owned()),
                    disc_ids: vec!["disc-2".to_owned()],
                    pregap: None,
                    tracks: vec![DetailTrack {
                        position: 1,
                        number: "1".to_owned(),
                        title: "Track B".to_owned(),
                        artist: DetailCredit::default(),
                        duration_ms: Some(200_000),
                        recording_id: Some("rec-b".to_owned()),
                        track_id: Some("trk-b".to_owned()),
                        isrcs: Vec::new(),
                    }],
                },
            ],
        };
        let albums = Album::from_details(&details, 1, Some("disc-2"), None);
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].disc, 2);
        assert_eq!(albums[0].discs, 2);
        assert_eq!(albums[0].disc_subtitle.as_deref(), Some("Disc Two"));
        assert_eq!(albums[0].artist.names, ["Orla Finch", "The Lanterns"]);
        assert_eq!(
            albums[0].songs[0].artist.names,
            ["Orla Finch", "The Lanterns"]
        );
        assert!(Album::from_details(&details, 2, Some("disc-2"), None).is_empty());
    }

    #[test]
    fn parse_musicbrainz_rejects_malformed_releases_and_tracks() {
        let empty_release = json!({"id": "disc", "releases": [{}]}).to_string();
        assert!(parse_musicbrainz(&empty_release, "disc", 1).is_err());

        let missing_track_title = json!({
            "id": "disc",
            "releases": [{
                "id": mbid(1),
                "title": "Paper Tides",
                "media": [{
                    "position": 1,
                    "discs": [{"id": "disc"}],
                    "tracks": [
                        {"id": "t1", "position": 1, "recording": {"id": "r1"}}
                    ]
                }]
            }]
        })
        .to_string();
        assert!(parse_musicbrainz(&missing_track_title, "disc", 1).is_err());

        let bad_recording_id = json!({
            "id": "disc",
            "releases": [{
                "id": mbid(1),
                "title": "Paper Tides",
                "media": [{
                    "position": 1,
                    "discs": [{"id": "disc"}],
                    "tracks": [{
                        "id": mbid(21),
                        "position": 1,
                        "title": "Low Water",
                        "recording": {"id": "r1", "title": "Low Water"}
                    }]
                }]
            }]
        })
        .to_string();
        assert!(parse_musicbrainz(&bad_recording_id, "disc", 1).is_err());

        let bad_track_id = json!({
            "id": "disc",
            "releases": [{
                "id": mbid(1),
                "title": "Paper Tides",
                "media": [{
                    "position": 1,
                    "discs": [{"id": "disc"}],
                    "tracks": [{
                        "id": "t1",
                        "position": 1,
                        "title": "Low Water",
                        "recording": {"id": mbid(31), "title": "Low Water"}
                    }]
                }]
            }]
        })
        .to_string();
        assert!(parse_musicbrainz(&bad_track_id, "disc", 1).is_err());

        let bad_track_position = json!({
            "id": "disc",
            "releases": [{
                "id": mbid(1),
                "title": "Paper Tides",
                "media": [{
                    "position": 1,
                    "discs": [{"id": "disc"}],
                    "tracks": [{
                        "id": mbid(21),
                        "position": "not-a-number",
                        "title": "Low Water",
                        "recording": {"id": mbid(31), "title": "Low Water"}
                    }]
                }]
            }]
        })
        .to_string();
        assert!(parse_musicbrainz(&bad_track_position, "disc", 1).is_err());
    }

    #[test]
    fn credit_clears_ids_when_partial_to_prevent_misalignment() {
        let partial = json!([
            {"name": "Artist A", "joinphrase": " & ", "artist": {"name": "Artist A"}},
            {
                "name": "Artist B",
                "joinphrase": "",
                "artist": {"id": mbid(2), "name": "Artist B"}
            }
        ]);
        let parsed = credit(Some(&partial));
        assert_eq!(parsed.names, ["Artist A", "Artist B"]);
        assert!(parsed.ids.is_empty());

        let invalid_artist_id = json!([
            {"name": "Artist A", "joinphrase": "", "artist": {"id": "a1", "name": "Artist A"}}
        ]);
        let parsed_invalid = credit(Some(&invalid_artist_id));
        assert_eq!(parsed_invalid.names, ["Artist A"]);
        assert!(parsed_invalid.ids.is_empty());
    }

    #[test]
    fn album_from_details_marks_disc_id_fallback_approximate_and_skips_video_media() {
        let details = ReleaseDetails {
            source: "discogs",
            release_id: "70010101".to_owned(),
            group_id: None,
            title: "Deluxe".to_owned(),
            artist: DetailCredit {
                artists: vec![DetailArtist {
                    name: "Ada Wren".to_owned(),
                    sort_name: None,
                    join_phrase: String::new(),
                    id: None,
                }],
            },
            date: None,
            first_date: None,
            country: None,
            barcode: None,
            status: None,
            disambiguation: None,
            packaging: None,
            primary_type: None,
            secondary_types: Vec::new(),
            labels: Vec::new(),
            genres: Vec::new(),
            has_front_cover: false,
            cover_urls: Vec::new(),
            media: vec![
                DetailMedium {
                    position: 1,
                    title: None,
                    format: Some("CD".to_owned()),
                    disc_ids: vec!["disc-1".to_owned()],
                    pregap: None,
                    tracks: vec![DetailTrack {
                        position: 1,
                        number: "1".to_owned(),
                        title: "Audio Track".to_owned(),
                        artist: DetailCredit::default(),
                        duration_ms: Some(180_000),
                        recording_id: None,
                        track_id: None,
                        isrcs: Vec::new(),
                    }],
                },
                DetailMedium {
                    position: 2,
                    title: None,
                    format: Some("DVD".to_owned()),
                    disc_ids: Vec::new(),
                    pregap: None,
                    tracks: vec![DetailTrack {
                        position: 1,
                        number: "1".to_owned(),
                        title: "Concert Video".to_owned(),
                        artist: DetailCredit::default(),
                        duration_ms: Some(600_000),
                        recording_id: None,
                        track_id: None,
                        isrcs: Vec::new(),
                    }],
                },
            ],
        };
        // Non-audio DVD medium is excluded; CD matches exactly on disc-1.
        let exact = Album::from_details(&details, 1, Some("disc-1"), None);
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].disc, 1);
        assert!(!exact[0].approximate);

        // When disc_id was requested but unmatched, track-count fallback is approximate.
        let fallback = Album::from_details(&details, 1, Some("other-disc"), None);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].disc, 1);
        assert!(fallback[0].approximate);
    }

    #[test]
    fn musicbrainz_submit_url_handles_standard_enhanced_and_mixed_mode_cds() {
        // Standard audio CD.
        let standard = DiscToc::checked(
            vec![
                Entry {
                    number: 1,
                    start: 0,
                    data: false,
                    pre_emphasis: false,
                },
                Entry {
                    number: 2,
                    start: 15_000,
                    data: false,
                    pre_emphasis: false,
                },
            ],
            30_000,
        )
        .unwrap();
        let disc_id = standard.musicbrainz().unwrap();
        assert_eq!(
            musicbrainz_submit_url(&standard).unwrap(),
            format!(
                "https://musicbrainz.org/cdtoc/attach?id={disc_id}&tracks=2&toc=1+2+30150+150+15150"
            )
        );

        // Enhanced CD (CD-Extra): Session 2 trailing data track excluded,
        // lead-out uses data.start - 11400 + 150.
        let mut enhanced = DiscToc::checked(
            vec![
                Entry {
                    number: 1,
                    start: 0,
                    data: false,
                    pre_emphasis: false,
                },
                Entry {
                    number: 2,
                    start: 15_000,
                    data: false,
                    pre_emphasis: false,
                },
                Entry {
                    number: 3,
                    start: 41_400,
                    data: true,
                    pre_emphasis: false,
                },
            ],
            60_000,
        )
        .unwrap();
        // Use a Session 1 `audio_end` that differs from `data.start - 11400`
        // to prove submission uses the spec's `data.start - 11400` lead-out.
        enhanced.audio_end = Some(29_950);
        let enhanced_id = enhanced.musicbrainz().unwrap();
        assert_eq!(enhanced_id, disc_id);
        let expected_enhanced = format!(
            "https://musicbrainz.org/cdtoc/attach?id={enhanced_id}&tracks=2\
             &toc=1+2+30150+150+15150"
        );
        assert_eq!(
            musicbrainz_submit_url(&enhanced).unwrap(),
            expected_enhanced
        );

        // Mixed-Mode CD: Session 1 Track 1 is data, Tracks 2..3 are audio.
        let mixed = DiscToc::checked(
            vec![
                Entry {
                    number: 1,
                    start: 0,
                    data: true,
                    pre_emphasis: false,
                },
                Entry {
                    number: 2,
                    start: 10_000,
                    data: false,
                    pre_emphasis: false,
                },
                Entry {
                    number: 3,
                    start: 25_000,
                    data: false,
                    pre_emphasis: false,
                },
            ],
            40_000,
        )
        .unwrap();
        let mixed_id = ritornel_domain::layout::Toc {
            starts: vec![0, 10_000, 25_000],
            lead_out: 40_000,
        }
        .disc_id()
        .unwrap();
        let expected_mixed = format!(
            "https://musicbrainz.org/cdtoc/attach?id={mixed_id}&tracks=3\
             &toc=1+3+40150+150+10150+25150"
        );
        assert_eq!(musicbrainz_submit_url(&mixed).unwrap(), expected_mixed);
    }
}
