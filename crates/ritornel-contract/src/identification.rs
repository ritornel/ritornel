//! Which album at an online service each release of the library is, as the
//! hub found it or a listener decided it, and whether the hub looks albums up
//! by itself. See
//! docs/internals/identification.md.

use serde::{Deserialize, Serialize};

use crate::{CommandId, DecisionId, ImageId, Receipt, ReleaseId};

/// How many decisions `identification.list` gives when no limit is.
pub const DEFAULT_IDENTIFICATIONS: u32 = 50;

/// The most decisions `identification.list` gives at once.
pub const MAX_IDENTIFICATIONS: u32 = 500;

open_enum! { in_params
    /// What came of identifying a release.
    ///
    /// The set is open where a server writes it: a client shows a word a newer
    /// server adds as it came. A server refuses one it does not know in params.
    #[derive(PartialOrd, Ord)]
    pub enum IdentificationOutcome {
        /// The release is this album.
        Attached = "attached",
        /// It seems to be this album, which is for the listener to say.
        Suggested = "suggested",
        /// Albums that cannot be told apart fit it, which is for the listener to
        /// settle.
        Tie = "tie",
        /// No album was found.
        Nothing = "nothing",
        /// A listener said that it is this album. The hub looks for no other.
        Chosen = "chosen",
        /// The hub has yet to look, or to look again. Such a release is listed
        /// for what a listener decided about its files, by its ID, or where this
        /// outcome is asked for.
        Pending = "pending",
    }
}

open_enum! { in_params
    /// How a release of the library stands with its match, for a client to
    /// group and filter by. The hub decides it from the outcome and from
    /// whether it has anything left to look up, and each release is in one.
    ///
    /// The set is open where a server writes it: a client shows a word a newer
    /// server adds as it came. A server refuses one it does not know in params.
    pub enum MatchState {
        /// It has an album: `attached` or `chosen`.
        Matched = "matched",
        /// A listener is to say which album it is: `suggested` or `tie`.
        Review = "review",
        /// Nothing is decided, and the hub is yet to look it up by itself.
        Looking = "looking",
        /// It has none: `nothing`, or undecided with nothing under way, as with
        /// automatic lookups off or while it misses a file.
        Unmatched = "unmatched",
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

/// A release of the library, as it is shown. A name of more than 200
/// characters is cut, and ends in an ellipsis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct LibraryRelease {
    /// Its title. Omitted while the library has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Who it is by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// The year it came out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i64>,
    /// Its cover, for `GET /v1/images/{imageId}/{size}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
    /// How many tracks its files are of, those that are missing included. A
    /// decision about the release is about all of these files.
    pub track_count: u32,
    /// How many of those tracks have no file that is there. While there is one,
    /// the hub does not look the album up by itself.
    pub missing_track_count: u32,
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

/// A decision of the listener's about an album at an online service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct MatchDecision {
    /// The decision, which `identification.undo` takes.
    pub decision_id: DecisionId,
    /// The album that it is about.
    pub release: MatchedRelease,
}

/// A short English label for a known identification reason. Clients can
/// fall back to the outcome when a newer hub sends an unfamiliar code.
pub fn identification_reason(code: &str) -> Option<&'static str> {
    Some(match code {
        "incomplete_answer" => "Some possible matches couldn’t be checked",
        "missing_gaps" => "The files omit gaps between CD tracks",
        "no_evidence" => "Not enough information in the files",
        "no_candidate" => "Album not found",
        "too_few_files" => "Too few files to identify the album",
        "unknown_length" => "Some MusicBrainz track lengths are missing",
        "track_count" => "Different number of tracks",
        "lengths" => "Track lengths differ",
        "titles" => "Track titles differ",
        "artist" => "Different artist",
        "album" => "Different album title",
        "version" => "Different version",
        "discs" => "Different disc layout",
        "search_details" => "The artist or title differs in MusicBrainz search results",
        "short_release" => "Too few tracks for an automatic match",
        "album_type" => "Only the MusicBrainz album type differs",
        "part_of_set" => "The files cover only part of a multi-disc set",
        "sibling_set" => "The same tracks also appear in a multi-disc set",
        "disc_conflict" => "The CD ID points to another album",
        "download_only" => "MusicBrainz lists a download for this CD rip",
        "va_tracks" => "Track artists differ",
        "performer" => "The files don’t confirm the performer",
        "rival" => "Another album fits the same tracks",
        "refused" => "Previous match removed",
        _ => return None,
    })
}

