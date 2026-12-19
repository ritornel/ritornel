//! Pure MusicBrainz credits interpretation and scoped credit projection.
//!
//! Reads stored verbatim MusicBrainz JSON replies alongside the hub's effective
//! album lookup target (derived from current file facts after corrections) and
//! produces attributed, scoped credit facts without I/O or SQLite.

use std::collections::{BTreeMap, BTreeSet};

use ritornel_contract::{RecordingId, ReleaseGroupId, ReleaseId, TrackId};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::extract::mbid;

/// Version of the credits projection logic; bump when projection semantics
/// change so cached projections can be rebuilt from stored verbatim replies.
pub const CREDITS_PROJECTION_VERSION: u32 = 1;

/// One local track on an album, in display order, after corrections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalTrackTarget {
    pub track_id: TrackId,
    pub recording_id: RecordingId,
    pub disc: Option<i64>,
    pub track: Option<i64>,
    pub title: Option<String>,
    pub recording_mbid: Option<String>,
    pub artist_mbids: Vec<String>,
}

/// Effective lookup target for one album as displayed on the hub, after
/// corrections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumLookupTarget {
    pub release_id: ReleaseId,
    pub release_group_id: ReleaseGroupId,
    pub title: Option<String>,
    pub artist_text: Option<String>,
    pub year: Option<i64>,
    /// Consistent effective MusicBrainz release ID across live items, if any.
    pub release_mbid: Option<String>,
    /// True when live items on this release disagree on `mb_release`.
    pub release_mbid_conflict: bool,
    /// Consistent effective MusicBrainz release-group ID, if any.
    pub release_group_mbid: Option<String>,
    /// Effective album artist MusicBrainz IDs.
    pub album_artist_mbids: Vec<String>,
    /// Ordered local tracks for this release.
    pub tracks: Vec<LocalTrackTarget>,
}

impl AlbumLookupTarget {
    /// Stable hex digest of the effective release/recording IDs and ordered
    /// track positions. Changes whenever a correction alters the album's
    /// edition, recording bindings, or track numbering.
    #[must_use]
    pub fn target_fingerprint(&self) -> String {
        let mut hasher = Sha1::new();
        hasher.update(b"credits-target-v1\0");
        hasher.update(self.release_id.to_string().as_bytes());
        hasher.update(b"\0");
        if let Some(mbid) = &self.release_mbid {
            hasher.update(b"rel:");
            hasher.update(mbid.as_bytes());
        }
        if self.release_mbid_conflict {
            hasher.update(b"\0conflict");
        }
        hasher.update(b"\0");
        for track in &self.tracks {
            hasher.update(track.track_id.to_string().as_bytes());
            hasher.update(b":");
            if let Some(d) = track.disc {
                hasher.update(d.to_string().as_bytes());
            }
            hasher.update(b".");
            if let Some(t) = track.track {
                hasher.update(t.to_string().as_bytes());
            }
            hasher.update(b":");
            if let Some(rec) = &track.recording_mbid {
                hasher.update(rec.as_bytes());
            }
            hasher.update(b"\n");
        }
        let bytes = hasher.finalize();
        let mut hex = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }
}

/// Coarse display section for a credit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleGroup {
    Performers,
    Writing,
    ProductionAndSound,
    ArtworkAndNotes,
    Other,
}

impl RoleGroup {
    /// Human-readable group heading.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Performers => "Performers",
            Self::Writing => "Writing",
            Self::ProductionAndSound => "Production and sound",
            Self::ArtworkAndNotes => "Artwork and notes",
            Self::Other => "Other",
        }
    }
}

/// Stable normalized role code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleCode {
    Vocal,
    Instrument,
    Performer,
    Conductor,
    ChorusMaster,
    Concertmaster,
    Composer,
    Lyricist,
    Writer,
    Arranger,
    Orchestrator,
    Librettist,
    Translator,
    Producer,
    CoProducer,
    ExecutiveProducer,
    AdditionalProducer,
    AssistantProducer,
    AssociateProducer,
    Mix,
    DjMixer,
    Engineer,
    Recording,
    Mastering,
    Audio,
    Programming,
    Editor,
    Remixer,
    ArtDirection,
    Design,
    Illustration,
    Photography,
    LinerNotes,
    Packaging,
    Other,
}

impl RoleCode {
    /// Stable snake_case code string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vocal => "vocal",
            Self::Instrument => "instrument",
            Self::Performer => "performer",
            Self::Conductor => "conductor",
            Self::ChorusMaster => "chorus_master",
            Self::Concertmaster => "concertmaster",
            Self::Composer => "composer",
            Self::Lyricist => "lyricist",
            Self::Writer => "writer",
            Self::Arranger => "arranger",
            Self::Orchestrator => "orchestrator",
            Self::Librettist => "librettist",
            Self::Translator => "translator",
            Self::Producer => "producer",
            Self::CoProducer => "co_producer",
            Self::ExecutiveProducer => "executive_producer",
            Self::AdditionalProducer => "additional_producer",
            Self::AssistantProducer => "assistant_producer",
            Self::AssociateProducer => "associate_producer",
            Self::Mix => "mix",
            Self::DjMixer => "dj_mixer",
            Self::Engineer => "engineer",
            Self::Recording => "recording",
            Self::Mastering => "mastering",
            Self::Audio => "audio",
            Self::Programming => "programming",
            Self::Editor => "editor",
            Self::Remixer => "remixer",
            Self::ArtDirection => "art_direction",
            Self::Design => "design",
            Self::Illustration => "illustration",
            Self::Photography => "photography",
            Self::LinerNotes => "liner_notes",
            Self::Packaging => "packaging",
            Self::Other => "other",
        }
    }

    /// Coarse role group for this role code.
    #[must_use]
    pub const fn group(self) -> RoleGroup {
        match self {
            Self::Vocal
            | Self::Instrument
            | Self::Performer
            | Self::Conductor
            | Self::ChorusMaster
            | Self::Concertmaster => RoleGroup::Performers,
            Self::Composer
            | Self::Lyricist
            | Self::Writer
            | Self::Arranger
            | Self::Orchestrator
            | Self::Librettist
            | Self::Translator => RoleGroup::Writing,
            Self::Producer
            | Self::CoProducer
            | Self::ExecutiveProducer
            | Self::AdditionalProducer
            | Self::AssistantProducer
            | Self::AssociateProducer
            | Self::Mix
            | Self::DjMixer
            | Self::Engineer
            | Self::Recording
            | Self::Mastering
            | Self::Audio
            | Self::Programming
            | Self::Editor
            | Self::Remixer => RoleGroup::ProductionAndSound,
            Self::ArtDirection
            | Self::Design
            | Self::Illustration
            | Self::Photography
            | Self::LinerNotes
            | Self::Packaging => RoleGroup::ArtworkAndNotes,
            Self::Other => RoleGroup::Other,
        }
    }
}

