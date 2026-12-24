//! Which album at an online service each release of the library is, as the
//! hub decided it, and whether the hub looks albums up by itself. See
//! docs/internals/identification.md.

use serde::{Deserialize, Serialize};

use crate::ReleaseId;

/// How many decisions `identification.list` gives when no limit is.
pub const DEFAULT_IDENTIFICATIONS: u32 = 50;

/// The most decisions `identification.list` gives at once.
pub const MAX_IDENTIFICATIONS: u32 = 500;

open_enum! { in_params
    /// What came of identifying a release.
    ///
    /// The set is open where a server writes it: a client shows a word a newer
    /// server adds as it came. A server refuses one it does not know in params.
    pub enum IdentificationOutcome {
        /// The release is this album.
        Attached = "attached",
        /// It seems to be this album, which is for the listener to say.
        Suggested = "suggested",
        /// Albums that cannot be told apart fit it, so none is named.
        Tie = "tie",
        /// No album was found.
        Nothing = "nothing",
    }
}

/// What a thing is called at an online service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ExternalId {
    /// The service and the kind of thing, such as `musicbrainz:release`. A
    /// client shows one it does not know as it came.
    pub scheme: String,
    /// The ID there.
    pub value: String,
}

/// An album at an online service, as the service told of it: one release of it,
/// or the album alone. A name of more than 200 characters is cut, and ends in
/// an ellipsis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct MatchedRelease {
    /// The release's ID there. Left out when the service knows the album by no
    /// release, and then it has an `album`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<ExternalId>,
    /// The album's ID there. Left out when the service did not tell it, as for
    /// a release ID in the files' tags, and then it has an `edition`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<ExternalId>,
    /// Its title.
    pub title: String,
    /// Who it is by.
    pub artist: String,
    /// The year it came out, where the service knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    /// The country or region it came out in, as the service has it, such as
    /// `JP`, where it knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// What it is on, in the service's words, such as `CD`, each named once
    /// and ten at most. Empty when the service does not say.
    pub formats: Vec<String>,
    /// How many tracks it has.
    pub track_count: u32,
    /// The address of the service's page about it, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

impl MatchedRelease {
    /// What it goes by: the release's ID, or the album's where there is no
    /// release.
    pub fn id(&self) -> Option<&ExternalId> {
        self.edition.as_ref().or(self.album.as_ref())
    }
}

/// What was decided about one release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Identification {
    /// The release of the library.
    pub release_id: ReleaseId,
    /// What came of it.
    #[cfg_attr(test, ts(as = "crate::open::Open<IdentificationOutcome>"))]
    pub outcome: IdentificationOutcome,
    /// How the album was looked up, or what was tried last: a word, such as
    /// `file_identifier`, `disc_id` or `toc`. Left out when there was nothing
    /// to look it up by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// Why no album was found, or why this one is only suggested, where there
    /// is more to say: a word, such as `no_candidate` or `incomplete_answer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The album that it is. An `attached` or `suggested` release has one, and
    /// no other does. Its `edition` stands for the album: which pressing the
    /// files are of is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<MatchedRelease>,
    /// When it was decided, as Unix milliseconds.
    pub decided_at_ms: u64,
}

/// The params of `identification.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct IdentificationListParams {
    /// Only what was decided about this release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<ReleaseId>,
    /// Only decisions of this outcome.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::open::known"
    )]
    pub outcome: Option<IdentificationOutcome>,
    /// The releases that came into the library before this one; from the
    /// newest when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_release_id: Option<ReleaseId>,
    /// How many at most, from 1 to 500: 50 when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The result of `identification.list`: one page of what was decided. A
/// release that is not in it, asked for alone, has yet to be identified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct IdentificationList {
    /// The library revision it read.
    pub library_revision: u64,
    /// Each decision, that of the release that came last first.
    pub identifications: Vec<Identification>,
    /// The `beforeReleaseId` that reads the next page, while there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub next_release_id: Option<ReleaseId>,
}

/// The result of `identification.settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct IdentificationSettings {
    /// Whether the hub looks its albums up at online services by itself in
    /// this run, as its configuration says. It is apart from
    /// `library.settings`' `lookups`, which is for what a listener asks to
    /// have looked up.
    pub lookups: bool,
}
