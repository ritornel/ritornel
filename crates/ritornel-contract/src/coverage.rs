//! How much of the library the hub has found what it looks for, the subjects
//! behind each count, and what a client has on screen: `library.coverage`,
//! `library.coverageSubjects` and `focus`. See "Coverage" and "Focus" in
//! docs/internals/contract.md.

use serde::{Deserialize, Serialize};

use crate::{ArtistId, ReleaseGroupId, ReleaseId};

/// How many subjects `library.coverageSubjects` gives when no limit is.
pub const DEFAULT_COVERAGE_SUBJECTS: u32 = 50;

/// The most subjects `library.coverageSubjects` gives at once.
pub const MAX_COVERAGE_SUBJECTS: u32 = 500;

/// An album or an artist of the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum LibrarySubject {
    /// An album, with all its releases.
    Album {
        /// The album.
        id: ReleaseGroupId,
    },
    /// An artist.
    Artist {
        /// The artist.
        id: ArtistId,
    },
    /// One release of an album.
    Release {
        /// The release.
        id: ReleaseId,
    },
}

impl std::fmt::Display for LibrarySubject {
    /// Writes its ID.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Album { id } => id.fmt(f),
            Self::Artist { id } => id.fmt(f),
            Self::Release { id } => id.fmt(f),
        }
    }
}

open_enum! { in_params
    /// What is looked for.
    ///
    /// The set is open where a server writes it: a client passes over a measure
    /// that a newer server adds. A server refuses one it does not know in params.
    #[derive(PartialOrd, Ord)]
    pub enum CoverageMeasure {
        /// Which album at a provider each release is.
        Identification = "identification",
        /// Who made each release.
        Credits = "credits",
        /// The cover of each release.
        Covers = "covers",
        /// The portrait of each artist.
        Portraits = "portraits",
        /// The wide picture of each artist.
        Headers = "headers",
    }
}

open_enum! {
    /// What a measure counts.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    pub enum CoverageUnit {
        /// The releases of the library.
        Release = "release",
        /// Its artists.
        Artist = "artist",
    }
}

open_enum! { in_params
    /// How far something is with one subject. A subject is in one state of a
    /// measure.
    ///
    /// The set is open where a server writes it: a client shows a word a newer
    /// server adds as it came. A server refuses one it does not know in params.
    #[derive(PartialOrd, Ord)]
    pub enum CoverageState {
        /// Covered: the listener's own files have it.
        Local = "local",
        /// Covered: the listener said what it is.
        Chosen = "chosen",
        /// Covered: a provider had it.
        Fetched = "fetched",
        /// The listener is to say which album it is.
        Review = "review",
        /// It is still to be asked for.
        Waiting = "waiting",
        /// It was asked for in vain, or who is to be asked is left alone. It is
        /// asked for again later.
        Failed = "failed",
        /// Who is to be asked is paused.
        Paused = "paused",
        /// What it would be asked by is not known: which album it is, or what
        /// the provider before it says.
        Blocked = "blocked",
        /// Who could be asked has no credential.
        NoCredential = "no_credential",
        /// Who could be asked refused the credential.
        CredentialRefused = "credential_refused",
        /// Nobody is asked for it, by the settings.
        Off = "off",
        /// What a provider said of it cannot be read.
        Unreadable = "unreadable",
        /// Nobody who was asked has it.
        Absent = "absent",
    }
}

impl CoverageState {
    /// Whether a subject in this state counts as covered.
    pub const fn is_covered(&self) -> bool {
        matches!(self, Self::Local | Self::Chosen | Self::Fetched)
    }
}

/// How many subjects are in one state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CoverageCount {
    /// The state.
    #[cfg_attr(test, ts(as = "crate::open::Open<CoverageState>"))]
    pub state: CoverageState,
    /// How many.
    pub count: u32,
}