/// Filter over role codes or role groups when narrowing contributor credits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleFilter {
    /// Strict production: `producer` and `co_producer` only (excludes
    /// executive, additional, assistant, associate, mix, and engineering).
    Production,
    Group(RoleGroup),
    Code(RoleCode),
}

impl RoleFilter {
    /// Parses a CLI / wire role filter string (case-insensitive).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_ascii_lowercase().replace('-', "_");
        match lower.as_str() {
            "production" | "producer" => Some(Self::Production),
            "performers" => Some(Self::Group(RoleGroup::Performers)),
            "writing" => Some(Self::Group(RoleGroup::Writing)),
            "production_and_sound" => Some(Self::Group(RoleGroup::ProductionAndSound)),
            "artwork" | "artwork_and_notes" => Some(Self::Group(RoleGroup::ArtworkAndNotes)),
            "vocal" => Some(Self::Code(RoleCode::Vocal)),
            "instrument" => Some(Self::Code(RoleCode::Instrument)),
            "performer" => Some(Self::Code(RoleCode::Performer)),
            "conductor" => Some(Self::Code(RoleCode::Conductor)),
            "chorus_master" => Some(Self::Code(RoleCode::ChorusMaster)),
            "concertmaster" => Some(Self::Code(RoleCode::Concertmaster)),
            "composer" => Some(Self::Code(RoleCode::Composer)),
            "lyricist" => Some(Self::Code(RoleCode::Lyricist)),
            "writer" => Some(Self::Code(RoleCode::Writer)),
            "arranger" => Some(Self::Code(RoleCode::Arranger)),
            "orchestrator" => Some(Self::Code(RoleCode::Orchestrator)),
            "librettist" => Some(Self::Code(RoleCode::Librettist)),
            "translator" => Some(Self::Code(RoleCode::Translator)),
            "co_producer" => Some(Self::Code(RoleCode::CoProducer)),
            "executive_producer" => Some(Self::Code(RoleCode::ExecutiveProducer)),
            "additional_producer" => Some(Self::Code(RoleCode::AdditionalProducer)),
            "assistant_producer" => Some(Self::Code(RoleCode::AssistantProducer)),
            "associate_producer" => Some(Self::Code(RoleCode::AssociateProducer)),
            "mix" | "mixing" => Some(Self::Code(RoleCode::Mix)),
            "dj_mixer" | "djmixer" | "mix_dj" => Some(Self::Code(RoleCode::DjMixer)),
            "engineer" => Some(Self::Code(RoleCode::Engineer)),
            "recording" => Some(Self::Code(RoleCode::Recording)),
            "mastering" => Some(Self::Code(RoleCode::Mastering)),
            "audio" => Some(Self::Code(RoleCode::Audio)),
            "programming" => Some(Self::Code(RoleCode::Programming)),
            "editor" => Some(Self::Code(RoleCode::Editor)),
            "remixer" => Some(Self::Code(RoleCode::Remixer)),
            "art_direction" => Some(Self::Code(RoleCode::ArtDirection)),
            "design" => Some(Self::Code(RoleCode::Design)),
            "illustration" => Some(Self::Code(RoleCode::Illustration)),
            "photography" => Some(Self::Code(RoleCode::Photography)),
            "liner_notes" => Some(Self::Code(RoleCode::LinerNotes)),
            "packaging" => Some(Self::Code(RoleCode::Packaging)),
            "other" => Some(Self::Code(RoleCode::Other)),
            _ => None,
        }
    }

    /// Whether a credit with `(code, group)` satisfies this filter.
    #[must_use]
    pub const fn matches(self, code: RoleCode, group: RoleGroup) -> bool {
        match self {
            Self::Production => matches!(code, RoleCode::Producer | RoleCode::CoProducer),
            Self::Group(wanted) => (group as u8) == (wanted as u8),
            Self::Code(wanted) => (code as u8) == (wanted as u8),
        }
    }
}

/// Classifies a MusicBrainz artist relationship type and its attributes into a
/// stable [`RoleCode`] and [`RoleGroup`].
#[must_use]
pub fn classify_mb_role(rel_type: &str, attributes: &[String]) -> (RoleCode, RoleGroup) {
    let lower = rel_type.trim().to_ascii_lowercase();
    let has_attr = |needle: &str| {
        attributes
            .iter()
            .any(|attr| attr.trim().eq_ignore_ascii_case(needle))
    };
    let code = match lower.as_str() {
        "producer" => {
            if has_attr("executive") {
                RoleCode::ExecutiveProducer
            } else if has_attr("additional") {
                RoleCode::AdditionalProducer
            } else if has_attr("assistant") {
                RoleCode::AssistantProducer
            } else if has_attr("associate") {
                RoleCode::AssociateProducer
            } else if has_attr("co") {
                RoleCode::CoProducer
            } else {
                RoleCode::Producer
            }
        }
        "mix" => RoleCode::Mix,
        "mix-dj" => RoleCode::DjMixer,
        "engineer" => RoleCode::Engineer,
        "recording" => RoleCode::Recording,
        "mastering" => RoleCode::Mastering,
        "audio" | "sound" | "balance" => RoleCode::Audio,
        "programming" => RoleCode::Programming,
        "editor" => RoleCode::Editor,
        "remixer" => RoleCode::Remixer,
        "composer" => RoleCode::Composer,
        "lyricist" => RoleCode::Lyricist,
        "writer" => RoleCode::Writer,
        "arranger" | "instrument arranger" | "vocal arranger" => RoleCode::Arranger,
        "orchestrator" => RoleCode::Orchestrator,
        "librettist" => RoleCode::Librettist,
        "translator" => RoleCode::Translator,
        "vocal" => RoleCode::Vocal,
        "instrument" => RoleCode::Instrument,
        "performer" => RoleCode::Performer,
        "conductor" => RoleCode::Conductor,
        "chorus master" => RoleCode::ChorusMaster,
        "concertmaster" => RoleCode::Concertmaster,
        "art direction" => RoleCode::ArtDirection,
        "design" | "graphic design" | "design/illustration" => RoleCode::Design,
        "illustration" => RoleCode::Illustration,
        "photography" => RoleCode::Photography,
        "liner notes" => RoleCode::LinerNotes,
        "packaging" => RoleCode::Packaging,
        _ => RoleCode::Other,
    };
    (code, code.group())
}