/// The closest rejected edition. It can be compared, but cannot be accepted
/// as a listed match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RejectedRelease {
    /// The edition or album the hub compared.
    pub candidate: MatchedRelease,
    /// A short difference, such as “Track 2 · +51 s”. Positive means a longer file.
    pub delta: String,
}

/// What was decided about one release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Identification {
    /// The release of the library.
    pub release_id: ReleaseId,
    /// Stands for all that this row shows and that a decision about the release
    /// would rest on. `identification.choose` and `identification.refuse` take
    /// it, and refuse one that is of the past. A client reads nothing into it.
    pub seen: String,
    /// What the library shows it as. Left out once the library has it no more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<LibraryRelease>,
    /// What came of it.
    #[cfg_attr(test, ts(as = "crate::open::Open<IdentificationOutcome>"))]
    pub outcome: IdentificationOutcome,
    /// How it stands with its match. Since contract 24: an older server leaves
    /// it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(as = "Option<crate::open::Open<MatchState>>"))]
    pub state: Option<MatchState>,
    /// How the album was looked up, or what was tried last: a word, such as
    /// `file_identifier`, `disc_id`, `toc` or `search`. Left out when there was
    /// nothing to look it up by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// Why no album was found, or why this one is only suggested, where there
    /// is more to say: a word, such as `no_candidate`, `incomplete_answer`, or
    /// `refused` when a listener refused the album that was found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The album that it is. An `attached`, `suggested` or `chosen` release
    /// has one, and no other does. Its `edition` stands for the album: which
    /// pressing the files are of is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<MatchedRelease>,
    /// For a `tie`: what fits, one of each album when a disc named them, and
    /// ten at most.
    pub tied: Vec<MatchedRelease>,
    /// Since contract 26, on a miss with a candidate. Track lists for this and ties are served
    /// separately by `identification.compare`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub near: Option<RejectedRelease>,
    /// When it was decided, as Unix milliseconds: 0 when nothing was.
    pub decided_at_ms: u64,
    /// For a `chosen` release: the listener's choice, which
    /// `identification.undo` takes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice_decision_id: Option<DecisionId>,
    /// Choices for other files than the release has now, or that were refused
    /// since, the oldest first. Each counts again once one release has just the
    /// files it was made for and no such refusal stands.
    pub dormant_choices: Vec<MatchDecision>,
    /// How many older ones there are besides those listed: the last ten of each
    /// row, and more of one that was asked for by its `releaseId`.
    pub more_dormant_choices: u32,
    /// What a listener said that its files are not, the oldest first. The hub
    /// finds neither the release nor its album for any of them again.
    pub refusals: Vec<MatchDecision>,
    /// How many older ones there are, as for `moreDormantChoices`.
    pub more_refusals: u32,
}

/// The params of `identification.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct IdentificationListParams {
    /// Only this release. It is given also when nothing was found or decided
    /// about it, as `pending`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<ReleaseId>,
    /// Only releases of this outcome. With `pending` those are given too that
    /// nothing was found or decided about, which are left out without it.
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
    /// How many at most, from 1 to 500: 50 when left out. A page with much to
    /// say has fewer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The result of `identification.list`: one page of what was found and
/// decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct IdentificationList {
    /// The library revision it read.
    pub library_revision: u64,
    /// Whether the hub asks an online service which albums it has, as
    /// `providers.list` says of each.
    pub automatic_lookups: bool,
    /// Each decision, that of the release that came last first.
    pub identifications: Vec<Identification>,
    /// The `beforeReleaseId` that reads the next page, while there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub next_release_id: Option<ReleaseId>,
}

