//! Corrections: the evidence a library keeps for correcting itself from
//! MusicBrainz. See docs/internals/corrections.md.
//!
//! The calls name files and folders by their path under their root. What
//! each needs is its row in the method table: `curation.discs`, which lists
//! folders, needs `folders:manage`.

use serde::{Deserialize, Serialize};

use crate::Receipt;
use crate::{ArtistId, CommandId, DecisionId, ProposalId, ReleaseId, SourceItemId};

/// What a MusicBrainz ID is: a UUID in lower case. A field that holds one is
/// named `mb…Id`, and is a string with this pattern, not an entity ID.
#[cfg(test)]
pub(crate) const MUSICBRAINZ_ID: &str =
    "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$";

/// The params of `curation.discs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiscsParams {
    /// One folder, by its path under its root, with `/` between its parts.
    /// Its discs come with the file at each position. Left out, every
    /// disc of the library comes, without its files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub folder: Option<String>,
}

open_enum! {
    /// How a disc's layout was found.
    #[derive(PartialOrd, Ord)]
    pub enum LayoutMethod {
        /// A drive's table of sectors in a rip log.
        Log = "log",
        /// A CUE sheet, with the exact lengths of the files it names.
        Cue = "cue",
        /// A CUE sheet whose files were renamed since it was written.
        RenamedCue = "renamed_cue",
        /// The files' lengths in order, checked against an AccurateRip disc ID
        /// printed beside them.
        AccurateRip = "accuraterip",
        /// The files' lengths in order, checked against the CDDB ID a CUE
        /// sheet prints.
        Cddb = "cddb",
    }
}

/// One file at one position of a disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DiscFile {
    /// The track's position on the disc, from 1, or 0 for a file that holds
    /// the whole disc.
    pub position: u32,
    /// The file, by its path under its root.
    pub path: String,
}

/// One layout of one folder's files: one CD, as its sidecars give it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Disc {
    /// The root the folder is in, by its name.
    pub root: String,
    /// The folder, by its path under its root: empty for the root.
    pub folder: String,
    /// The MusicBrainz disc ID the layout gives.
    pub disc_id: String,
    /// How many tracks it has.
    pub tracks: u32,
    /// How long it is, in CD sectors.
    pub sectors: u64,
    /// Each way it was found, in the order found.
    pub methods: Vec<LayoutMethod>,
    /// Whether the layout may not be the disc's: a CUE sheet that disagrees
    /// with the CDDB ID it prints.
    pub provisional: bool,
    /// Whether one file holds the whole disc.
    pub whole_file: bool,
    /// Whether every track was matched to one file by its length.
    pub matched: bool,
    /// The file at each position, when one folder was asked for. Empty
    /// otherwise.
    pub files: Vec<DiscFile>,
}

/// The result of `curation.discs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DiscList {
    /// The library revision it read.
    pub library_revision: u64,
    /// How many folders hold audio, of those asked about.
    pub folders: u64,
    /// How many of those have at least one layout that is not provisional.
    pub with_layout: u64,
    /// Each layout, by root, folder and disc ID.
    pub discs: Vec<Disc>,
}

/// The params of `curation.lookup`. It names one album: a release, or a
/// folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct LookupParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// A release, by its ID: the discs of the folders its files are in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<ReleaseId>,
    /// A folder, by its path under its root: its discs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// The root the folder is in, by its name. Needed only when more than
    /// one root has a folder of that path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// Ask again about a disc that has a reply already.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<bool>"))]
    pub again: bool,
}

/// What became of one disc a lookup was about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum LookupOutcome {
    /// It was asked about, and the reply names releases.
    Replied,
    /// It was asked about, and the catalogue does not know it.
    NotFound,
    /// It had a reply already, and was not asked about again.
    Kept,
    /// Asking failed. Nothing was kept for it.
    Failed,
}

/// One album a reply names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CatalogAlbum {
    /// Its MusicBrainz release group ID.
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_group_id: String,
    /// Its title.
    pub title: String,
    /// Who it is credited to, as written.
    pub artist: String,
    /// The year it was first released, when the catalogue knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub first_year: Option<u32>,
    /// How many of the releases the reply names are of this album.
    pub releases: u32,
}