/// One track position on the source release, optionally mapped to a held local
/// track.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackCreditRef {
    pub disc: u32,
    pub position: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<String>,
    pub title: String,
    pub recording_mbid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_track_id: Option<TrackId>,
}

/// What part of the album a credit applies to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CreditScope {
    WholeRelease,
    Tracks {
        tracks: Vec<TrackCreditRef>,
    },
    Recording {
        recording_mbid: String,
        title: String,
        local_track_ids: Vec<TrackId>,
    },
    PerformedWork {
        work_mbid: String,
        work_title: String,
        tracks: Vec<TrackCreditRef>,
    },
    Unknown,
}

impl CreditScope {
    fn sort_rank(&self) -> u8 {
        match self {
            Self::WholeRelease => 0,
            Self::Tracks { .. } => 1,
            Self::Recording { .. } => 2,
            Self::PerformedWork { .. } => 3,
            Self::Unknown => 4,
        }
    }
}

/// Provenance of one credit fact.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditSource {
    pub provider: String,
    pub entity_kind: String,
    pub entity_mbid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation_type_id: Option<String>,
    pub fetched_at_ms: i64,
}

/// One projected, deduplicated credit fact on an album.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectedCredit {
    /// Provider-qualified contributor identifier (e.g. `musicbrainz:<mbid>`).
    pub contributor_id: String,
    /// Provider name (`musicbrainz`).
    pub provider: String,
    /// Canonical provider artist identifier (lowercase MBID).
    pub provider_artist_id: String,
    /// Printed name from `target-credit` when present, else canonical artist name.
    pub printed_name: String,
    /// Canonical artist name at the provider.
    pub artist_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_kind: Option<String>,
    pub role_code: RoleCode,
    pub role_group: RoleGroup,
    pub original_role: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attribute_credits: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attribute_values: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    pub scope: CreditScope,
    pub sources: Vec<CreditSource>,
}

/// Complete projected credits for one local album edition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumCredits {
    pub projection_version: u32,
    pub release_id: ReleaseId,
    pub release_group_id: ReleaseGroupId,
    pub target_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_release_mbid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_release_mbid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_title: Option<String>,
    pub source_tracks: Vec<TrackCreditRef>,
    pub credits: Vec<ProjectedCredit>,
    pub fetched_at_ms: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Why projecting a reply failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditProjectionError(pub String);

