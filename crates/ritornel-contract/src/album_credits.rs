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
        /// Whoever worked on this pressing alone, such as its liner notes. Since
        /// contract 28.
        Pressing = "pressing",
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
    /// The credit that this portrait requires. Omitted without one, and where its source
    /// asks for none. Since contract 28.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portrait_source: Option<ArtworkSource>,
    /// Whether somebody else whom the album credits has the same name. Left out when
    /// nobody does. Since contract 28.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(optional, as = "Option<bool>"))]
    pub same_name: bool,
    /// Whether they were in a band that the album is by when it came out, or may have
    /// been, as nobody says when they were in it. Left out for anybody else. Since
    /// contract 28.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(optional, as = "Option<bool>"))]
    pub band_member: bool,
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

/// A label that an album came out on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AlbumLabel {
    /// Its name.
    pub name: String,
    /// The number that it gave the album. Omitted where none is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalogue_number: Option<String>,
}

/// What a service says of an album besides who made it, in its own words. Each list has
/// each thing once, and fifty at most.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AlbumDetails {
    /// The labels that it came out on.
    pub labels: Vec<AlbumLabel>,
    /// Its genres.
    pub genres: Vec<String>,
    /// Its styles, which say more than a genre.
    pub styles: Vec<String>,
}

/// The result of `albums.credits`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AlbumCredits {
    /// The release that this is of: for a group, the one it is set to show.
    pub release_id: ReleaseId,
    /// Which album it is, as the row that a page of `identification.list` gives for it. It
    /// has credits while a match is in force, which is the outcomes `attached`
    /// and `chosen`.
    pub identification: Identification,
    /// The services, in the order they are asked. None without a match.
    pub providers: Vec<CreditProvider>,
    /// The album's tracks, in the order of `albums.get`. None without entries.
    pub track_ids: Vec<TrackId>,
    /// Whoever the album is by: its solo artist, and those who were in its band when it
    /// came out. Each has one entry, with all that they did as performers, writers and in
    /// production and sound, and none under those headings. Omitted when nobody is known to
    /// be one, and for a client of an earlier contract, which has them under the headings.
    /// Since contract 28.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<CreditEntry>>"))]
    pub lead: Vec<CreditEntry>,
    /// The headings, in order and without empty ones.
    pub sections: Vec<CreditSection>,
    /// How many more entries there are, in `lead`, under these headings and under the ones
    /// after them, where the answer would have become too large.
    pub more_entries: u32,
    /// What else is known of the album. Omitted when nothing is. Since contract 28.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<AlbumDetails>,
    /// The credits that the portraits of this answer require, each once, in the order that
    /// its entries have them. Since contract 28 each entry has its own as well. Omitted when none
    /// of their sources asks for one. Since contract 23.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<ArtworkSource>>"))]
    pub portrait_sources: Vec<ArtworkSource>,
    /// The library revision this was read at.
    pub library_revision: u64,
}