/// An album at a service as a call names it. It is an [`ExternalId`] that is
/// sent, so it takes no field that the server does not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NamedId {
    /// The service and the kind of thing, such as `musicbrainz:release`.
    pub scheme: String,
    /// The ID there.
    pub value: String,
}

impl From<ExternalId> for NamedId {
    fn from(of: ExternalId) -> Self {
        Self {
            scheme: of.scheme,
            value: of.value,
        }
    }
}

/// How `identification.choose` takes the album it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ChooseMode {
    /// As the row shows it, as `matched` or among `tied`. It is never looked
    /// up.
    Accept,
    /// By its ID at MusicBrainz, where it is looked up.
    LookUp,
}

/// The params of `identification.choose`: the release is this album.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IdentificationChooseParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The release of the library.
    pub release_id: ReleaseId,
    /// The `seen` of its row, as the listener was shown it. When that is
    /// another by now, nothing is chosen, and the answer is `plan_stale`.
    pub seen: String,
    /// What it is: for one that is listed, the `edition` there, or the `album`
    /// of one that has no edition.
    pub named: NamedId,
    /// Whether that is the one listed, or one to look up.
    pub mode: ChooseMode,
}

/// The params of `identification.refuse`: the release is not this album.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IdentificationRefuseParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The release of the library.
    pub release_id: ReleaseId,
    /// The `seen` of its row, as the listener was shown it. When that is
    /// another by now, nothing is refused, and the answer is `plan_stale`.
    pub seen: String,
    /// What it is not, which the row shows as `matched` or among `tied`: its
    /// `edition`, or the `album` of one that has none.
    pub named: NamedId,
}

/// The params of `identification.undo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IdentificationUndoParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The choice or refusal to undo.
    pub decision_id: DecisionId,
}

/// The result of `identification.choose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct MatchChosen {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// The choice.
    pub decision_id: DecisionId,
    /// The release that was chosen. The service may have joined the one that
    /// was asked for to another, which this is then.
    pub release: MatchedRelease,
    /// Why one that was looked up does not fit the files, if it does not: a
    /// word, as `reason` of `identification.list` has. It is chosen all the
    /// same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub misfit: Option<String>,
}

/// The result of `identification.refuse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct MatchRefused {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// The refusal.
    pub decision_id: DecisionId,
    /// The release that was refused.
    pub release: MatchedRelease,
}

/// The result of `identification.undo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct MatchUndone {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// The undo.
    pub decision_id: DecisionId,
    /// The choice or refusal that it undid.
    pub undoes_decision_id: DecisionId,
    /// The title of the release that was about.
    pub title: String,
}

/// The params of `identification.compare`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IdentificationCompareParams {
    /// The release of the library.
    pub release_id: ReleaseId,
}

/// The params of `identification.search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct IdentificationSearchParams {
    /// The release of the library.
    pub release_id: ReleaseId,
    /// The artist to search for: the one that the release's files name when
    /// left out. An empty one searches by the title alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// The album's title, in the same way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// The params of `identification.editions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct IdentificationEditionsParams {
    /// The release of the library.
    pub release_id: ReleaseId,
    /// The album at MusicBrainz, as `identification.search` gives it: a
    /// `musicbrainz:release-group`.
    pub album: NamedId,
    /// The `nextOffset` of the page before: 0 for the first when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
}

/// The result of `identification.compare` and of `identification.editions`: the
/// files of one release beside the track list of each candidate, the best
/// first. What says how the release stands is given by `identification.compare`
/// alone, and `nextOffset` by `identification.editions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct MatchComparisons {
    /// The library revision that the files were read at.
    pub library_revision: u64,
    /// The candidates.
    pub comparisons: Vec<Comparison>,
    /// How many more there are that are not listed. Of an album's editions, those
    /// on the pages before are not counted.
    pub more: u32,
    /// The `offset` that reads the next of an album's editions, while there are
    /// any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u32>,
    /// How the hub looked the release up, as `step` of `identification.list`
    /// has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// Why no album was found, or why this one is only suggested, as `reason`
    /// of `identification.list` has it. A suggestion may differ in no row and
    /// have one, such as `incomplete_answer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Who the album is by as the files have it, to show beside the `artist` of
    /// a candidate. Left out when they do not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_artist: Option<String>,
    /// Since contract 26, the difference shown for the closest rejected edition, if kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub near_delta: Option<String>,
    /// Whether a rip log or CUE sheet shows that files of the release are the
    /// tracks of a CD, to show beside the `formats` of a candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_has_disc_layout: Option<bool>,
}