impl std::fmt::Display for CreditProjectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CreditProjectionError {}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbRelease {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    media: Vec<MbMedium>,
    #[serde(default)]
    relations: Vec<MbRelation>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbMedium {
    #[serde(default)]
    position: Option<u32>,
    #[serde(default)]
    tracks: Vec<MbTrack>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbTrack {
    #[serde(default)]
    number: Option<String>,
    #[serde(default)]
    position: Option<u32>,
    #[serde(default)]
    title: String,
    recording: MbRecording,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbRecording {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    relations: Option<Vec<MbRelation>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbWork {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    relations: Option<Vec<MbRelation>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbRelation {
    #[serde(rename = "type")]
    rel_type: String,
    #[serde(default)]
    type_id: Option<String>,
    #[serde(default)]
    target_type: Option<String>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    target_credit: Option<String>,
    #[serde(default)]
    attributes: Vec<String>,
    #[serde(default)]
    attribute_credits: BTreeMap<String, String>,
    #[serde(default)]
    attribute_values: BTreeMap<String, String>,
    #[serde(default)]
    artist: Option<MbArtist>,
    #[serde(default)]
    work: Option<MbWork>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbArtist {
    id: String,
    name: String,
    #[serde(default, rename = "type")]
    artist_type: Option<String>,
}

/// Returns work MBIDs referenced by `performance` relations whose `relations`
/// field was omitted from the release reply (so a follow-up `/ws/2/work/{mbid}`
/// request can fill them in).
pub fn missing_work_mbids_in_release(
    release_body: &str,
) -> Result<Vec<String>, CreditProjectionError> {
    let release: MbRelease = serde_json::from_str(release_body)
        .map_err(|e| CreditProjectionError(format!("unreadable MusicBrainz release JSON: {e}")))?;
    let mut missing = BTreeSet::new();
    for medium in &release.media {
        for track in &medium.tracks {
            if let Some(rels) = &track.recording.relations {
                collect_missing_works(rels, &mut missing);
            }
        }
    }
    Ok(missing.into_iter().collect())
}

/// Returns work MBIDs referenced by `performance` relations whose `relations`
/// field was omitted from a recording reply.
pub fn missing_work_mbids_in_recording(
    recording_body: &str,
) -> Result<Vec<String>, CreditProjectionError> {
    let recording: MbRecording = serde_json::from_str(recording_body).map_err(|e| {
        CreditProjectionError(format!("unreadable MusicBrainz recording JSON: {e}"))
    })?;
    let mut missing = BTreeSet::new();
    if let Some(rels) = &recording.relations {
        collect_missing_works(rels, &mut missing);
    }
    Ok(missing.into_iter().collect())
}

fn collect_missing_works(relations: &[MbRelation], missing: &mut BTreeSet<String>) {
    for rel in relations {
        if is_performance_work_rel(rel)
            && let Some(work) = &rel.work
            && work.relations.is_none()
            && let Some(id) = mbid(&work.id)
        {
            missing.insert(id);
        }
    }
}

fn is_performance_work_rel(rel: &MbRelation) -> bool {
    rel.target_type.as_deref() == Some("work") && rel.rel_type.eq_ignore_ascii_case("performance")
}

/// Projects a MusicBrainz release JSON reply (plus any follow-up work JSON
/// replies) against the hub's effective [`AlbumLookupTarget`].
pub fn project_release_credits(
    target: &AlbumLookupTarget,
    release_body: &str,
    extra_works: &BTreeMap<String, String>,
    fetched_at_ms: i64,
) -> Result<AlbumCredits, CreditProjectionError> {
    let release: MbRelease = serde_json::from_str(release_body)
        .map_err(|e| CreditProjectionError(format!("unreadable MusicBrainz release JSON: {e}")))?;
    let canonical_release_mbid = mbid(&release.id)
        .ok_or_else(|| CreditProjectionError("release reply had invalid id".to_owned()))?;

    let mut decoded_extra_works: BTreeMap<String, MbWork> = BTreeMap::new();
    for (work_id, body) in extra_works {
        let parsed: MbWork = serde_json::from_str(body).map_err(|e| {
            CreditProjectionError(format!(
                "unreadable MusicBrainz work JSON for {work_id}: {e}"
            ))
        })?;
        if let Some(norm) = mbid(&parsed.id) {
            decoded_extra_works.insert(norm, parsed);
        }
    }

    let mut source_tracks: Vec<(TrackCreditRef, &MbRecording)> = Vec::new();
    for (medium_idx, medium) in release.media.iter().enumerate() {
        let disc = medium
            .position
            .unwrap_or_else(|| u32::try_from(medium_idx + 1).unwrap_or(u32::MAX));
        for (track_idx, track) in medium.tracks.iter().enumerate() {
            let position = track
                .position
                .unwrap_or_else(|| u32::try_from(track_idx + 1).unwrap_or(u32::MAX));
            let Some(rec_mbid) = mbid(&track.recording.id) else {
                continue;
            };
            let title = if track.title.is_empty() {
                track.recording.title.clone()
            } else {
                track.title.clone()
            };
            source_tracks.push((
                TrackCreditRef {
                    disc,
                    position,
                    number: track.number.clone(),
                    title,
                    recording_mbid: rec_mbid,
                    local_track_id: None,
                },
                &track.recording,
            ));
        }
    }

    // Align local tracks against the source release tracks conservatively.
    let mut notes = Vec::new();
    let mut used_source_indices = BTreeSet::new();
    for local in &target.tracks {
        let local_disc = local.disc.and_then(|d| u32::try_from(d).ok());
        let local_pos = local.track.and_then(|t| u32::try_from(t).ok());
        let matched = if let Some(ref rec_mbid) = local.recording_mbid {
            let exact_pos = source_tracks.iter().enumerate().find(|(i, (t, _))| {
                !used_source_indices.contains(i)
                    && t.recording_mbid == *rec_mbid
                    && local_disc.is_none_or(|d| t.disc == d)
                    && local_pos.is_none_or(|p| t.position == p)
            });
            if let Some((idx, _)) = exact_pos {
                Some(idx)
            } else {
                let candidates: Vec<usize> = source_tracks
                    .iter()
                    .enumerate()
                    .filter(|(i, (t, _))| {
                        !used_source_indices.contains(i) && t.recording_mbid == *rec_mbid
                    })
                    .map(|(i, _)| i)
                    .collect();
                if candidates.len() == 1 {
                    candidates.first().copied()
                } else if candidates.is_empty() {
                    return Err(CreditProjectionError(format!(
                        "local track recording {rec_mbid} does not match returned release {canonical_release_mbid}"
                    )));
                } else {
                    None
                }
            }
        } else if let Some(pos) = local_pos {
            let disc = local_disc.unwrap_or(1);
            source_tracks
                .iter()
                .enumerate()
                .find(|(i, (t, _))| {
                    !used_source_indices.contains(i) && t.disc == disc && t.position == pos
                })
                .map(|(i, _)| i)
        } else {
            None
        };
        if let Some(idx) = matched {
            used_source_indices.insert(idx);
            if let Some((slot, _)) = source_tracks.get_mut(idx) {
                slot.local_track_id = Some(local.track_id);
            }
        }
    }

    let mut acc = CreditAccumulator::default();

    // 1. Release-level artist relationships.
    for rel in &release.relations {
        acc.add_artist_relation(
            rel,
            CreditScope::WholeRelease,
            CreditSource {
                provider: "musicbrainz".to_owned(),
                entity_kind: "release".to_owned(),
                entity_mbid: canonical_release_mbid.clone(),
                relation_type_id: rel.type_id.clone(),
                fetched_at_ms,
            },
        );
    }

    // 2. Recording-level artist relationships and recording -> performance -> work writers.
    for (track_ref, recording) in &source_tracks {
        let Some(rec_rels) = &recording.relations else {
            notes.push(format!(
                "recording {} omitted relations",
                track_ref.recording_mbid
            ));
            continue;
        };
        for rel in rec_rels {
            if rel.target_type.as_deref() == Some("artist") {
                acc.add_artist_relation(
                    rel,
                    CreditScope::Tracks {
                        tracks: vec![track_ref.clone()],
                    },
                    CreditSource {
                        provider: "musicbrainz".to_owned(),
                        entity_kind: "recording".to_owned(),
                        entity_mbid: track_ref.recording_mbid.clone(),
                        relation_type_id: rel.type_id.clone(),
                        fetched_at_ms,
                    },
                );
            } else if is_performance_work_rel(rel)
                && let Some(work) = &rel.work
                && let Some(work_mbid) = mbid(&work.id)
            {
                let work_rels = work.relations.as_deref().or_else(|| {
                    decoded_extra_works
                        .get(&work_mbid)
                        .and_then(|w| w.relations.as_deref())
                });
                let Some(work_rels) = work_rels else {
                    notes.push(format!("work {work_mbid} omitted relations"));
                    continue;
                };
                let work_title = if work.title.is_empty() {
                    decoded_extra_works
                        .get(&work_mbid)
                        .map(|w| w.title.clone())
                        .unwrap_or_default()
                } else {
                    work.title.clone()
                };
                for wrel in work_rels {
                    if wrel.target_type.as_deref() == Some("artist") {
                        acc.add_artist_relation(
                            wrel,
                            CreditScope::PerformedWork {
                                work_mbid: work_mbid.clone(),
                                work_title: work_title.clone(),
                                tracks: vec![track_ref.clone()],
                            },
                            CreditSource {
                                provider: "musicbrainz".to_owned(),
                                entity_kind: "work".to_owned(),
                                entity_mbid: work_mbid.clone(),
                                relation_type_id: wrel.type_id.clone(),
                                fetched_at_ms,
                            },
                        );
                    }
                }
            }
        }
    }

    Ok(AlbumCredits {
        projection_version: CREDITS_PROJECTION_VERSION,
        release_id: target.release_id,
        release_group_id: target.release_group_id,
        target_fingerprint: target.target_fingerprint(),
        requested_release_mbid: target.release_mbid.clone(),
        canonical_release_mbid: Some(canonical_release_mbid),
        source_title: (!release.title.is_empty()).then_some(release.title),
        source_tracks: source_tracks.into_iter().map(|(t, _)| t).collect(),
        credits: acc.finish(),
        fetched_at_ms,
        notes,
    })
}

/// Projects recording-only MusicBrainz replies for an album that has recording
/// MBIDs but no consistent release MBID.
pub fn project_recording_credits(
    target: &AlbumLookupTarget,
    recording_replies: &BTreeMap<String, String>,
    extra_works: &BTreeMap<String, String>,
    fetched_at_ms: i64,
) -> Result<AlbumCredits, CreditProjectionError> {
    let mut decoded_extra_works: BTreeMap<String, MbWork> = BTreeMap::new();
    for (work_id, body) in extra_works {
        let parsed: MbWork = serde_json::from_str(body).map_err(|e| {
            CreditProjectionError(format!(
                "unreadable MusicBrainz work JSON for {work_id}: {e}"
            ))
        })?;
        if let Some(norm) = mbid(&parsed.id) {
            decoded_extra_works.insert(norm, parsed);
        }
    }

    let mut acc = CreditAccumulator::default();
    let mut notes = Vec::new();
    let mut source_tracks = Vec::new();

    for local in &target.tracks {
        let Some(rec_mbid) = local.recording_mbid.as_deref() else {
            continue;
        };
        let Some(body) = recording_replies.get(rec_mbid) else {
            continue;
        };
        let recording: MbRecording = serde_json::from_str(body).map_err(|e| {
            CreditProjectionError(format!(
                "unreadable MusicBrainz recording JSON for {rec_mbid}: {e}"
            ))
        })?;
        let canonical_rec = mbid(&recording.id).unwrap_or_else(|| rec_mbid.to_owned());
        let disc = local.disc.and_then(|d| u32::try_from(d).ok()).unwrap_or(1);
        let position = local.track.and_then(|t| u32::try_from(t).ok()).unwrap_or(0);
        let track_ref = TrackCreditRef {
            disc,
            position,
            number: None,
            title: if recording.title.is_empty() {
                local.title.clone().unwrap_or_default()
            } else {
                recording.title.clone()
            },
            recording_mbid: canonical_rec.clone(),
            local_track_id: Some(local.track_id),
        };
        source_tracks.push(track_ref.clone());

        let Some(rels) = &recording.relations else {
            notes.push(format!("recording {canonical_rec} omitted relations"));
            continue;
        };
        for rel in rels {
            if rel.target_type.as_deref() == Some("artist") {
                acc.add_artist_relation(
                    rel,
                    CreditScope::Recording {
                        recording_mbid: canonical_rec.clone(),
                        title: track_ref.title.clone(),
                        local_track_ids: vec![local.track_id],
                    },
                    CreditSource {
                        provider: "musicbrainz".to_owned(),
                        entity_kind: "recording".to_owned(),
                        entity_mbid: canonical_rec.clone(),
                        relation_type_id: rel.type_id.clone(),
                        fetched_at_ms,
                    },
                );
            } else if is_performance_work_rel(rel)
                && let Some(work) = &rel.work
                && let Some(work_mbid) = mbid(&work.id)
            {
                let work_rels = work.relations.as_deref().or_else(|| {
                    decoded_extra_works
                        .get(&work_mbid)
                        .and_then(|w| w.relations.as_deref())
                });
                let Some(work_rels) = work_rels else {
                    notes.push(format!("work {work_mbid} omitted relations"));
                    continue;
                };
                for wrel in work_rels {
                    if wrel.target_type.as_deref() == Some("artist") {
                        acc.add_artist_relation(
                            wrel,
                            CreditScope::PerformedWork {
                                work_mbid: work_mbid.clone(),
                                work_title: work.title.clone(),
                                tracks: vec![track_ref.clone()],
                            },
                            CreditSource {
                                provider: "musicbrainz".to_owned(),
                                entity_kind: "work".to_owned(),
                                entity_mbid: work_mbid.clone(),
                                relation_type_id: wrel.type_id.clone(),
                                fetched_at_ms,
                            },
                        );
                    }
                }
            }
        }
    }

    Ok(AlbumCredits {
        projection_version: CREDITS_PROJECTION_VERSION,
        release_id: target.release_id,
        release_group_id: target.release_group_id,
        target_fingerprint: target.target_fingerprint(),
        requested_release_mbid: None,
        canonical_release_mbid: None,
        source_title: target.title.clone(),
        source_tracks,
        credits: acc.finish(),
        fetched_at_ms,
        notes,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ScopeMergeKey {
    WholeRelease,
    Tracks,
    Recording(String),
    PerformedWork(String),
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CreditMergeKey {
    provider_artist_id: String,
    printed_name: String,
    role_code: RoleCode,
    original_role: String,
    attributes: Vec<String>,
    attribute_credits: BTreeMap<String, String>,
    attribute_values: BTreeMap<String, String>,
    direction: Option<String>,
    scope: ScopeMergeKey,
}

#[derive(Default)]
struct CreditAccumulator {
    entries: BTreeMap<CreditMergeKey, ProjectedCredit>,
}

impl CreditAccumulator {
    fn add_artist_relation(&mut self, rel: &MbRelation, scope: CreditScope, source: CreditSource) {
        if rel.target_type.as_deref() != Some("artist") {
            return;
        }
        let Some(artist) = &rel.artist else {
            return;
        };
        let Some(provider_artist_id) = mbid(&artist.id) else {
            return;
        };
        let printed_name = rel
            .target_credit
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(artist.name.as_str())
            .to_owned();
        let (role_code, role_group) = classify_mb_role(&rel.rel_type, &rel.attributes);
        let mut sorted_attrs = rel.attributes.clone();
        sorted_attrs.sort();
        sorted_attrs.dedup();
        let scope_key = match &scope {
            CreditScope::WholeRelease => ScopeMergeKey::WholeRelease,
            CreditScope::Tracks { .. } => ScopeMergeKey::Tracks,
            CreditScope::Recording { recording_mbid, .. } => {
                ScopeMergeKey::Recording(recording_mbid.clone())
            }
            CreditScope::PerformedWork { work_mbid, .. } => {
                ScopeMergeKey::PerformedWork(work_mbid.clone())
            }
            CreditScope::Unknown => ScopeMergeKey::Unknown,
        };
        let key = CreditMergeKey {
            provider_artist_id: provider_artist_id.clone(),
            printed_name: printed_name.clone(),
            role_code,
            original_role: rel.rel_type.clone(),
            attributes: sorted_attrs.clone(),
            attribute_credits: rel.attribute_credits.clone(),
            attribute_values: rel.attribute_values.clone(),
            direction: rel.direction.clone(),
            scope: scope_key,
        };

        if let Some(existing) = self.entries.get_mut(&key) {
            match (&mut existing.scope, scope) {
                (CreditScope::Tracks { tracks: dst }, CreditScope::Tracks { tracks: incoming })
                | (
                    CreditScope::PerformedWork { tracks: dst, .. },
                    CreditScope::PerformedWork {
                        tracks: incoming, ..
                    },
                ) => {
                    for t in incoming {
                        if !dst
                            .iter()
                            .any(|e| e.disc == t.disc && e.position == t.position)
                        {
                            dst.push(t);
                        }
                    }
                    dst.sort_by_key(|t| (t.disc, t.position));
                }
                (
                    CreditScope::Recording {
                        local_track_ids: dst,
                        ..
                    },
                    CreditScope::Recording {
                        local_track_ids: incoming,
                        ..
                    },
                ) => {
                    for id in incoming {
                        if !dst.contains(&id) {
                            dst.push(id);
                        }
                    }
                    dst.sort();
                }
                _ => {}
            }
            if !existing.sources.contains(&source) {
                existing.sources.push(source);
                existing.sources.sort();
            }
        } else {
            self.entries.insert(
                key,
                ProjectedCredit {
                    contributor_id: format!("musicbrainz:{provider_artist_id}"),
                    provider: "musicbrainz".to_owned(),
                    provider_artist_id,
                    printed_name,
                    artist_name: artist.name.clone(),
                    artist_kind: artist.artist_type.clone(),
                    role_code,
                    role_group,
                    original_role: rel.rel_type.clone(),
                    attributes: sorted_attrs,
                    attribute_credits: rel.attribute_credits.clone(),
                    attribute_values: rel.attribute_values.clone(),
                    direction: rel.direction.clone(),
                    scope,
                    sources: vec![source],
                },
            );
        }
    }

    fn finish(self) -> Vec<ProjectedCredit> {
        let mut out: Vec<ProjectedCredit> = self.entries.into_values().collect();
        out.sort_by(|a, b| {
            a.role_group
                .cmp(&b.role_group)
                .then_with(|| a.role_code.cmp(&b.role_code))
                .then_with(|| a.scope.sort_rank().cmp(&b.scope.sort_rank()))
                .then_with(|| a.printed_name.cmp(&b.printed_name))
                .then_with(|| a.provider_artist_id.cmp(&b.provider_artist_id))
        });
        out
    }
}

/// Normalizes a valid MusicBrainz UUID to lowercase.
#[must_use]
pub fn normalize_mbid(text: &str) -> Option<String> {
    mbid(text)
}

/// Normalizes a contributor identifier (`<mbid>` or `musicbrainz:<mbid>`) to its
/// lowercase MusicBrainz artist UUID.
#[must_use]
pub fn normalize_contributor_mbid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let bare = trimmed
        .strip_prefix("musicbrainz:")
        .or_else(|| trimmed.strip_prefix("MUSICBRAINZ:"))
        .unwrap_or(trimmed);
    mbid(bare)
}

/// One library album crediting a queried contributor, with all matching credits
/// on that album.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContributorAlbumMatch {
    pub release_id: ReleaseId,
    pub release_group_id: ReleaseGroupId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_release_mbid: Option<String>,
    pub matched_credits: Vec<ProjectedCredit>,
}

/// Finds every library album crediting `contributor_mbid` (optionally narrowed
/// to `role`), checking person and role on the same credit and returning each
/// matching album at most once.
#[must_use]
pub fn albums_for_contributor<'a>(
    albums: impl IntoIterator<Item = (&'a AlbumLookupTarget, &'a AlbumCredits)>,
    contributor_mbid: &str,
    role: Option<RoleFilter>,
) -> Vec<ContributorAlbumMatch> {
    let Some(wanted_mbid) = normalize_contributor_mbid(contributor_mbid) else {
        return Vec::new();
    };
    let mut by_release: BTreeMap<ReleaseId, ContributorAlbumMatch> = BTreeMap::new();
    for (target, credits) in albums {
        if target.release_id != credits.release_id
            || target.target_fingerprint() != credits.target_fingerprint
        {
            continue;
        }
        let matched: Vec<ProjectedCredit> = credits
            .credits
            .iter()
            .filter(|c| {
                c.provider_artist_id == wanted_mbid
                    && role.is_none_or(|f| f.matches(c.role_code, c.role_group))
            })
            .cloned()
            .collect();
        if matched.is_empty() {
            continue;
        }
        by_release
            .entry(target.release_id)
            .or_insert_with(|| ContributorAlbumMatch {
                release_id: target.release_id,
                release_group_id: target.release_group_id,
                title: target
                    .title
                    .clone()
                    .or_else(|| credits.source_title.clone()),
                artist_text: target.artist_text.clone(),
                year: target.year,
                canonical_release_mbid: credits.canonical_release_mbid.clone(),
                matched_credits: matched,
            });
    }
    let mut out: Vec<ContributorAlbumMatch> = by_release.into_values().collect();
    out.sort_by(|a, b| {
        a.artist_text
            .cmp(&b.artist_text)
            .then_with(|| a.year.cmp(&b.year))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.release_id.cmp(&b.release_id))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ritornel_contract::Id;

    fn test_id(seed: u8) -> Id {
        Id::from_bytes([seed; 16])
    }

    fn make_target(
        rel_seed: u8,
        release_mbid: &str,
        tracks: &[(i64, i64, &str)],
    ) -> AlbumLookupTarget {
        AlbumLookupTarget {
            release_id: test_id(rel_seed).into(),
            release_group_id: test_id(rel_seed + 100).into(),
            title: Some(format!("Album {rel_seed}")),
            artist_text: Some("The Fictional Band".to_owned()),
            year: Some(2024),
            release_mbid: Some(release_mbid.to_owned()),
            release_mbid_conflict: false,
            release_group_mbid: None,
            album_artist_mbids: vec![],
            tracks: tracks
                .iter()
                .enumerate()
                .map(|(i, &(disc, track, rec))| LocalTrackTarget {
                    track_id: test_id(rel_seed.wrapping_add(10 + i as u8)).into(),
                    recording_id: test_id(rel_seed.wrapping_add(50 + i as u8)).into(),
                    disc: Some(disc),
                    track: Some(track),
                    title: Some(format!("Track {disc}.{track}")),
                    recording_mbid: Some(rec.to_owned()),
                    artist_mbids: vec![],
                })
                .collect(),
        }
    }

    #[test]
    fn person_and_role_must_come_from_same_relationship_and_production_excludes_mix() {
        let rel1 = "10000000-0000-4000-8000-000000000001";
        let rel2 = "10000000-0000-4000-8000-000000000002";
        let rec1 = "20000000-0000-4000-8000-000000000001";
        let rec2a = "20000000-0000-4000-8000-000000000002";
        let rec2b = "20000000-0000-4000-8000-000000000003";
        let work1 = "30000000-0000-4000-8000-000000000001";
        let alice = "40000000-0000-4000-8000-000000000001";
        let bob = "40000000-0000-4000-8000-000000000002";
        let carol = "40000000-0000-4000-8000-000000000003";

        // Album 1: no release-level producer; track 1 credits Alice as producer, Bob as mix,
        // Carol as executive producer, and performance -> work credits Carol as composer.
        let reply1 = serde_json::json!({
            "id": rel1,
            "title": "First Record",
            "relations": [],
            "media": [{
                "position": 1,
                "tracks": [{
                    "position": 1,
                    "title": "Song One",
                    "recording": {
                        "id": rec1,
                        "title": "Song One",
                        "relations": [
                            {
                                "type": "producer",
                                "type-id": "5c0ceac3-feb4-41f0-868d-dc06f6e27fc0",
                                "target-type": "artist",
                                "direction": "backward",
                                "artist": { "id": alice, "name": "Alice North", "type": "Person" }
                            },
                            {
                                "type": "mix",
                                "type-id": "3e3102e1-1896-4f50-b5b2-dd9824e46efe",
                                "target-type": "artist",
                                "direction": "backward",
                                "target-credit": "B. South",
                                "artist": { "id": bob, "name": "Bob South", "type": "Person" }
                            },
                            {
                                "type": "producer",
                                "type-id": "5c0ceac3-feb4-41f0-868d-dc06f6e27fc0",
                                "target-type": "artist",
                                "direction": "backward",
                                "attributes": ["executive"],
                                "artist": { "id": carol, "name": "Carol West", "type": "Person" }
                            },
                            {
                                "type": "performance",
                                "type-id": "a3005666-a872-32c3-ad06-98af558e99b0",
                                "target-type": "work",
                                "direction": "forward",
                                "work": {
                                    "id": work1,
                                    "title": "Song One",
                                    "relations": [{
                                        "type": "composer",
                                        "type-id": "d59d99ea-23d4-4a80-b066-edca32ee158f",
                                        "target-type": "artist",
                                        "direction": "backward",
                                        "artist": { "id": carol, "name": "Carol West", "type": "Person" }
                                    }]
                                }
                            }
                        ]
                    }
                }]
            }]
        })
        .to_string();

        // Album 2: two discs; release-level credits Alice & Bob as producers; disc 1 track 1
        // also credits Alice as producer; disc 2 track 1 is a separate disc.
        let reply2 = serde_json::json!({
            "id": rel2,
            "title": "Second Record",
            "relations": [
                {
                    "type": "producer",
                    "type-id": "8bf377ba-8d71-4ecc-97f2-7bb2d8a2a75f",
                    "target-type": "artist",
                    "direction": "backward",
                    "artist": { "id": alice, "name": "Alice North", "type": "Person" }
                },
                {
                    "type": "producer",
                    "type-id": "8bf377ba-8d71-4ecc-97f2-7bb2d8a2a75f",
                    "target-type": "artist",
                    "direction": "backward",
                    "artist": { "id": bob, "name": "Bob South", "type": "Person" }
                }
            ],
            "media": [
                {
                    "position": 1,
                    "tracks": [{
                        "position": 1,
                        "title": "Disc One Track One",
                        "recording": {
                            "id": rec2a,
                            "title": "Disc One Track One",
                            "relations": [{
                                "type": "producer",
                                "type-id": "5c0ceac3-feb4-41f0-868d-dc06f6e27fc0",
                                "target-type": "artist",
                                "direction": "backward",
                                "artist": { "id": alice, "name": "Alice North", "type": "Person" }
                            }]
                        }
                    }]
                },
                {
                    "position": 2,
                    "tracks": [{
                        "position": 1,
                        "title": "Disc Two Track One",
                        "recording": {
                            "id": rec2b,
                            "title": "Disc Two Track One",
                            "relations": []
                        }
                    }]
                }
            ]
        })
        .to_string();

        let t1 = make_target(1, rel1, &[(1, 1, rec1)]);
        let t2 = make_target(2, rel2, &[(1, 1, rec2a), (2, 1, rec2b)]);

        let c1 =
            project_release_credits(&t1, &reply1, &BTreeMap::new(), 1_700_000_000_000).unwrap();
        let c2 =
            project_release_credits(&t2, &reply2, &BTreeMap::new(), 1_700_000_000_000).unwrap();

        // Alice is found under Production on both albums, exactly once each.
        let alice_prod = albums_for_contributor(
            [(&t1, &c1), (&t2, &c2)],
            alice,
            Some(RoleFilter::Production),
        );
        assert_eq!(alice_prod.len(), 2);
        assert_eq!(alice_prod[0].release_id, t1.release_id);
        assert_eq!(alice_prod[1].release_id, t2.release_id);

        // Bob is found under Production on Album 2 ONLY (on Album 1 he only mixed).
        let bob_prod =
            albums_for_contributor([(&t1, &c1), (&t2, &c2)], bob, Some(RoleFilter::Production));
        assert_eq!(bob_prod.len(), 1);
        assert_eq!(bob_prod[0].release_id, t2.release_id);

        // Bob with no role filter appears on both albums (mix on 1, producer on 2).
        let bob_all = albums_for_contributor([(&t1, &c1), (&t2, &c2)], bob, None);
        assert_eq!(bob_all.len(), 2);

        // Carol's executive producer credit does NOT match strict Production.
        let carol_prod = albums_for_contributor(
            [(&t1, &c1), (&t2, &c2)],
            carol,
            Some(RoleFilter::Production),
        );
        assert!(carol_prod.is_empty());

        // Carol's composer credit via work link matches Writing and preserves PerformedWork scope.
        let carol_writing = albums_for_contributor(
            [(&t1, &c1), (&t2, &c2)],
            carol,
            Some(RoleFilter::Group(RoleGroup::Writing)),
        );
        assert_eq!(carol_writing.len(), 1);
        assert!(matches!(
            carol_writing[0].matched_credits[0].scope,
            CreditScope::PerformedWork { .. }
        ));
    }

    #[test]
    fn edition_change_invalidates_old_projection_on_read() {
        let rel1 = "10000000-0000-4000-8000-000000000010";
        let rel_other = "10000000-0000-4000-8000-000000000099";
        let rec1 = "20000000-0000-4000-8000-000000000010";
        let alice = "40000000-0000-4000-8000-000000000010";
        let reply = serde_json::json!({
            "id": rel1,
            "title": "Edition A",
            "relations": [{
                "type": "producer",
                "target-type": "artist",
                "artist": { "id": alice, "name": "Alice" }
            }],
            "media": [{ "position": 1, "tracks": [{ "position": 1, "title": "T1", "recording": { "id": rec1, "title": "T1", "relations": [] } }] }]
        })
        .to_string();

        let old_target = make_target(5, rel1, &[(1, 1, rec1)]);
        let projected =
            project_release_credits(&old_target, &reply, &BTreeMap::new(), 1_700_000_000_000)
                .unwrap();

        let mut new_target = old_target.clone();
        new_target.release_mbid = Some(rel_other.to_owned());
        assert_ne!(
            old_target.target_fingerprint(),
            new_target.target_fingerprint()
        );
        assert!(albums_for_contributor([(&new_target, &projected)], alice, None).is_empty());
    }

    #[test]
    fn deduplicates_tracks_across_discs_without_widening_to_whole_release() {
        let rel = "10000000-0000-4000-8000-000000000020";
        let rec = "20000000-0000-4000-8000-000000000020";
        let alice = "40000000-0000-4000-8000-000000000020";
        let reply = serde_json::json!({
            "id": rel,
            "title": "Two Discs",
            "relations": [],
            "media": [
                {
                    "position": 1,
                    "tracks": [{
                        "position": 1,
                        "title": "Shared",
                        "recording": {
                            "id": rec,
                            "title": "Shared",
                            "relations": [{
                                "type": "producer",
                                "target-type": "artist",
                                "artist": { "id": alice, "name": "Alice" }
                            }]
                        }
                    }]
                },
                {
                    "position": 2,
                    "tracks": [{
                        "position": 1,
                        "title": "Shared",
                        "recording": {
                            "id": rec,
                            "title": "Shared",
                            "relations": [{
                                "type": "producer",
                                "target-type": "artist",
                                "artist": { "id": alice, "name": "Alice" }
                            }]
                        }
                    }]
                }
            ]
        })
        .to_string();

        let target = make_target(7, rel, &[(1, 1, rec), (2, 1, rec)]);
        let projected =
            project_release_credits(&target, &reply, &BTreeMap::new(), 1_700_000_000_000).unwrap();
        assert_eq!(projected.credits.len(), 1);
        match &projected.credits[0].scope {
            CreditScope::Tracks { tracks } => {
                assert_eq!(tracks.len(), 2);
                assert_eq!((tracks[0].disc, tracks[0].position), (1, 1));
                assert_eq!((tracks[1].disc, tracks[1].position), (2, 1));
            }
            other => panic!("expected Tracks scope, got {other:?}"),
        }
    }
}
