//! Large lists, read through views. See "Large lists" in
//! docs/internals/contract.md.
//!
//! `list.open` resolves a query once into an ordered list of row IDs held
//! by the server, and returns a view ID and an exact total. Membership and
//! order are frozen in the view; what a row says is read fresh each time
//! it is asked for. A view is replaced, never changed: when the library
//! changes the server sends a [`crate::ListEvent`], and a client that must take a
//! new order opens a successor with [`Replaces`], naming the row it wants
//! to keep in place.
//!
//! - `list.open` takes a [`ListOpenParams`] and returns a [`ListOpened`].
//! - `list.window` takes a [`ListWindowParams`] and returns a [`ListWindow`].
//! - `list.sections` takes a [`ViewParams`] and returns [`ListSections`]:
//!   where each letter, or each stretch of time, begins.
//! - `list.locate` takes a [`ListLocateParams`] and returns a
//!   [`ListLocated`]: the index of a row, by ID or by the start of its name.
//! - `list.close` takes a [`ViewParams`] and returns a [`ListClosed`].
//!
//! A row the library no longer has comes back as a [`Row::Gone`] at its
//! index. A view that has ended fails every call with `view_expired`, and
//! the client opens it again.

use serde::{Deserialize, Serialize};

use crate::{ArtistId, ImageId, RecordingId, ReleaseGroupId, ReleaseId, ServerId, TrackId};
use crate::{Id, RecordType};

/// What a list holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ListKind {
    /// The artists who have a record in the library: one [`ArtistRow`]
    /// each.
    Artists,
    /// The library's records: one [`AlbumTile`] for each release group
    /// shown as one tile, and one for each release of a group shown
    /// expanded.
    Albums,
    /// Track appearances: one [`SongRow`] each.
    Songs,
}

impl ListKind {
    /// Every kind.
    pub const ALL: &[Self] = &[Self::Artists, Self::Albums, Self::Songs];

    /// The sort keys a list of this kind takes, the first being the one it
    /// takes when none is named.
    pub const fn sorts(self) -> &'static [SortKey] {
        match self {
            Self::Artists => &[SortKey::Name],
            Self::Albums => &[
                SortKey::Artist,
                SortKey::Title,
                SortKey::Year,
                SortKey::Added,
                SortKey::Discography,
                SortKey::Plays,
            ],
            Self::Songs => &[SortKey::Title, SortKey::Album, SortKey::Plays],
        }
    }

    /// The predicates a filter on a list of this kind may use.
    pub const fn predicates(self) -> &'static [PredicateName] {
        match self {
            Self::Artists => &[],
            Self::Albums => &[
                PredicateName::ByArtist,
                PredicateName::WithArtist,
                PredicateName::RatedAtLeast,
                PredicateName::AddedWithin,
                PredicateName::PlayedWithin,
                PredicateName::OfKind,
                PredicateName::Artists,
                PredicateName::Albums,
                PredicateName::All,
            ],
            Self::Songs => &[
                PredicateName::ByArtist,
                PredicateName::NoRecord,
                PredicateName::RatedAtLeast,
                PredicateName::AddedWithin,
                PredicateName::PlayedWithin,
                PredicateName::OfKind,
                PredicateName::Artists,
                PredicateName::Albums,
                PredicateName::Tracks,
                PredicateName::All,
            ],
        }
    }
}

/// An order a list can be read in. Every order ends in a fixed tiebreak,
/// so that it is total and a view of the same query twice has the same
/// order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    /// Artists: by name, A to Z, as a person files them: a sort name where
    /// there is one, a leading "The", "A" or "An" set aside, case and
    /// accents ignored, and names that begin with no letter after Z.
    Name,
    /// Records: by artist, as [`SortKey::Name`] orders them, then by the
    /// year each first came out, oldest first, then by title.
    Artist,
    /// Records and songs: by title, A to Z, by the same rule as names.
    Title,
    /// Records: by the year each first came out, newest first, then by
    /// artist and title. Records with no year come last.
    Year,
    /// Records: by when they came into the library, newest first.
    Added,
    /// Songs: by record, as [`SortKey::Artist`] orders records, then by
    /// disc and track number.
    Album,
    /// Records of one artist, filed as a discography the way a person who
    /// knows the records would file them: their albums, with EPs and
    /// records of no known kind among them, then singles, live
    /// recordings, collections and rarities, and last the records of
    /// others they appear on. Within each, newest first by the year each
    /// first came out, records with no year last, then by title. Each
    /// [`Shelf`] is a section. The list's filter names the artist, with
    /// [`Predicate::ByArtist`] or [`Predicate::WithArtist`]; without one it
    /// is refused as `invalid`.
    Discography,
    /// Records and songs: by plays that count, most first. A song has its
    /// recording's, and a record all its songs'.
    Plays,
}