/// One disc a lookup was about, and what its current reply says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DiscLookup {
    /// The disc ID asked about.
    pub disc_id: String,
    /// What became of it.
    pub outcome: LookupOutcome,
    /// Why asking failed: one line that can be shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub failure: Option<String>,
    /// The albums its current reply names, if it has one.
    pub albums: Vec<CatalogAlbum>,
}

/// The result of `curation.lookup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LookupDone {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// Each disc, in the order asked.
    pub discs: Vec<DiscLookup>,
}

/// What a yes to a candidate would change, worked out cheaply. A preview
/// says exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProposalChange {
    /// Only an ID.
    Knows,
    /// A kind or a first year as well.
    Gains,
    /// Files join or part: an album title, a credit or a disc number.
    Moves,
}

/// The result of `curation.list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CurationSummary {
    /// The library revision it read.
    pub library_revision: u64,
    /// Whether the library may be asked about at MusicBrainz.
    pub lookups: bool,
    /// Open proposals.
    pub open: u64,
    /// How many groups they make.
    pub groups: u64,
    /// Of the open proposals, those whose likeliest candidate moves files.
    pub moves: u64,
    /// Those that add a kind or a first year.
    pub gains: u64,
    /// Those that add only an ID.
    pub knows: u64,
}

/// An album a proposal's disc may be on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ProposalCandidate {
    /// Its MusicBrainz release group ID: the album.
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_group_id: String,
    /// For an edition: the release's MusicBrainz ID. Its title and first
    /// year are then the release's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_id: Option<String>,
    /// For an edition: where the release came out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// For an edition: how many media the release has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<u32>,
    /// Its title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Who it is credited to.
    pub artist: String,
    /// Its kind, such as `album`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_type: Option<String>,
    /// The year it first came out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_year: Option<u32>,
    /// How many of the replies' releases are of it.
    pub releases: u32,
    /// What a yes would change.
    pub change: ProposalChange,
    /// The values a yes would put on the files. Only from
    /// `curation.get`; empty in a list.
    pub values: Vec<FileValue>,
}

/// One tag value a yes would put on one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct FileValue {
    /// The file's ID.
    pub source_item_id: SourceItemId,
    /// The root the file is in, by its name.
    pub root: String,
    /// The file, by its path under its root.
    pub path: String,
    /// The field, named as tags are read: `album`, `album_artist`,
    /// `album_artists`, `album_artist_sort`, `mb_album_artist`,
    /// `disc_number`, `track_number`, `mb_release_group`, `mb_release`,
    /// `primary_type` or `original_date`.
    pub field: String,
    /// Its position among the field's values, from 0.
    pub ordinal: u32,
    /// The value, or nothing when the yes clears the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// What the file says for it now, as the catalog reads it. Only from
    /// `curation.preview`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<String>,
}

/// What a proposal rests on: one disc, by its layout and the reply about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProposalEvidence {
    /// The disc ID.
    pub disc_id: String,
    /// How its layout was found.
    pub methods: Vec<LayoutMethod>,
    /// How many releases the current reply about it names.
    pub releases: u32,
    /// When that reply came, as Unix milliseconds.
    pub replied_at_ms: u64,
}

/// One proposal: that a disc of the library is one album, or that discs
/// of one album are one release of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Proposal {
    /// Its ID. Worked out again, the same proposal keeps it.
    pub proposal_id: ProposalId,
    /// Its kind: `album` or `edition`.
    pub kind: String,
    /// The proposal its group is named by. Proposals about the same album
    /// share it, and are shown and answered together.
    pub group_id: ProposalId,
    /// The root its folder is in, by its name.
    pub root: String,
    /// The folder, by its path under its root.
    pub folder: String,
    /// How many files it is about.
    pub file_count: u32,
    /// Its candidates, the likeliest first.
    pub candidates: Vec<ProposalCandidate>,
    /// A digest of all of it, which a yes names.
    pub fingerprint: String,
    /// The files, by their paths. Only from `curation.get`.
    pub files: Vec<String>,
    /// What it rests on. Only from `curation.get`.
    pub rests_on: Vec<ProposalEvidence>,
}