impl MatchComparisons {
    /// The specific reason takes precedence over the lookup method.
    pub fn explanation(&self) -> Option<&'static str> {
        if let Some(why) = self.reason.as_deref().and_then(identification_reason) {
            return Some(why);
        }
        Some(match self.step.as_deref()? {
            "file_identifier" => "Release ID in file tags",
            "disc_id" => "CD ID match",
            "toc" => "Several CDs can share these track lengths",
            "search" => "Several albums can share this artist and title",
            _ => return None,
        })
    }
}

/// The files of a release beside the track list of one candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Comparison {
    /// The candidate. `identification.choose` takes its `edition`.
    pub candidate: MatchedRelease,
    /// How many editions have this track list, this one among them.
    pub pressings: u32,
    /// Why it does not fit the files: a word, as `reason` of
    /// `identification.list` has. Left out when it fits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub misfit: Option<String>,
    /// The files and the tracks, in playing order. Empty when the hub has no
    /// track list of the candidate.
    pub rows: Vec<ComparedRow>,
}

/// A file beside its track, or either alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ComparedRow {
    /// The file. Left out for a track that no file holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<ComparedTrack>,
    /// The candidate's track. Left out for a file that it has no place for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<ComparedTrack>,
    /// Whether the two titles are not taken for the same. Never so of a file or
    /// a track alone.
    pub title_differs: bool,
    /// How much longer the file is than the track, in milliseconds, and below 0
    /// when it is shorter. Left out when either length is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length_delta_ms: Option<i64>,
    /// Whether that is more than a release that fits may differ by. Never so
    /// when either length is not known.
    pub length_differs: bool,
}

/// One side of a [`ComparedRow`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ComparedTrack {
    /// Its disc, from 1. It is 1 where nothing says which.
    pub disc: u32,
    /// Its number on that disc, or 0 for one hidden before the first track.
    pub number: u32,
    /// Its title, empty where there is none.
    pub title: String,
    /// How long it is, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length_ms: Option<u64>,
}

/// The result of `identification.search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AlbumCandidates {
    /// The albums that were found, the likeliest first.
    pub albums: Vec<AlbumCandidate>,
}

/// An album at an online service, by those of its editions that a search found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AlbumCandidate {
    /// Its ID there, which `identification.editions` takes.
    pub album: ExternalId,
    /// Its title.
    pub title: String,
    /// Who it is by.
    pub artist: String,
    /// The earliest year that any of them came out, where the service knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    /// What kinds of album it is, in the service's words, such as `Album` and
    /// `Live`. Empty when the service does not say.
    pub kinds: Vec<String>,
    /// The numbers of tracks that they have, each once and the least first.
    pub track_counts: Vec<u32>,
    /// How many editions were found. The album may have more.
    pub editions: u32,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Id;

    /// A hub of contract 23 says nothing of the state, and its rows are read.
    #[test]
    fn row_of_an_older_server_has_no_state() {
        let release = ReleaseId::from(Id::from_bytes([1; 16]));
        let mut row = json!({
            "releaseId": release, "seen": "s", "outcome": "nothing", "tied": [],
            "decidedAtMs": 1, "dormantChoices": [], "moreDormantChoices": 0,
            "refusals": [], "moreRefusals": 0,
        });
        let read: Identification = serde_json::from_value(row.clone()).unwrap();
        assert_eq!(read.state, None);
        assert_eq!(serde_json::to_value(read).unwrap(), row);
        // One that a newer server adds is kept as it came.
        row["state"] = json!("later");
        let read: Identification = serde_json::from_value(row.clone()).unwrap();
        assert!(matches!(read.state, Some(MatchState::Unrecognized(_))));
        assert_eq!(serde_json::to_value(read).unwrap(), row);
    }
}