/// One key of a query's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Sort {
    /// The order.
    pub key: SortKey,
}

/// The version of the filter language this server reads. A filter carries
/// the version it was written in, so a saved one can be read later.
pub const FILTER_VERSION: u32 = 1;

/// The most IDs a predicate that takes a set may hold.
pub const MAX_FILTER_IDS: usize = 1_000;

/// A filter: a versioned query tree ("Large lists" in
/// docs/internals/contract.md). Version 1 supports the [`Predicate`] variants
/// below.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Filter {
    /// The version of the filter language it is written in. A server
    /// refuses a version it does not read with `unsupported`.
    pub version: u32,
    /// What a row must satisfy.
    #[serde(rename = "where")]
    pub predicate: Predicate,
}

/// A condition on a row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum Predicate {
    /// Records whose artist credit names this artist, or songs whose
    /// credit does: an artist's records and songs.
    ByArtist {
        /// The artist.
        #[serde(rename = "artistId")]
        artist_id: ArtistId,
    },
    /// Records whose artist credit names this artist, or that have a song
    /// whose credit does: everything of theirs, and the records of others
    /// they appear on. Records only.
    WithArtist {
        /// The artist.
        #[serde(rename = "artistId")]
        artist_id: ArtistId,
    },
    /// Songs on no record: files that name no album. Songs only.
    NoRecord,
    /// Songs rated at least so, and records with such a song.
    RatedAtLeast {
        /// The rating, from 1 to 100.
        rating: u8,
    },
    /// Songs and records that came into the library in the last so many
    /// days. A record came in when the oldest of its songs did.
    AddedWithin {
        /// How many days, at least 1.
        days: u32,
    },
    /// Songs with a play that counts in the last so many days, and records
    /// with such a song.
    PlayedWithin {
        /// How many days, at least 1.
        days: u32,
    },
    /// Records of this kind, or the songs on them. A record whose kind is
    /// not known is of none.
    OfKind {
        /// The kind.
        kind: RecordType,
    },
    /// Records whose artist credit names any of these artists, or songs
    /// whose credit or record's does. It is a set, and so may stand beside
    /// another predicate that names an artist.
    Artists {
        /// The artists, at most 1000.
        #[serde(rename = "artistIds")]
        artist_ids: Vec<ArtistId>,
    },
    /// These records, or the songs on them.
    Albums {
        /// The records, at most 1000: release groups or releases.
        albums: Vec<AlbumRef>,
    },
    /// These songs. Songs only.
    Tracks {
        /// The track appearances, at most 1000.
        #[serde(rename = "trackIds")]
        track_ids: Vec<TrackId>,
    },
    /// Every one of these holds. At most one of them may name an artist.
    All {
        /// The conditions.
        of: Vec<Predicate>,
    },
}

impl Predicate {
    /// The predicate's name, as the descriptor lists it.
    pub const fn name(&self) -> PredicateName {
        match self {
            Self::ByArtist { .. } => PredicateName::ByArtist,
            Self::WithArtist { .. } => PredicateName::WithArtist,
            Self::NoRecord => PredicateName::NoRecord,
            Self::RatedAtLeast { .. } => PredicateName::RatedAtLeast,
            Self::AddedWithin { .. } => PredicateName::AddedWithin,
            Self::PlayedWithin { .. } => PredicateName::PlayedWithin,
            Self::OfKind { .. } => PredicateName::OfKind,
            Self::Artists { .. } => PredicateName::Artists,
            Self::Albums { .. } => PredicateName::Albums,
            Self::Tracks { .. } => PredicateName::Tracks,
            Self::All { .. } => PredicateName::All,
        }
    }
}