/// The result of `curation.list`: where curation stands, and every open
/// proposal, by group, then root and folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CurationList {
    /// The counts, at the library revision both were read at.
    #[serde(flatten)]
    pub summary: CurationSummary,
    /// Each proposal, without its files, evidence or values.
    pub proposals: Vec<Proposal>,
}

/// The params of `curation.apply`: the answer it records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CurationApplyParams {
    /// Says yes to proposals.
    Confirm(ConfirmParams),
    /// Says no to one.
    Decline(DeclineParams),
    /// Says releases are separate albums, or artists are separate artists.
    KeepApart(KeepApartParams),
    /// Says two artists, or two releases, are one. Since contract 27.
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 27)))]
    Merge(MergeParams),
    /// Takes apart the discs of a release that the hub put together. Since contract 27.
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 27)))]
    Split(SplitParams),
    /// Takes earlier answers back.
    Undo(UndoParams),
}

impl CurationApplyParams {
    /// The command's ID.
    pub const fn command_id(&self) -> CommandId {
        match self {
            Self::Confirm(params) => params.command_id,
            Self::Decline(params) => params.command_id,
            Self::KeepApart(params) => params.command_id,
            Self::Merge(params) => params.command_id,
            Self::Split(params) => params.command_id,
            Self::Undo(params) => params.command_id,
        }
    }
}

/// The params of `curation.get`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProposalGetParams {
    /// The proposal.
    pub proposal_id: ProposalId,
}

/// The result of `curation.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProposalGot {
    /// The library revision it read.
    pub library_revision: u64,
    /// The proposal, whole.
    pub proposal: Proposal,
}

/// One proposal with the candidate to preview it with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct Choice {
    /// The proposal.
    pub proposal_id: ProposalId,
    /// The candidate, by its MusicBrainz release group ID. Left out, the
    /// likeliest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_group_id: Option<String>,
    /// For an edition: the candidate release, by its MusicBrainz ID. Left
    /// out, the likeliest of the album's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_id: Option<String>,
}

/// The params of `curation.preview`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewParams {
    /// The proposals, each once with its candidate, previewed together as
    /// one. Choices whose values disagree for one field of one file are
    /// refused.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<Choice>>"))]
    pub choices: Vec<Choice>,
    /// Or answers, to preview their undo: what it would give back, and
    /// which answers resting on them it would undo too. Not with
    /// `choices`.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<DecisionId>>"))]
    pub undo_decision_ids: Vec<DecisionId>,
    /// Or two artists, to preview a merge of the first into the second.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<ArtistId>>"))]
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 27)))]
    pub merge_artist_ids: Vec<ArtistId>,
    /// Or two releases, in the same way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<ReleaseId>>"))]
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 27)))]
    pub merge_release_ids: Vec<ReleaseId>,
}

/// One album as a preview shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AlbumShape {
    /// The title its tile shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The credit its tile shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// Its kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_type: Option<String>,
    /// The year it first came out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_year: Option<u32>,
    /// How many releases it holds.
    pub releases: u32,
    /// How many discs its fullest release has.
    pub discs: u32,
    /// How many tracks are on it, on all its releases.
    pub tracks: u32,
}

/// One artist as a preview shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ArtistShape {
    /// Their name.
    pub name: String,
    /// How many albums they are credited on.
    pub albums: u32,
    /// How many tracks they are credited on.
    pub tracks: u32,
}

/// The result of `curation.preview`: the albums the files are on now,
/// with everything else on them, and the albums they would be on. Nothing
/// is written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PreviewShown {
    /// The library revision it read.
    pub library_revision: u64,
    /// The albums now.
    pub now: Vec<AlbumShape>,
    /// The albums after.
    pub after: Vec<AlbumShape>,
    /// For a merge of artists, or an undo that is about artists: those artists now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<ArtistShape>>"))]
    pub artists_now: Vec<ArtistShape>,
    /// The same artists after.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<ArtistShape>>"))]
    pub artists_after: Vec<ArtistShape>,
    /// For an undo: every answer it would undo, those asked for and those
    /// resting on them, oldest first. Empty for choices.
    pub undoes_decision_ids: Vec<DecisionId>,
    /// How many recordings would be joined into another: copies of one
    /// recording, such as two editions' of it, that are two recordings now
    /// and would be one.
    pub recordings_joined: u32,
    /// How many recordings would be parted from one they are now: copies
    /// that are one recording now and would be two.
    pub recordings_parted: u32,
    /// The values the choices would put on the files.
    pub values: Vec<FileValue>,
}

