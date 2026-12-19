//! Typed MusicBrainz JSON decoders for release, recording, and work
//! relationship lookups.

use std::collections::BTreeMap;

use ritornel_source::Error;
use serde::{Deserialize, Serialize};

/// Inclusions for a single release lookup carrying release relationships,
/// tracks with their recordings and recording relationships, and linked works
/// with their work-level artist relationships.
pub const RELEASE_CREDITS_INCLUDES: &str = "artist-credits+labels+recordings+release-groups+url-rels+artist-rels+work-rels+release-group-level-rels+recording-level-rels+work-level-rels";

/// Inclusions for a recording-only relationship lookup when no release MBID is
/// known.
pub const RECORDING_CREDITS_INCLUDES: &str = "artist-credits+artist-rels+work-rels+work-level-rels";

/// Inclusions for a work-only relationship lookup when an embedded work omits
/// its relationships.
pub const WORK_CREDITS_INCLUDES: &str = "artist-rels";

/// Whether `text` is a canonical 36-character hyphenated UUID (`8-4-4-4-12`).
pub fn is_mbid(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(i, &b)| match i {
        8 | 13 | 18 | 23 => b == b'-',
        _ => b.is_ascii_hexdigit(),
    })
}

/// Normalizes a valid MusicBrainz UUID to lowercase.
pub fn normalize_mbid(text: &str) -> Option<String> {
    is_mbid(text).then(|| text.to_ascii_lowercase())
}

/// Decoded MusicBrainz `/ws/2/release/{mbid}` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ReleaseLookup {
    /// Canonical MusicBrainz release ID (may differ from requested ID on merge).
    pub id: String,
    /// Release title.
    pub title: String,
    /// Release date as returned by MusicBrainz.
    #[serde(default)]
    pub date: Option<String>,
    /// Release country code, if present.
    #[serde(default)]
    pub country: Option<String>,
    /// Release barcode, if present.
    #[serde(default)]
    pub barcode: Option<String>,
    /// Release status (`Official`, `Promotion`, `Bootleg`, etc.).
    #[serde(default)]
    pub status: Option<String>,
    /// Release-level artist credit entries.
    #[serde(default)]
    pub artist_credit: Vec<ArtistCreditEntry>,
    /// Parent release group, when included.
    #[serde(default)]
    pub release_group: Option<ReleaseGroupRef>,
    /// Label and catalogue-number entries.
    #[serde(default)]
    pub label_info: Vec<LabelInfo>,
    /// Ordered media (discs) on the release.
    #[serde(default)]
    pub media: Vec<Medium>,
    /// Release-level relationships (`artist-rels`, `url-rels`, etc.).
    #[serde(default)]
    pub relations: Vec<Relation>,
}

/// Parent release group embedded in a release lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ReleaseGroupRef {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub primary_type: Option<String>,
    #[serde(default)]
    pub secondary_types: Vec<String>,
    #[serde(default)]
    pub first_release_date: Option<String>,
    #[serde(default)]
    pub relations: Vec<Relation>,
}

/// One label/catalogue-number entry on a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct LabelInfo {
    #[serde(default)]
    pub catalog_number: Option<String>,
    #[serde(default)]
    pub label: Option<LabelRef>,
}

/// Minimal label object embedded in [`LabelInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct LabelRef {
    pub id: String,
    pub name: String,
}

/// One medium (disc) on a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Medium {
    #[serde(default)]
    pub position: Option<u32>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub track_count: Option<u32>,
    #[serde(default)]
    pub tracks: Vec<TrackEntry>,
}

/// One track on a [`Medium`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct TrackEntry {
    pub id: String,
    #[serde(default)]
    pub number: Option<String>,
    #[serde(default)]
    pub position: Option<u32>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub length: Option<u64>,
    #[serde(default)]
    pub artist_credit: Vec<ArtistCreditEntry>,
    pub recording: RecordingEntry,
}

/// One recording (embedded in a track or fetched directly via `/ws/2/recording`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct RecordingEntry {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub length: Option<u64>,
    #[serde(default)]
    pub disambiguation: Option<String>,
    #[serde(default)]
    pub artist_credit: Vec<ArtistCreditEntry>,
    /// `None` when the key was omitted; `Some(vec![])` when explicitly empty.
    #[serde(default)]
    pub relations: Option<Vec<Relation>>,
}

/// One work (embedded in a recording's performance relation or fetched via `/ws/2/work`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct WorkEntry {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub disambiguation: Option<String>,
    #[serde(default, rename = "type")]
    pub work_type: Option<String>,
    /// `None` when the key was omitted; `Some(vec![])` when explicitly empty.
    #[serde(default)]
    pub relations: Option<Vec<Relation>>,
}

/// One typed MusicBrainz relationship.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Relation {
    #[serde(rename = "type")]
    pub rel_type: String,
    #[serde(default)]
    pub type_id: Option<String>,
    #[serde(default)]
    pub target_type: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub target_credit: Option<String>,
    #[serde(default)]
    pub source_credit: Option<String>,
    #[serde(default)]
    pub attributes: Vec<String>,
    #[serde(default)]
    pub attribute_credits: BTreeMap<String, String>,
    #[serde(default)]
    pub attribute_values: BTreeMap<String, String>,
    #[serde(default)]
    pub begin: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub ended: Option<bool>,
    #[serde(default)]
    pub artist: Option<ArtistRef>,
    #[serde(default)]
    pub work: Option<WorkEntry>,
    #[serde(default)]
    pub url: Option<UrlRef>,
}

/// One entry in an `artist-credit` array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ArtistCreditEntry {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub joinphrase: Option<String>,
    pub artist: ArtistRef,
}

/// Minimal artist reference embedded in a relation or artist credit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ArtistRef {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub sort_name: Option<String>,
    #[serde(default, rename = "type")]
    pub artist_type: Option<String>,
    #[serde(default)]
    pub disambiguation: Option<String>,
}

/// Minimal URL reference embedded in a `url-rels` relation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct UrlRef {
    pub id: String,
    pub resource: String,
}

/// Decodes a `/ws/2/release/{mbid}` JSON reply.
pub fn decode_release(body: &str) -> Result<ReleaseLookup, Error> {
    let parsed: ReleaseLookup = serde_json::from_str(body)
        .map_err(|error| Error::source(format!("MusicBrainz release reply unreadable: {error}")))?;
    if !is_mbid(&parsed.id) {
        return Err(Error::source("MusicBrainz release reply had invalid id"));
    }
    Ok(parsed)
}

/// Decodes a `/ws/2/recording/{mbid}` JSON reply.
pub fn decode_recording(body: &str) -> Result<RecordingEntry, Error> {
    let parsed: RecordingEntry = serde_json::from_str(body).map_err(|error| {
        Error::source(format!("MusicBrainz recording reply unreadable: {error}"))
    })?;
    if !is_mbid(&parsed.id) {
        return Err(Error::source("MusicBrainz recording reply had invalid id"));
    }
    Ok(parsed)
}

/// Decodes a `/ws/2/work/{mbid}` JSON reply.
pub fn decode_work(body: &str) -> Result<WorkEntry, Error> {
    let parsed: WorkEntry = serde_json::from_str(body)
        .map_err(|error| Error::source(format!("MusicBrainz work reply unreadable: {error}")))?;
    if !is_mbid(&parsed.id) {
        return Err(Error::source("MusicBrainz work reply had invalid id"));
    }
    Ok(parsed)
}