/// The name of a predicate, as the descriptor lists what a list supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PredicateName {
    /// [`Predicate::ByArtist`].
    ByArtist,
    /// [`Predicate::WithArtist`].
    WithArtist,
    /// [`Predicate::NoRecord`].
    NoRecord,
    /// [`Predicate::RatedAtLeast`].
    RatedAtLeast,
    /// [`Predicate::AddedWithin`].
    AddedWithin,
    /// [`Predicate::PlayedWithin`].
    PlayedWithin,
    /// [`Predicate::OfKind`].
    OfKind,
    /// [`Predicate::Artists`].
    Artists,
    /// [`Predicate::Albums`].
    Albums,
    /// [`Predicate::Tracks`].
    Tracks,
    /// [`Predicate::All`].
    All,
}

/// What a list is of, and in what order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Query {
    /// A substring that the row's title, artist or album must contain,
    /// ignoring case and accents. A query of one or two characters matches
    /// the start of a word instead, since nearly every row contains a
    /// letter or two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub text: Option<String>,
    /// A condition every row must satisfy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub filter: Option<Filter>,
    /// The order. At most one key in this version: each key carries its
    /// own tiebreak. Left out, a list takes its kind's first order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub sort: Option<Vec<Sort>>,
}

/// A stretch of a view's rows: from `offset`, at most `limit` of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Window {
    /// The index of the first row.
    pub offset: u64,
    /// How many rows, at most the descriptor's `maxWindowRows`.
    pub limit: u64,
}

/// The view a new one replaces, and the row to keep in place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Replaces {
    /// The view. It is closed when the new one opens, and calls on it fail
    /// with `view_expired` from then on.
    pub view: String,
    /// The ID of the row the client wants to keep where it is on screen,
    /// such as the first one visible: an `artistId`, an album's `ref` ID
    /// or a `trackId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub anchor: Option<String>,
}

/// The params of `list.open`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListOpenParams {
    /// What the list holds.
    pub kind: ListKind,
    /// Which rows, and in what order.
    #[serde(default)]
    pub query: Query,
    /// The rows to send with the answer, so that a screen can draw at once.
    /// Left out, none are sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub window: Option<Window>,
    /// The view this one replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub replaces: Option<Replaces>,
}

/// The result of `list.open`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListOpened {
    /// The view's ID, for the calls that read it.
    pub view: String,
    /// How many rows the view has. It never changes: a scrollbar can be
    /// exact.
    pub total: u64,
    /// The library revision the view was resolved at.
    pub library_revision: u64,
    /// The index of the first row in `rows`.
    pub offset: u64,
    /// The rows of the window asked for, in order. Empty when none was.
    pub rows: Vec<Row>,
    /// Where the anchor row of the view this replaces is in this one. It is
    /// left out when nothing was replaced, no anchor was named, or the
    /// anchor is not in this view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub anchor_index: Option<u64>,
}

/// The params of `list.window`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListWindowParams {
    /// The view.
    pub view: String,
    /// The index of the first row.
    pub offset: u64,
    /// How many rows, at most the descriptor's `maxWindowRows`.
    pub limit: u64,
}

/// The result of `list.window`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListWindow {
    /// The view.
    pub view: String,
    /// The index of the first row in `rows`.
    pub offset: u64,
    /// The rows, in order. Fewer than asked for at the end of the view.
    pub rows: Vec<Row>,
}

/// The params of a call that names only a view: `list.sections` and
/// `list.close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ViewParams {
    /// The view.
    pub view: String,
}

/// Where one section of a view begins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Section {
    /// What the section is: a letter, `#` for names that begin with no
    /// letter, a year, a stretch of time such as "This week" or
    /// "October", or in a discography the kind of record, such as
    /// "Singles".
    pub label: String,
    /// The index of its first row.
    pub index: u64,
    /// In a discography, the kind of record the section holds. A client
    /// chooses its own words and its layout by this, and not by `label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub shelf: Option<Shelf>,
}

/// The kinds of record an artist's discography is filed under, in the
/// order it files them. See [`SortKey::Discography`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Shelf {
    /// Albums, EPs among them, and every record whose kind is not known.
    Albums,
    /// Singles.
    Singles,
    /// Live recordings, of whatever kind.
    Live,
    /// Collections and rarities: compilations, remixes, demos and the
    /// like.
    Collections,
    /// Records of others that the artist appears on: their name is on a
    /// song and not on the record.
    AppearsOn,
}

