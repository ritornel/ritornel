//! Who made an album, as online services say it: `albums.credits`. See
//! docs/internals/album-credits.md.

use serde::{Deserialize, Serialize};

use crate::{ArtworkSource, Identification, ImageId, ReleaseId, TrackId};

/// The most bytes that an [`AlbumCredits`] takes, as JSON. Entries that would
/// make it larger are left out, from the last heading back, and counted.
pub const MAX_CREDITS_BYTES: usize = 512 * 1024;

/// The most roles that one [`CreditEntry`] lists.
pub const MAX_ENTRY_ROLES: usize = 50;

open_enum! {
    /// What came of asking a service who made an album.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    #[derive(PartialOrd, Ord)]
    pub enum CreditState {
        /// What it said counts in the credits. It may be asked again, and that
        /// stays until something else takes its place.
        Fetched = "fetched",
        /// It is yet to be asked, or yet to answer all that it is asked.
        Waiting = "waiting",
        /// It failed, and is asked again within the hour.
        Failed = "failed",
        /// It is asked by what the service before it says of the album. That one
        /// has failed, is switched off, or has nothing that can be read.
        Blocked = "blocked",
        /// It is not asked, as online lookups are off, or its own switch is.
        LookupsOff = "lookups_off",
        /// It answers nobody without a token, and the listener has given none.
        NoToken = "no_token",
        /// It refuses the listener's token, and is not asked again before the
        /// server restarts.
        TokenRefused = "token_refused",
        /// It has no such album, or nothing leads to one there.
        Absent = "absent",
        /// It answered with nothing that this server can read.
        Unreadable = "unreadable",
    }
}

open_enum! {
    /// What the people of a [`CreditSection`] are under, in the order that a
    /// page has them.
    pub enum CreditHeading {
        /// Whoever played, sang, conducted or arranged.
        Performers = "performers",
        /// Whoever wrote the music or the words.
        Writing = "writing",
        /// Whoever produced, recorded, mixed or mastered it.
        ProductionAndSound = "production_and_sound",
        /// Whoever only assisted with that.
        Assistants = "assistants",
        /// Whoever made the sleeve.
        Artwork = "artwork",
        /// Whoever did the business around it.
        Business = "business",
    }
}

/// A page at a service that credits are from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreditPage {
    /// Its address, for people.
    pub url: String,
}

/// A service that is asked who made the album.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreditProvider {
    /// What it goes by: `musicbrainz` or `discogs`. It never changes.
    pub key: String,
    /// Its name, as in "Data provided by Discogs".
    pub name: String,
    /// What came of it.
    #[cfg_attr(test, ts(as = "crate::open::Open<CreditState>"))]
    pub state: CreditState,
    /// The pages that the credits in this answer are from. None for a service that
    /// was read and has no part in what is shown.
    pub pages: Vec<CreditPage>,
}

/// Tracks next to one another, by their places in
/// [`AlbumCredits::track_ids`] from 0. Both ends are included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TrackSpan {
    /// The first of them.
    pub first: u32,
    /// The last of them.
    pub last: u32,
}

/// One thing that somebody did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreditRole {
    /// The words for it. More than 200 characters are cut, and end in an
    /// ellipsis.
    pub text: String,
    /// On which tracks. None when it is not known which.
    pub tracks: Vec<TrackSpan>,
    /// Whether nobody says what they did. `text` is only the server's word for
    /// anybody under the heading then, such as "Performer".
    pub implied: bool,
}

/// Somebody under a heading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct CreditEntry {
    /// Their name. More than 200 characters are cut, and end in an ellipsis.
    pub name: String,
    /// The tracks that they are credited on: every one for the whole album, and
    /// none when it is not known which. There may be more than their roles
    /// have.
    pub tracks: Vec<TrackSpan>,
    /// What they did, fifty at most.
    pub roles: Vec<CreditRole>,
    /// How many more there are.
    pub more_roles: u32,
    /// Their portrait, a square. Omitted when none is known yet, or they get none.
    /// Since contract 23.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
}

/// A heading with whoever is under it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CreditSection {
    /// The heading.
    #[cfg_attr(test, ts(as = "crate::open::Open<CreditHeading>"))]
    pub heading: CreditHeading,
    /// Whether it is of less interest than the ones before it, and may be
    /// folded away.
    pub secondary: bool,
    /// Whoever is under it, in order. Never empty.
    pub entries: Vec<CreditEntry>,
}

/// The result of `albums.credits`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AlbumCredits {
    /// The release that this is of: for a group, the one it is set to show.
    pub release_id: ReleaseId,
    /// Which album it is, as the row that a page of `identification.list` gives for it. It
    /// has credits while a match is in force, which is the outcomes `attached`
    /// and `chosen`.
    pub identification: Identification,
    /// The services, in the order they are asked. None without a match.
    pub providers: Vec<CreditProvider>,
    /// The album's tracks, in the order of `albums.get`. None without sections.
    pub track_ids: Vec<TrackId>,
    /// The headings, in order and without empty ones.
    pub sections: Vec<CreditSection>,
    /// How many more entries there are under these headings and the ones after
    /// them, where the answer would have become too large.
    pub more_entries: u32,
    /// The credits that the portraits in the sections require, each once, in the order
    /// that the sections have them. A client prints them in one line. Omitted when none
    /// of their sources asks for one. Since contract 23.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<ArtworkSource>>"))]
    pub portrait_sources: Vec<ArtworkSource>,
    /// The library revision this was read at.
    pub library_revision: u64,
}
