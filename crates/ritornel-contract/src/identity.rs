//! Identity diagnostics: the review listing of `ops.identityReview`. See
//! "Recording resolution" in docs/internals/identity.md.
//!
//! It names files by their path under their root, because what the owner
//! judges is a file. That is the only path it carries, and it needs a
//! `full` session.

use serde::{Deserialize, Serialize};

use crate::{Count, RecordingId, SourceItemId};

/// A file as the owner judges it: where it is and what its tags say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FileFacts {
    /// The source item's ID.
    pub source_item_id: SourceItemId,
    /// The file's path under its root.
    pub path: String,
    /// The title its tags give, or its file name gives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub title: Option<String>,
    /// The artist its tags give.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist: Option<String>,
    /// The album its tags give.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album: Option<String>,
    /// The disc number its tags give.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub disc: Option<u64>,
    /// The track number its tags give.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub track: Option<u64>,
    /// Its length in milliseconds, from the audio read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub duration_ms: Option<u64>,
}

/// What made a tags-and-duration distance, each from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Penalties {
    /// The titles differ in a bracketed note.
    pub title: f64,
    /// How far apart the artists are.
    pub artist: f64,
    /// How far apart the lengths are, beyond the free band.
    pub duration: f64,
    /// Whether the albums differ: 1, or 0.5 when one has none.
    pub album: f64,
    /// Whether a shared ISRC or AcoustID halved the distance.
    pub shared_identifier: bool,
}

/// The candidate an item was nearest to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Nearest {
    /// The file whose claims it was compared with.
    pub file: FileFacts,
    /// The distance, from 0 to 1.
    pub distance: f64,
    /// What made the distance up, when the resolver can say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub penalties: Option<Penalties>,
    /// The recording it nearly matched, after redirects, where one exists:
    /// for a review, the one the decision names, or else the one that file
    /// is bound to now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub recording_id: Option<RecordingId>,
}

/// Why a decision was marked for review, from what made up the distance
/// to the candidate it nearly matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ReviewCause {
    /// A recording MusicBrainz ID was carried by a file of another length
    /// or title.
    Contradiction,
    /// Near enough by tags and length to bind, to a recording on another
    /// album: policy 2 binds by tags only within one album.
    OtherAlbum,
    /// Near enough by tags and length to bind, to a recording that
    /// another track of the same release is bound to: policy 2 never makes
    /// two tracks of one release one recording by tags.
    SameRelease,
    /// Near enough to bind, with a runner-up too close behind it.
    CloseRunnerUp,
    /// The artists are spelled differently.
    ArtistSpelling,
    /// The titles differ in a bracketed note.
    TitleNote,
    /// The same song on another album, at another length.
    LengthOtherAlbum,
    /// The same song on the same album, at another length.
    LengthSameAlbum,
    /// None of these.
    Other,
}

impl ReviewCause {
    /// The cause as it is written on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Contradiction => "contradiction",
            Self::OtherAlbum => "other_album",
            Self::SameRelease => "same_release",
            Self::CloseRunnerUp => "close_runner_up",
            Self::ArtistSpelling => "artist_spelling",
            Self::TitleNote => "title_note",
            Self::LengthOtherAlbum => "length_other_album",
            Self::LengthSameAlbum => "length_same_album",
            Self::Other => "other",
        }
    }
}

/// One decision marked for review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Review {
    /// Why it was marked.
    pub cause: ReviewCause,
    /// The file.
    pub file: FileFacts,
    /// The candidate it nearly matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub nearest: Option<Nearest>,
    /// The gap from that candidate to the runner-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub runner_up_gap: Option<f64>,
    /// How many candidates were weighed, at most five.
    pub candidates: u64,
    /// What stopped an identifier from binding.
    pub contradictions: Vec<String>,
}

/// The result of `ops.identityReview`: every current binding marked for
/// review, grouped by cause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ReviewList {
    /// The library revision it read.
    pub library_revision: u64,
    /// How many there are by cause, in the order they are listed.
    pub causes: Vec<Count>,
    /// Each one, by cause and then by path.
    pub reviews: Vec<Review>,
}