impl Shelf {
    /// Every shelf, in the order a discography files them.
    pub const ALL: &[Self] = &[
        Self::Albums,
        Self::Singles,
        Self::Live,
        Self::Collections,
        Self::AppearsOn,
    ];

    /// The shelf's name, as a section's label gives it.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Albums => "Albums",
            Self::Singles => "Singles",
            Self::Live => "Live",
            Self::Collections => "Collections and rarities",
            Self::AppearsOn => "Appears on",
        }
    }
}

/// The result of `list.sections`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListSections {
    /// The sections, in the view's order. Letters for an order by name or
    /// title, years for an order by year, stretches of time for an order
    /// by when. Empty for an order that has none.
    pub sections: Vec<Section>,
}

/// The params of `list.locate`: a view, and a row's ID or the start of its
/// name. Exactly one of the two is given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListLocateParams {
    /// The view.
    pub view: String,
    /// The row's ID: an `artistId`, an album's `ref` ID or a `trackId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub id: Option<String>,
    /// The start of what the view is ordered by, as typed, for
    /// type-to-find. It finds the first row whose sort text begins with it,
    /// or else the first row after where it would be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub prefix: Option<String>,
}

/// The result of `list.locate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListLocated {
    /// The row's index, or `null` when the view does not hold it.
    pub index: Option<u64>,
}

/// The result of `list.close`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListClosed {
    /// Whether a view by that ID was open. Closing one that is not changes
    /// nothing.
    pub closed: bool,
}

/// One row of a view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Row {
    /// A row of a list of artists.
    Artist(ArtistRow),
    /// A row of a list of records.
    Album(AlbumTile),
    /// A row of a list of songs.
    Song(SongRow),
    /// A row the library no longer has, at the index it had.
    Gone(GoneRow),
}

/// A row the library no longer has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct GoneRow {
    /// Always `true`.
    pub gone: bool,
}

/// An artist credit as it is written, and the artists it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Credit {
    /// The whole credit as one string, such as "Simon & Garfunkel".
    pub text: String,
    /// The artists it names, in order.
    pub artist_ids: Vec<ArtistId>,
}

/// One artist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ArtistRow {
    /// The artist.
    pub artist_id: ArtistId,
    /// Their name, as displayed. `null` until the library has one.
    pub name: Option<String>,
    /// The name they are filed under, where it differs from how it is
    /// written, such as "Beatles, The".
    pub sort_name: Option<String>,
    /// How many records name them in their credit, counted as the Albums
    /// list shows them.
    pub album_count: u64,
    /// How many songs on those records there are, and loose songs of
    /// theirs.
    pub track_count: u64,
    /// Their picture: their portrait where the library has one, else the
    /// cover of their earliest record that has one. `null` when neither.
    pub image_id: Option<ImageId>,
    /// Whether `imageId` is their portrait, not a cover.
    pub portrait: bool,
}

/// What an Albums tile points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AlbumRef {
    /// A release group shown as one tile.
    ReleaseGroup {
        /// The release group.
        id: ReleaseGroupId,
    },
    /// One release of a group shown expanded.
    Release {
        /// The release.
        id: ReleaseId,
    },
}

impl AlbumRef {
    /// The ID, whichever kind it is.
    pub fn id(&self) -> Id {
        match *self {
            Self::ReleaseGroup { id } => id.into(),
            Self::Release { id } => id.into(),
        }
    }
}

/// A format, as a copy of a track has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Format {
    /// The codec, such as `flac` or `mp3`.
    pub codec: String,
    /// Whether it is lossless.
    pub lossless: bool,
    /// Bits a sample, for a format that has them.
    pub bit_depth: Option<u32>,
    /// Samples a second.
    pub sample_rate_hz: u32,
    /// The bit rate, for a lossy format.
    pub bitrate_kbps: Option<u32>,
}

/// The quality of a record: the best copy across its tracks, and whether
/// the tracks differ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Quality {
    /// The best format any of its tracks has: lossless before lossy, then
    /// more bits, a higher rate, a higher bit rate.
    pub best: Format,
    /// Whether its tracks are in more than one format.
    pub varies: bool,
}