/// How far one provider is with the subjects of a measure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProviderCoverage {
    /// The provider, by its key.
    pub key: String,
    /// The subjects that it had something for.
    pub covered: u32,
    /// Those that it is still to be asked about.
    pub outstanding: u32,
    /// All subjects by how far it is with each. The counts add up to the `total`
    /// of the measure, and a state that none is in is left out.
    pub states: Vec<CoverageCount>,
}

/// How far the library is by one measure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct CoverageOf {
    /// The measure.
    #[cfg_attr(test, ts(as = "crate::open::Open<CoverageMeasure>"))]
    pub measure: CoverageMeasure,
    /// What it counts.
    #[cfg_attr(test, ts(as = "crate::open::Open<CoverageUnit>"))]
    pub unit: CoverageUnit,
    /// All releases or artists of the scope, whether anything is looked for of
    /// them or not.
    pub total: u32,
    /// Those that have it: all in the states `local`, `chosen` and `fetched`.
    pub covered: u32,
    /// Those that a provider is still to be asked about, among them what failed
    /// or waits. One that is covered may be among them, as where a better picture
    /// is looked for.
    pub outstanding: u32,
    /// All of them by state. The counts add up to `total`, and a state that none
    /// is in is left out.
    pub states: Vec<CoverageCount>,
    /// When the first of those that failed or wait may be asked for again, as Unix
    /// milliseconds. It says nothing of whether there is an answer then. Left out
    /// while none does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_retry_at_ms: Option<u64>,
    /// How far each provider is, where a measure asks each of them about every
    /// subject, as credits do. Empty for the others, which ask one after another
    /// until one has it.
    pub providers: Vec<ProviderCoverage>,
}

/// The params of `library.coverage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct CoverageParams {
    /// What to count: an album, a release, or an artist with the releases that
    /// they are credited on. The whole library when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<LibrarySubject>,
}

/// The result of `library.coverage`. It carries no revision, as much of it is not
/// stored: a client reads it again on the `providers` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Coverage {
    /// Whether the totals may still grow, as a scan is running or yet to run.
    pub provisional: bool,
    /// Each measure, always in the same order.
    pub measures: Vec<CoverageOf>,
}

/// The params of `library.coverageSubjects`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct CoverageSubjectsParams {
    /// The same as of `library.coverage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<LibrarySubject>,
    /// The measure.
    #[serde(deserialize_with = "crate::open::known")]
    pub measure: CoverageMeasure,
    /// The state that they are in.
    #[serde(deserialize_with = "crate::open::known")]
    pub state: CoverageState,
    /// By which provider the state goes, for a measure that counts each. The state
    /// of the measure when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The `nextCursor` of the page before. The first page when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// How many to give, from 1 to 500. 50 when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// What came of the last request about a subject that failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct CoverageFailure {
    /// The key of the provider that was asked.
    pub provider: String,
    /// Why it failed. Left out for a caller without `folders:manage`, as it may
    /// name an address of the listener's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When it failed, as Unix milliseconds.
    pub failed_at_ms: u64,
    /// When it may be asked for again, as Unix milliseconds.
    pub retry_at_ms: u64,
}

/// One release or artist behind a count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct CoverageSubject {
    /// It: a release or an artist.
    pub subject: LibrarySubject,
    /// The title of a release, or the name of an artist.
    pub title: String,
    /// Who the release is by. Left out for an artist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// The state that it is in.
    #[cfg_attr(test, ts(as = "crate::open::Open<CoverageState>"))]
    pub state: CoverageState,
    /// The last failure that is stored about it for this measure, if there is any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<CoverageFailure>,
}

/// The result of `library.coverageSubjects`: one page, what came into the library
/// last first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct CoverageSubjects {
    /// The subjects.
    pub subjects: Vec<CoverageSubject>,
    /// What to give as `cursor` for the next page. Left out on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// The params of `focus`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct FocusParams {
    /// What the session has on screen now, in place of what it had. Nothing when
    /// left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<LibrarySubject>,
}