/// A yes to one proposal's candidate, naming the proposal as it was shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Confirmation {
    /// The proposal.
    pub proposal_id: ProposalId,
    /// The candidate, by its MusicBrainz release group ID: for an
    /// edition, the album's.
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_group_id: String,
    /// For an edition: the candidate release, by its MusicBrainz ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_id: Option<String>,
    /// The proposal's fingerprint as it was shown. A proposal that has
    /// changed since is refused, and nothing is written.
    pub fingerprint: String,
}

/// The params of a `curation.apply` that confirms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConfirmParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// Each yes, all kept in one write or none.
    pub answers: Vec<Confirmation>,
}

/// One answer a command wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AnswerWritten {
    /// The answer's ID.
    pub decision_id: DecisionId,
    /// The proposal a yes or a no to one answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<ProposalId>,
    /// The answer an undo undid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undoes_decision_id: Option<DecisionId>,
}

/// The result of `curation.apply`, whatever it does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Answered {
    /// The receipt. Every answer is at its revision.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// Each answer written.
    pub answers: Vec<AnswerWritten>,
    /// Whether anything shown changed: an album, a song or an artist.
    pub moved: bool,
}

/// The params of a `curation.apply` that declines: no to a proposal, as it was shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeclineParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The proposal.
    pub proposal_id: ProposalId,
    /// Its fingerprint as it was shown. A proposal that has changed since
    /// is refused, and nothing is written.
    pub fingerprint: String,
    /// The candidate not to offer these files again, by its MusicBrainz
    /// release group ID; with `stop_asking`, none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_group_id: Option<String>,
    /// For an edition: the release not to offer them again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_id: Option<String>,
    /// Ask no more about these files, by any proposal of this one's kind
    /// (and, for an album, its editions), in place of naming a candidate.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<bool>"))]
    pub stop_asking: bool,
}

/// The params of a `curation.apply` that keeps apart: two albums, or two artists,
/// never to be one. It names two of either.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeepApartParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// Two releases, by their IDs: the files on each now are never put on
    /// one release, or in one release group, with the other's. Empty for artists.
    pub release_ids: Vec<ReleaseId>,
    /// Or two artists, by their IDs, since contract 27. One may be a name that the other is
    /// [also tagged as](crate::ArtistPage::also_tagged_as), which then has a page of
    /// its own again. This goes before a merge of the two.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<ArtistId>>"))]
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 27)))]
    pub artist_ids: Vec<ArtistId>,
}

/// The params of a `curation.apply` that merges: two artists, or two releases, that
/// are one. It names two of either, and the first is joined to the second.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MergeParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The two artists. Two that the files give different MusicBrainz IDs, or
    /// that are kept apart, are refused as `invalid`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<ArtistId>>"))]
    pub artist_ids: Vec<ArtistId>,
    /// Or the two releases, whose files are then on one. Two that are kept apart
    /// are refused as `invalid`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<ReleaseId>>"))]
    pub release_ids: Vec<ReleaseId>,
}

/// The params of a `curation.apply` that splits a release that the hub put together
/// of discs filed apart: each of its [discs](crate::AlbumPage::discs) is an album
/// again, until this is undone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SplitParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The release.
    pub release_id: ReleaseId,
}

/// The params of a `curation.apply` that undoes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UndoParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The answers to undo, all in one write or none.
    pub decision_ids: Vec<DecisionId>,
}

open_enum! {
    /// What an answer said.
    pub enum AnswerVerb {
        /// Yes to a proposal's candidate.
        Confirm = "confirm",
        /// Not this candidate, for a proposal's files.
        Decline = "decline",
        /// Ask no more about a proposal's files.
        StopAsking = "stop_asking",
        /// Never put two albums' files on one album, or take two artists for one.
        KeepApart = "keep_apart",
        /// Two artists, or two releases, are one.
        Merge = "merge",
        /// The undo of an earlier answer.
        Undo = "undo",
    }
}