/// One tile of the Albums list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AlbumTile {
    /// What the tile is.
    #[serde(rename = "ref")]
    pub album: AlbumRef,
    /// The title of the release it shows. `null` until the library has one.
    pub title: Option<String>,
    /// Who it is by.
    pub artist_credit: Option<Credit>,
    /// The year it first came out, for a group shown as one tile, or the
    /// release's own year.
    pub year: Option<i64>,
    /// How many tracks the release it shows has.
    pub track_count: u64,
    /// How long they are together.
    pub duration_ms: u64,
    /// How many versions its group has. 1 for a record with one.
    pub version_count: u64,
    /// Its cover, for `GET /v1/art/{artId}/{size}`. `null` when it has none.
    pub image_id: Option<ImageId>,
    /// The best copy across its tracks. `null` when none of its tracks has
    /// a copy the library has read.
    pub quality: Option<Quality>,
}

/// Which copy of a track a copy is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CopyRole {
    /// The file the owner keeps.
    Master,
    /// A copy made from it for a smaller device.
    Derived,
}

/// One copy of a track: which server has it, and its format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TrackCopy {
    /// The server that has it. `servers.list` says whether it can be
    /// reached.
    pub server_id: ServerId,
    /// Which copy it is.
    pub role: CopyRole,
    /// Its format.
    #[serde(flatten)]
    pub format: Format,
}

/// One row of the Songs list: a track appearance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SongRow {
    /// The track appearance.
    pub track_id: TrackId,
    /// The recording it is of.
    pub recording_id: RecordingId,
    /// The release it is on. `null` for a loose file.
    pub release_id: Option<ReleaseId>,
    /// Its title.
    pub title: Option<String>,
    /// Who it is by.
    pub artist_credit: Option<Credit>,
    /// The title of its release.
    pub album_title: Option<String>,
    /// Its disc number.
    pub disc: Option<i64>,
    /// Its track number.
    pub track: Option<i64>,
    /// The year of its release.
    pub year: Option<i64>,
    /// How long it is.
    pub duration_ms: Option<i64>,
    /// How many times its recording has been played, by the current rule.
    pub play_count: u64,
    /// When its recording was last played, or `null` when no dated play
    /// exists.
    pub last_played_at: Option<i64>,
    /// When it came into the library.
    pub added_at: Option<i64>,
    /// The copies of it that exist, and where.
    pub copies: Vec<TrackCopy>,
    /// The listener's stars for its recording, 0 to 100, ten to the half
    /// star, or `null` when it has none.
    pub rating: Option<u32>,
    /// Whether its recording is loved, here or at a service.
    pub loved: bool,
}

/// What a list of each kind supports, as the descriptor says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListSupport {
    /// The kind.
    pub kind: ListKind,
    /// The orders it can be read in, the first being the one it takes
    /// when none is named.
    pub sorts: Vec<SortKey>,
    /// The predicates a filter on it may use.
    pub predicates: Vec<PredicateName>,
}

impl ListSupport {
    /// What this build supports for every kind.
    pub fn all() -> Vec<Self> {
        ListKind::ALL
            .iter()
            .map(|kind| Self {
                kind: *kind,
                sorts: kind.sorts().to_vec(),
                predicates: kind.predicates().to_vec(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn id(byte: u8) -> Id {
        Id::from_bytes([byte; 16])
    }

    #[test]
    fn a_query_is_text_a_versioned_filter_and_an_order() {
        let wire = json!({
            "kind": "albums",
            "query": {
                "text": "night",
                "filter": {
                    "version": 1,
                    "where": { "is": "by_artist", "artistId": ArtistId::from(id(0xa1)) },
                },
                "sort": [{ "key": "year" }],
            },
            "window": { "offset": 0, "limit": 100 },
            "replaces": { "view": "v1", "anchor": id(0xb2).to_string() },
        });
        let params: ListOpenParams = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(params.kind, ListKind::Albums);
        assert_eq!(
            params.query.filter.as_ref().unwrap().predicate,
            Predicate::ByArtist {
                artist_id: id(0xa1).into()
            }
        );
        assert_eq!(serde_json::to_value(&params).unwrap(), wire);

        // Everything but the kind may be left out.
        let bare: ListOpenParams = serde_json::from_value(json!({ "kind": "artists" })).unwrap();
        assert_eq!(bare.query, Query::default());
        assert_eq!(
            serde_json::to_value(&bare).unwrap(),
            json!({ "kind": "artists", "query": {} })
        );
        assert!(serde_json::from_value::<ListOpenParams>(json!({ "kind": "playlists" })).is_err());
    }

    #[test]
    fn a_row_says_what_kind_it_is_and_a_gone_row_says_only_that() {
        let gone = serde_json::to_value(Row::Gone(GoneRow { gone: true })).unwrap();
        assert_eq!(gone, json!({ "type": "gone", "gone": true }));
        let tile = Row::Album(AlbumTile {
            album: AlbumRef::ReleaseGroup { id: id(1).into() },
            title: Some("Night".to_owned()),
            artist_credit: None,
            year: Some(1997),
            track_count: 12,
            duration_ms: 2_700_000,
            version_count: 2,
            image_id: None,
            quality: None,
        });
        let wire = serde_json::to_value(&tile).unwrap();
        assert_eq!(wire["type"], "album");
        assert_eq!(
            wire["ref"],
            json!({ "type": "release_group", "id": ReleaseGroupId::from(id(1)) })
        );
        assert_eq!(wire["imageId"], json!(null));
        assert_eq!(serde_json::from_value::<Row>(wire).unwrap(), tile);
    }

    #[test]
    fn every_kind_names_its_sorts_and_the_first_is_its_default() {
        let support = ListSupport::all();
        assert_eq!(support.len(), 3);
        assert_eq!(support[0].sorts, [SortKey::Name]);
        assert_eq!(support[1].sorts[0], SortKey::Artist);
        assert_eq!(
            support[2].predicates,
            [
                PredicateName::ByArtist,
                PredicateName::NoRecord,
                PredicateName::RatedAtLeast,
                PredicateName::AddedWithin,
                PredicateName::PlayedWithin,
                PredicateName::OfKind,
                PredicateName::Artists,
                PredicateName::Albums,
                PredicateName::Tracks,
                PredicateName::All,
            ]
        );
        assert!(!support[1].predicates.contains(&PredicateName::Tracks));
    }

    #[test]
    fn a_predicate_names_its_figures_and_its_sets() {
        for (predicate, wire) in [
            (
                Predicate::RatedAtLeast { rating: 80 },
                json!({ "is": "rated_at_least", "rating": 80 }),
            ),
            (
                Predicate::PlayedWithin { days: 30 },
                json!({ "is": "played_within", "days": 30 }),
            ),
            (
                Predicate::OfKind {
                    kind: RecordType::Ep,
                },
                json!({ "is": "of_kind", "kind": "ep" }),
            ),
            (
                Predicate::Artists {
                    artist_ids: vec![id(1).into()],
                },
                json!({ "is": "artists", "artistIds": [ArtistId::from(id(1))] }),
            ),
            (
                Predicate::Albums {
                    albums: vec![AlbumRef::ReleaseGroup { id: id(2).into() }],
                },
                json!({
                    "is": "albums",
                    "albums": [{ "type": "release_group", "id": ReleaseGroupId::from(id(2)) }],
                }),
            ),
            (
                Predicate::Tracks {
                    track_ids: vec![id(3).into()],
                },
                json!({ "is": "tracks", "trackIds": [TrackId::from(id(3))] }),
            ),
        ] {
            assert_eq!(serde_json::to_value(&predicate).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<Predicate>(wire).unwrap(),
                predicate
            );
        }
    }

    #[test]
    fn predicates_nest_and_a_discography_section_names_its_shelf() {
        let wire = json!({
            "is": "all",
            "of": [{ "is": "by_artist", "artistId": ArtistId::from(id(1)) }, { "is": "no_record" }],
        });
        let predicate: Predicate = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            predicate,
            Predicate::All {
                of: vec![
                    Predicate::ByArtist {
                        artist_id: id(1).into()
                    },
                    Predicate::NoRecord
                ]
            }
        );
        assert_eq!(serde_json::to_value(&predicate).unwrap(), wire);
        let section = Section {
            label: Shelf::AppearsOn.label().to_owned(),
            index: 7,
            shelf: Some(Shelf::AppearsOn),
        };
        assert_eq!(
            serde_json::to_value(&section).unwrap(),
            json!({ "label": "Appears on", "index": 7, "shelf": "appears_on" })
        );
        // A section of letters says nothing of shelves.
        let letter = Section {
            label: "A".to_owned(),
            index: 0,
            shelf: None,
        };
        assert_eq!(
            serde_json::to_value(&letter).unwrap(),
            json!({ "label": "A", "index": 0 })
        );
        assert!(Shelf::ALL.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