/// One answer in the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Answer {
    /// Its ID.
    pub decision_id: DecisionId,
    /// What it said.
    pub verb: AnswerVerb,
    /// For a yes or a no to a proposal: the proposal it answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<ProposalId>,
    /// For a yes, or a no to a candidate: the album, by its MusicBrainz
    /// release group ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_group_id: Option<String>,
    /// What a yes or a no to a proposal was about: `album` or `edition`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// For a yes or a no to an edition: the release, by its MusicBrainz ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_id: Option<String>,
    /// For a yes or a no to a candidate: the album's title, as it was
    /// shown. For a merge, a split or a keep-apart: what it was about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// For an undo: the answer it undid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undoes_decision_id: Option<DecisionId>,
    /// For an answer that was undone: the undo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone_by_decision_id: Option<DecisionId>,
    /// How many files it is about: those it put values on, or a no's.
    pub files: u32,
    /// When it was given, as Unix milliseconds.
    pub answered_at_ms: u64,
}

/// The params of `curation.answers`: one page of the ledger.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct AnswersParams {
    /// The answers older than this one; from the newest when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_decision_id: Option<DecisionId>,
    /// How many at most: 50 when left out, and never more than 500.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The result of `curation.answers`: one page of the ledger, newest
/// first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AnswerList {
    /// The library revision it read.
    pub library_revision: u64,
    /// Each answer, newest first.
    pub answers: Vec<Answer>,
    /// The `beforeDecisionId` that reads the next page, while there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub next_decision_id: Option<DecisionId>,
}

/// The params of `curation.answer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnswerParams {
    /// The answer.
    pub decision_id: DecisionId,
}

/// An album a yes was given among, as it was shown: all of it for the one
/// said yes to, its ID and title for the others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AnsweredCandidate {
    /// Its MusicBrainz release group ID.
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_group_id: String,
    /// For an edition: the release, by its MusicBrainz ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, schemars(pattern(MUSICBRAINZ_ID)))]
    pub mb_release_id: Option<String>,
    /// Its title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Who it is credited to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// Its kind: `album`, `single`, `ep`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_type: Option<String>,
    /// When it first came out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_date: Option<String>,
    /// How many of the replies' releases were of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub releases: Option<u32>,
}

/// A disc a yes rested on: its disc ID, and when the reply it was read
/// from came.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AnsweredReply {
    /// The disc ID.
    pub disc_id: String,
    /// When MusicBrainz replied, as Unix milliseconds.
    pub replied_at_ms: u64,
}

/// A layout of a disc a yes rested on, as it was then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AnsweredLayout {
    /// The disc ID it gives.
    pub disc_id: String,
    /// The folder it is of, by its path under its root.
    pub folder: String,
    /// Each way it was found, in the order found.
    pub methods: Vec<LayoutMethod>,
    /// Whether it may not be the disc's.
    pub provisional: bool,
}

/// What an answer rested on and said, kept by value when it was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AnswerEvidence {
    /// For a yes or a no to a candidate: the candidate, as it was shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub candidate: Option<AnsweredCandidate>,
    /// For a yes: the albums it was chosen among, in the order shown.
    pub candidates: Vec<AnsweredCandidate>,
    /// For a yes: each disc it rested on, with its reply.
    pub replies: Vec<AnsweredReply>,
    /// For a yes: each layout of those discs.
    pub layouts: Vec<AnsweredLayout>,
    /// For a yes: the values it put on the files, each with the file as it
    /// is named now.
    pub values: Vec<FileValue>,
    /// For an undo of an answer that rested on others: the answers it was
    /// undone with.
    pub rests_on_decision_ids: Vec<DecisionId>,
}

/// The result of `curation.answer`: one answer, and what it rested on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AnswerGot {
    /// The library revision it read.
    pub library_revision: u64,
    /// The answer.
    pub answer: Answer,
    /// What it rested on and said.
    pub evidence: AnswerEvidence,
}
