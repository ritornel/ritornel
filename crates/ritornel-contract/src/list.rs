//! Stateless paginated lists and locating. See "Large lists" in
//! docs/internals/contract.md.
//!
//! - `artists.list`, `albums.list`, and `tracks.list` take a [`ListParams`]
//!   and return a [`Page`] stamped with `catalogRevision` (read in the same
//!   snapshot transaction as the items).
//! - `artists.locate`, `albums.locate`, and `tracks.locate` take typed locate
//!   params and return [`Located`]: the index of a row by ID or prefix text.

use serde::{Deserialize, Serialize};

use crate::{
    ArtistId, ImageId, MatchState, RecordingId, ReleaseGroupId, ReleaseId, ServerId, TrackId,
};
use crate::{Id, RecordType};

open_enum! { in_params
    /// What a list holds.
    pub enum ListKind {
        /// The artists who have a record in the library: one [`ArtistRow`]
        /// each.
        Artists = "artists",
        /// The library's records: one [`AlbumTile`] for each release group
        /// shown as one tile, and one for each release of a group shown
        /// expanded.
        Albums = "albums",
        /// Tracks: one [`TrackRow`] each.
        Tracks = "tracks",
    }
}

impl ListKind {
    /// The sort keys a list of this kind takes, the first being the one it
    /// takes when none is named: none for a kind this side does not know.
    pub const fn sorts(&self) -> &'static [SortKey] {
        match self {
            Self::Unrecognized(_) => &[],
            Self::Artists => &[SortKey::Name, SortKey::Plays],
            Self::Albums => &[
                SortKey::Artist,
                SortKey::Title,
                SortKey::Year,
                SortKey::Added,
                SortKey::Discography,
                SortKey::Plays,
            ],
            Self::Tracks => &[SortKey::Title, SortKey::Album, SortKey::Plays],
        }
    }

    /// The predicates a filter on a list of this kind may use.
    pub const fn predicates(&self) -> &'static [PredicateName] {
        match self {
            Self::Unrecognized(_) => &[],
            Self::Artists => &[
                PredicateName::Plays,
                PredicateName::PlayedDuring,
                PredicateName::All,
            ],
            Self::Albums => &[
                PredicateName::ByArtist,
                PredicateName::WithArtist,
                PredicateName::RatedAtLeast,
                PredicateName::AddedWithin,
                PredicateName::PlayedWithin,
                PredicateName::Plays,
                PredicateName::PlayedDuring,
                PredicateName::Released,
                PredicateName::OfKind,
                PredicateName::Artists,
                PredicateName::Albums,
                PredicateName::Match,
                PredicateName::All,
            ],
            Self::Tracks => &[
                PredicateName::ByArtist,
                PredicateName::NoRecord,
                PredicateName::RatedAtLeast,
                PredicateName::AddedWithin,
                PredicateName::PlayedWithin,
                PredicateName::Plays,
                PredicateName::PlayedDuring,
                PredicateName::Released,
                PredicateName::OfKind,
                PredicateName::Artists,
                PredicateName::Albums,
                PredicateName::Tracks,
                PredicateName::All,
            ],
        }
    }
}

open_enum! { in_params
    /// An order a list can be read in. Every order ends in a fixed tiebreak,
    /// so that it is total and a read of the same query twice has the same
    /// order.
    pub enum SortKey {
        /// Artists: by name, A to Z, as a person files them: a sort name where
        /// there is one, a leading "The", "A" or "An" set aside, case and
        /// accents ignored, and names that begin with no letter after Z.
        Name = "name",
        /// Records: by artist, as [`SortKey::Name`] orders them, then by the
        /// year each first came out, oldest first, then by title.
        Artist = "artist",
        /// Records and tracks: by title, A to Z, by the same rule as names.
        Title = "title",
        /// Records: by the year each first came out, newest first, then by
        /// artist and title. Records with no year come last.
        Year = "year",
        /// Records: by when they came into the library, newest first.
        Added = "added",
        /// Tracks: by record, as [`SortKey::Artist`] orders records, then by
        /// disc and track number.
        Album = "album",
        /// Records of one artist, filed as a discography the way a person who
        /// knows the records would file them: their albums, with EPs and
        /// records of no known kind among them, then singles, live
        /// recordings, collections and rarities, and last the records of
        /// others they appear on. Within each, newest first by the year each
        /// first came out, records with no year last, then by title. Each
        /// [`Shelf`] is a section. The list's filter names the artist, with
        /// [`Predicate::ByArtist`] or [`Predicate::WithArtist`]; without one it
        /// is refused as `invalid`.
        Discography = "discography",
        /// By counted plays, most first. A track has its recording's plays, a
        /// record those of its recordings, an artist those of their credited songs.
        Plays = "plays",
    }
}

/// One key of a query's order.
// `K` is its word: closed in params, and open where only a server writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[cfg_attr(test, schemars(rename = "Sort"))]
#[serde(rename_all = "camelCase")]
pub struct Sort<K = SortKey> {
    /// The order.
    pub key: K,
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
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Predicate {
    /// Records whose artist credit names this artist, or tracks whose
    /// credit does: an artist's records and tracks.
    /// The credit is the primary artist credit, never a role such as composer or remixer.
    ByArtist {
        /// The artist.
        #[serde(rename = "artistId")]
        artist_id: ArtistId,
    },
    /// Records whose artist credit names this artist, or that have a track
    /// whose credit does: everything of theirs, and the records of others
    /// they appear on. Records only.
    /// The credit is the primary artist credit, never a role such as composer or remixer.
    WithArtist {
        /// The artist.
        #[serde(rename = "artistId")]
        artist_id: ArtistId,
    },
    /// Tracks on no record: files that name no album. Tracks only.
    NoRecord,
    /// Tracks rated at least so, and records with such a track.
    RatedAtLeast {
        /// The rating, from 1 to 100.
        rating: u8,
    },
    /// Tracks and records that came into the library in the last so many
    /// days. A record came in when the oldest of its tracks did.
    AddedWithin {
        /// How many days, at least 1.
        days: u32,
    },
    /// Tracks with a play that counts in the last so many days, and records
    /// with such a track.
    PlayedWithin {
        /// How many days, at least 1.
        days: u32,
    },
    /// Lifetime counted plays, including those with no date. Zero means never played.
    /// On records, count a play once per tile containing its recording.
    /// On artists, count it once for each credited library artist.
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 19)))]
    Plays {
        /// Inclusive lower bound. Supply at least one bound.
        #[serde(rename = "atLeast", default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        at_least: Option<u32>,
        /// Inclusive upper bound.
        #[serde(rename = "atMost", default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        at_most: Option<u32>,
    },
    /// At least one counted play in this local calendar year or month. The
    /// period also scopes the displayed play counts and play order.
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 19)))]
    PlayedDuring {
        /// Calendar year, 1 through 9999.
        year: u16,
        /// Calendar month, 1 through 12. Omit for the whole year.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        month: Option<u8>,
        /// Minimum counted plays in the period, at least one. Defaults to one.
        #[serde(rename = "atLeast", default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        at_least: Option<u32>,
    },
    /// The album tile's year in an inclusive range, for albums and their tracks.
    /// A group uses its first year. Editions shown separately use their own.
    /// Unknown years do not match.
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 19)))]
    Released {
        /// First year, 1 through 9999.
        #[serde(rename = "fromYear")]
        from_year: u16,
        /// Last year, 1 through 9999.
        #[serde(rename = "throughYear")]
        through_year: u16,
    },
    /// Records of this kind, or the tracks on them. A record whose kind is
    /// not known is of none.
    OfKind {
        /// The kind.
        kind: RecordType,
    },
    /// Records whose artist credit names any of these artists, or tracks
    /// whose credit or record's does. It is a set, and so may stand beside
    /// another predicate that names an artist.
    /// The credit is the primary artist credit, never a role such as composer or remixer.
    Artists {
        /// The artists, at most 1000.
        #[serde(rename = "artistIds")]
        artist_ids: Vec<ArtistId>,
    },
    /// These records, or the tracks on them.
    Albums {
        /// The records, at most 1000: release groups or releases.
        albums: Vec<AlbumRef>,
    },
    /// These tracks. Tracks only.
    Tracks {
        /// The tracks, at most 1000.
        #[serde(rename = "trackIds")]
        track_ids: Vec<TrackId>,
    },
    /// Records of which a release stands so with its match, whichever of the
    /// editions that a tile stands for it is. Records only.
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 23)))]
    Match {
        /// How.
        state: MatchState,
    },
    /// Every one of these holds. At most one of them may name an artist.
    All {
        /// The conditions.
        of: Vec<Predicate>,
    },
}

pub(crate) fn check_fields<E: serde::de::Error>(
    val: &serde_json::Value,
    allowed: &[&str],
) -> Result<(), E> {
    let map = val
        .as_object()
        .ok_or_else(|| E::custom("expected an object"))?;
    map.keys()
        .find(|k| !allowed.contains(&k.as_str()))
        .map_or(Ok(()), |k| Err(E::custom(format!("unknown field `{k}`"))))
}

pub(crate) fn check_tagged<E: serde::de::Error>(
    val: &serde_json::Value,
    tag: &'static str,
    variants: &[(&str, &[&str])],
) -> Result<(), E> {
    if !val.is_object() {
        return Err(E::custom("expected an object"));
    }
    // Params also deserialize directly, without RPC dispatch. Require a string here
    // so those readers still check the fields of the selected variant.
    let name = match val.get(tag) {
        None => return Err(E::missing_field(tag)),
        Some(serde_json::Value::String(name)) => name,
        Some(_) => return Err(E::custom(format!("`{tag}` is not a string"))),
    };
    let Some((_, allowed)) = variants.iter().find(|(v, _)| v == name) else {
        let names: Vec<_> = variants.iter().map(|(v, _)| format!("`{v}`")).collect();
        let names = names.join(", ");
        return Err(E::custom(format!(
            "unknown variant `{name}`, expected one of {names}"
        )));
    };
    check_fields(val, allowed)
}

fn check_strict_predicate<E: serde::de::Error>(val: &serde_json::Value) -> Result<(), E> {
    check_tagged(
        val,
        "type",
        &[
            ("by_artist", &["type", "artistId"]),
            ("with_artist", &["type", "artistId"]),
            ("no_record", &["type"]),
            ("rated_at_least", &["type", "rating"]),
            ("added_within", &["type", "days"]),
            ("played_within", &["type", "days"]),
            ("plays", &["type", "atLeast", "atMost"]),
            ("played_during", &["type", "year", "month", "atLeast"]),
            ("released", &["type", "fromYear", "throughYear"]),
            ("of_kind", &["type", "kind"]),
            ("artists", &["type", "artistIds"]),
            ("tracks", &["type", "trackIds"]),
            ("albums", &["type", "albums"]),
            ("match", &["type", "state"]),
            ("all", &["type", "of"]),
        ],
    )?;
    crate::open::check_known::<MatchState, _>(val.get("state"))?;
    if let Some(xs) = val.get("albums").and_then(serde_json::Value::as_array) {
        xs.iter()
            .try_for_each(|i| check_fields(i, &["type", "id"]))?;
    }
    if let Some(xs) = val.get("of").and_then(serde_json::Value::as_array) {
        xs.iter().try_for_each(check_strict_predicate)?;
    }
    Ok(())
}

fn check_strict_filter<E: serde::de::Error>(val: &serde_json::Value) -> Result<(), E> {
    check_fields(val, &["version", "where"])?;
    val.get("where").map_or(Ok(()), check_strict_predicate)
}

pub(crate) fn check_strict_query<E: serde::de::Error>(val: &serde_json::Value) -> Result<(), E> {
    check_fields(val, &["text", "filter", "sort"])?;
    if let Some(f) = val.get("filter").filter(|v| !v.is_null()) {
        check_strict_filter(f)?;
    }
    if let Some(sorts) = val.get("sort").and_then(serde_json::Value::as_array) {
        for sort in sorts {
            check_fields(sort, &["key"])?;
            crate::open::check_known::<SortKey, _>(sort.get("key"))?;
        }
    }
    Ok(())
}

pub(crate) fn strict_with<'de, T: serde::de::DeserializeOwned, D: serde::Deserializer<'de>>(
    d: D,
    check: impl FnOnce(&serde_json::Value) -> Result<(), D::Error>,
) -> Result<T, D::Error> {
    let val = serde_json::Value::deserialize(d)?;
    check(&val)?;
    serde_json::from_value(val).map_err(serde::de::Error::custom)
}

pub(crate) fn strict_opt_with<'de, T: serde::de::DeserializeOwned, D: serde::Deserializer<'de>>(
    d: D,
    check: impl FnOnce(&serde_json::Value) -> Result<(), D::Error>,
) -> Result<Option<T>, D::Error> {
    let Some(val) = Option::<serde_json::Value>::deserialize(d)? else {
        return Ok(None);
    };
    check(&val)?;
    serde_json::from_value(val)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

pub(crate) fn strict_filter_opt<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Filter>, D::Error> {
    strict_opt_with(d, check_strict_filter)
}

impl Predicate {
    /// Minimum server version needed to parse the entire expression.
    pub fn min_contract_version(&self) -> u32 {
        let since = self.name().since();
        match self {
            Self::All { of } => of
                .iter()
                .map(Self::min_contract_version)
                .fold(since, u32::max),
            _ => since,
        }
    }

    /// New list conditions are read-only. Do not put them in persisted device rules.
    pub fn list_only(&self) -> bool {
        match self {
            Self::All { of } => of.iter().any(Self::list_only),
            Self::Plays { .. }
            | Self::PlayedDuring { .. }
            | Self::Released { .. }
            | Self::Match { .. } => true,
            _ => false,
        }
    }

    /// Whether this predicate reads state (ratings, play history or matches)
    /// that can change while `catalogRevision` stays constant.
    pub fn reads_mutable_state(&self) -> bool {
        match self {
            Self::RatedAtLeast { .. }
            | Self::PlayedWithin { .. }
            | Self::Plays { .. }
            | Self::PlayedDuring { .. }
            | Self::Match { .. } => true,
            Self::All { of } => of.iter().any(Self::reads_mutable_state),
            _ => false,
        }
    }

    /// Whether this predicate compares against a relative clock window
    /// (`added_within` or `played_within`).
    pub fn reads_relative_time(&self) -> bool {
        match self {
            Self::AddedWithin { .. } | Self::PlayedWithin { .. } => true,
            Self::All { of } => of.iter().any(Self::reads_relative_time),
            _ => false,
        }
    }

    /// The predicate's name, as the descriptor lists it.
    pub const fn name(&self) -> PredicateName {
        match self {
            Self::ByArtist { .. } => PredicateName::ByArtist,
            Self::WithArtist { .. } => PredicateName::WithArtist,
            Self::NoRecord => PredicateName::NoRecord,
            Self::RatedAtLeast { .. } => PredicateName::RatedAtLeast,
            Self::AddedWithin { .. } => PredicateName::AddedWithin,
            Self::PlayedWithin { .. } => PredicateName::PlayedWithin,
            Self::Plays { .. } => PredicateName::Plays,
            Self::PlayedDuring { .. } => PredicateName::PlayedDuring,
            Self::Released { .. } => PredicateName::Released,
            Self::OfKind { .. } => PredicateName::OfKind,
            Self::Artists { .. } => PredicateName::Artists,
            Self::Albums { .. } => PredicateName::Albums,
            Self::Tracks { .. } => PredicateName::Tracks,
            Self::Match { .. } => PredicateName::Match,
            Self::All { .. } => PredicateName::All,
        }
    }
}

open_enum! {
    /// The name of a predicate, as the descriptor lists what a list supports.
    pub enum PredicateName {
        /// [`Predicate::ByArtist`].
        ByArtist = "by_artist",
        /// [`Predicate::WithArtist`].
        WithArtist = "with_artist",
        /// [`Predicate::NoRecord`].
        NoRecord = "no_record",
        /// [`Predicate::RatedAtLeast`].
        RatedAtLeast = "rated_at_least",
        /// [`Predicate::AddedWithin`].
        AddedWithin = "added_within",
        /// [`Predicate::PlayedWithin`].
        PlayedWithin = "played_within",
        /// [`Predicate::Plays`].
        Plays = "plays",
        /// [`Predicate::PlayedDuring`].
        PlayedDuring = "played_during",
        /// [`Predicate::Released`].
        Released = "released",
        /// [`Predicate::OfKind`].
        OfKind = "of_kind",
        /// [`Predicate::Artists`].
        Artists = "artists",
        /// [`Predicate::Albums`].
        Albums = "albums",
        /// [`Predicate::Tracks`].
        Tracks = "tracks",
        /// [`Predicate::Match`].
        Match = "match",
        /// [`Predicate::All`].
        All = "all",
    }
}

impl PredicateName {
    /// The first contract that accepts this condition in a list.
    pub const fn since(&self) -> u32 {
        match self {
            Self::PlayedDuring | Self::Plays | Self::Released => 19,
            Self::Match => 23,
            Self::Unrecognized(_) => u32::MAX,
            _ => 18,
        }
    }
}

impl Filter {
    /// Whether this filter reads state (ratings, play history or matches) that
    /// can change while `catalogRevision` stays constant.
    pub fn reads_mutable_state(&self) -> bool {
        self.predicate.reads_mutable_state()
    }

    /// Whether this filter compares against a relative clock window.
    pub fn reads_relative_time(&self) -> bool {
        self.predicate.reads_relative_time()
    }
}

/// What a list is of, and in what order.
// `K` is its sort keys' word, as in `Sort`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[cfg_attr(test, schemars(rename = "Query"))]
// serde would ask `K: Default` for the fields it defaults, each an `Option`.
#[serde(rename_all = "camelCase", bound(deserialize = "K: Deserialize<'de>"))]
#[cfg_attr(test, ts(optional_fields))]
pub struct Query<K = SortKey> {
    /// A substring that the row's title, artist or album must contain,
    /// ignoring case and accents. A query of one or two characters matches
    /// the start of a word instead, since nearly every row contains a
    /// letter or two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// A condition every row must satisfy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Filter>,
    /// The order. At most one key in this version: each key carries its
    /// own tiebreak. Left out, a list takes its kind's first order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<Vec<Sort<K>>>,
}

impl<K> Default for Query<K> {
    fn default() -> Self {
        Self {
            text: None,
            filter: None,
            sort: None,
        }
    }
}

impl Query {
    /// Whether this side knows every word the query holds: its sort keys.
    pub fn is_known(&self) -> bool {
        self.sort.iter().flatten().all(|sort| sort.key.is_known())
    }
}

/// The params of `artists.list`, `albums.list`, and `tracks.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct ListParams {
    /// A substring that the row's title, artist or album must contain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// A condition every row must satisfy.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_filter_opt"
    )]
    pub filter: Option<Filter>,
    /// The order. Left out, the collection takes its default order.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::open::known"
    )]
    pub sort: Option<SortKey>,
    /// The index of the first item to return.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<u64>"))]
    pub offset: u64,
    /// Maximum number of items to return, at most `limits.maxPageRows`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// Whether to include section jump indices in the response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_sections: Option<bool>,
    /// Optional reference clock timestamp (Unix milliseconds) for relative-time
    /// predicates so multi-page reads evaluate one instant across pages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of_at_ms: Option<i64>,
}

impl ListParams {
    /// Whether this query reads state (`plays` sort, `rated_at_least`, `match`,
    /// or `played_within`) that can change while `catalogRevision` stays constant.
    pub fn reads_mutable_state(&self) -> bool {
        self.sort == Some(SortKey::Plays)
            || self
                .filter
                .as_ref()
                .is_some_and(Filter::reads_mutable_state)
    }

    /// Whether this query compares against a relative clock window.
    pub fn reads_relative_time(&self) -> bool {
        self.filter
            .as_ref()
            .is_some_and(Filter::reads_relative_time)
    }
}

/// One stateless page of list items, stamped with the `catalogRevision` of
/// the snapshot in which the items were read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[cfg_attr(test, schemars(rename = "Page_of_{T}"))]
#[serde(rename_all = "camelCase")]
pub struct Page<T> {
    /// The items in this page, in order.
    pub items: Vec<T>,
    /// Total matching items across the whole list.
    pub total: u64,
    /// The index of the first item in `items`.
    pub offset: u64,
    /// Projected catalog revision read in the same snapshot as `items`.
    pub catalog_revision: u64,
    /// Durable library revision read in the same snapshot as `items`.
    pub library_revision: u64,
    /// Section jump indices when `includeSections` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub sections: Option<Vec<Section>>,
}

/// What `artists.locate` searches for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ArtistLocateTarget {
    /// Locate a specific artist by ID.
    Artist {
        /// The artist ID.
        artist_id: ArtistId,
    },
    /// Locate the first artist whose sort text starts with `text`, or the
    /// insertion point after where it would be.
    Prefix {
        /// Typed prefix text.
        text: String,
    },
}

/// The params of `artists.locate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct ArtistsLocateParams {
    /// A substring matching the list query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Filter matching the list query.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_filter_opt"
    )]
    pub filter: Option<Filter>,
    /// Sort order matching the list query.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::open::known"
    )]
    pub sort: Option<SortKey>,
    /// Optional reference clock timestamp (Unix milliseconds) for relative-time
    /// predicates so a `.locate` after paginated reads uses the same instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of_at_ms: Option<i64>,
    /// What to locate.
    pub target: ArtistLocateTarget,
}

/// What `albums.locate` searches for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AlbumLocateTarget {
    /// Locate a specific album (release group or expanded release).
    Album {
        /// The album reference.
        #[serde(rename = "ref", deserialize_with = "strict_album_ref")]
        album: AlbumRef,
    },
    /// Locate the first album whose sort text starts with `text`, or the
    /// insertion point after where it would be.
    Prefix {
        /// Typed prefix text.
        text: String,
    },
}

/// The params of `albums.locate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct AlbumsLocateParams {
    /// A substring matching the list query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Filter matching the list query.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_filter_opt"
    )]
    pub filter: Option<Filter>,
    /// Sort order matching the list query.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::open::known"
    )]
    pub sort: Option<SortKey>,
    /// Optional reference clock timestamp (Unix milliseconds) for relative-time
    /// predicates so a `.locate` after paginated reads uses the same instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of_at_ms: Option<i64>,
    /// What to locate.
    pub target: AlbumLocateTarget,
}

/// What `tracks.locate` searches for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum TrackLocateTarget {
    /// Locate a specific track by ID.
    Track {
        /// The track ID.
        track_id: TrackId,
    },
    /// Locate the first track whose sort text starts with `text`, or the
    /// insertion point after where it would be.
    Prefix {
        /// Typed prefix text.
        text: String,
    },
}

/// The params of `tracks.locate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct TracksLocateParams {
    /// A substring matching the list query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Filter matching the list query.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_filter_opt"
    )]
    pub filter: Option<Filter>,
    /// Sort order matching the list query.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::open::known"
    )]
    pub sort: Option<SortKey>,
    /// Optional reference clock timestamp (Unix milliseconds) for relative-time
    /// predicates so a `.locate` after paginated reads uses the same instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of_at_ms: Option<i64>,
    /// What to locate.
    pub target: TrackLocateTarget,
}

/// The result of `artists.locate`, `albums.locate`, and `tracks.locate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Located {
    /// The row's index. Omitted when it is not in the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u64>,
    /// Total matching items in the evaluated list.
    pub total: u64,
    /// Projected catalog revision read in the same snapshot.
    pub catalog_revision: u64,
    /// Durable library revision read in the same snapshot.
    pub library_revision: u64,
}

/// Where one section of a list begins.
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

open_enum! {
    /// The kinds of record an artist's discography is filed under, in the
    /// order it files them. See [`SortKey::Discography`].
    #[derive(PartialOrd, Ord)]
    pub enum Shelf {
        /// Albums, EPs among them, and every record whose kind is not known.
        Albums = "albums",
        /// Singles.
        Singles = "singles",
        /// Live recordings, of whatever kind.
        Live = "live",
        /// Collections and rarities: compilations, remixes, demos and the
        /// like.
        Collections = "collections",
        /// Records of others that the artist appears on: their name is on a
        /// song and not on the record.
        AppearsOn = "appears_on",
    }
}

impl Shelf {
    /// The shelf's name, as a section's label gives it.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Albums => "Albums",
            Self::Singles => "Singles",
            Self::Live => "Live",
            Self::Collections => "Collections and rarities",
            Self::AppearsOn => "Appears on",
            Self::Unrecognized(_) => "Other records",
        }
    }
}

/// An artist credit as it is written, and the artists it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Credit {
    /// The whole credit as one string, such as "Simon & Garfunkel".
    pub text: String,
    /// The artists it names, in order. It is not a parse of `text`: it may
    /// be empty, may hold fewer artists than `text` names, and may repeat one.
    pub artist_ids: Vec<ArtistId>,
}

/// One artist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ArtistRow {
    /// The artist.
    pub artist_id: ArtistId,
    /// Their name, as displayed. Omitted until the library has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The name they are filed under, where it differs from how it is
    /// written, such as "Beatles, The".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_name: Option<String>,
    /// How many records name them in their credit, counted as the Albums
    /// list shows them.
    pub album_count: u64,
    /// Plays matched to this artist’s credits when filtering or ordering by plays.
    /// A listening period restricts the count to plays dated in that period.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_count: Option<u64>,
    /// How many songs on those records there are, and loose songs of
    /// theirs.
    pub track_count: u64,
    /// Their picture: their portrait where the library has one, else the
    /// cover of their earliest record that has one. Omitted when neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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

pub(crate) fn strict_album_ref<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<AlbumRef, D::Error> {
    strict_with(deserializer, |v| check_fields(v, &["type", "id"]))
}

pub(crate) fn strict_album_ref_opt<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<AlbumRef>, D::Error> {
    strict_opt_with(deserializer, |v| check_fields(v, &["type", "id"]))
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
#[cfg_attr(test, ts(optional_fields))]
pub struct Format {
    /// The codec, such as `flac` or `mp3`.
    pub codec: String,
    /// Whether it is lossless.
    pub lossless: bool,
    /// Bits a sample, for a format that has them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u32>,
    /// Samples a second.
    pub sample_rate_hz: u32,
    /// The bit rate, for a lossy format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
#[cfg_attr(test, ts(optional_fields))]
pub struct AlbumTile {
    /// What the tile is.
    #[serde(rename = "ref")]
    pub album: AlbumRef,
    /// The release it shows, which its title, cover and tracks are of. In a list
    /// with a `match` filter that is one in the state asked for, and may be
    /// another than the album's own page shows. Since contract 23: an older server
    /// leaves it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown_release_id: Option<ReleaseId>,
    /// The title of the release it shows. Omitted until the library has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Who it is by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_credit: Option<Credit>,
    /// Counted plays when the list asks for a play count or a listening period.
    /// A period counts only plays dated in that year or month.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_count: Option<u64>,
    /// The year it first came out, for a group shown as one tile, or the
    /// release's own year.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i64>,
    /// How many tracks the release it shows has.
    pub track_count: u64,
    /// How long they are together.
    pub duration_ms: u64,
    /// How many versions its group has. 1 for a record with one.
    pub version_count: u64,
    /// Its cover, for `GET /v1/images/{imageId}/{size}`. Omitted when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
    /// The best copy across its tracks. Omitted when none of its tracks has
    /// a copy the library has read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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

/// One row of the Tracks list: a track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct TrackRow {
    /// The track.
    pub track_id: TrackId,
    /// The recording it is of.
    pub recording_id: RecordingId,
    /// The release it is on. Omitted for a loose file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<ReleaseId>,
    /// Its title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Who it is by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_credit: Option<Credit>,
    /// The title of its release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_title: Option<String>,
    /// Its disc number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc: Option<i64>,
    /// Its track number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<i64>,
    /// The year of this edition. A grouped album's release filter uses the
    /// first release year of the group, which can differ from this value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i64>,
    /// How long it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    /// Counted plays of the recording, within the requested period when one is set.
    pub play_count: u64,
    /// When its recording was last played. Omitted when no dated play
    /// exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played_at_ms: Option<i64>,
    /// When it came into the library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_at_ms: Option<i64>,
    /// The copies of it that exist, and where.
    pub copies: Vec<TrackCopy>,
    /// The listener's stars for its recording, 0 to 100, ten to the half
    /// star. Omitted when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
    #[cfg_attr(test, ts(as = "crate::open::Open<ListKind>"))]
    pub kind: ListKind,
    /// The orders it can be read in, the first being the one it takes
    /// when none is named.
    #[cfg_attr(test, ts(as = "Vec<crate::open::Open<SortKey>>"))]
    pub sorts: Vec<SortKey>,
    /// The predicates a filter on it may use.
    pub predicates: Vec<PredicateName>,
}

impl ListSupport {
    /// What this build supports for every kind.
    pub fn all() -> Vec<Self> {
        Self::for_version(crate::CONTRACT_VERSION)
    }

    /// A satellite forwards list requests. Until its hub answers, advertise
    /// only the conditions every compatible hub understands.
    pub fn for_server(role: crate::ServerRole, version: u32, hub: Option<u32>) -> Vec<Self> {
        Self::for_version(if role == crate::ServerRole::Satellite {
            version.min(hub.unwrap_or(crate::MIN_CONTRACT_VERSION))
        } else {
            version
        })
    }

    /// Advertise only predicates the server answering a list understands.
    pub fn for_version(version: u32) -> Vec<Self> {
        ListKind::ALL
            .iter()
            .map(|kind| Self {
                kind: kind.clone(),
                sorts: if *kind == ListKind::Artists && version < 19 {
                    vec![SortKey::Name]
                } else {
                    kind.sorts().to_vec()
                },
                predicates: kind
                    .predicates()
                    .iter()
                    .filter(|p| {
                        p.since() <= version && (*kind != ListKind::Artists || version >= 19)
                    })
                    .cloned()
                    .collect(),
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
    fn nested_conditions_raise_the_minimum_player_version() {
        let condition = Predicate::All {
            of: vec![Predicate::All {
                of: vec![Predicate::Plays {
                    at_least: None,
                    at_most: Some(0),
                }],
            }],
        };
        assert_eq!(condition.min_contract_version(), 19);
    }

    #[test]
    fn list_params_round_trip_with_page() {
        let wire = json!({
            "text": "night",
            "filter": {
                "version": 1,
                "where": { "type": "by_artist", "artistId": ArtistId::from(id(0xa1)) },
            },
            "sort": "year",
            "offset": 0,
            "limit": 100,
            "includeSections": true,
        });
        let params: ListParams = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(params.sort, Some(SortKey::Year));
        assert_eq!(
            params.filter.as_ref().unwrap().predicate,
            Predicate::ByArtist {
                artist_id: id(0xa1).into()
            }
        );
        assert_eq!(serde_json::to_value(&params).unwrap(), wire);

        let bare: ListParams = serde_json::from_value(json!({})).unwrap();
        assert_eq!(bare, ListParams::default());
        assert_eq!(serde_json::to_value(&bare).unwrap(), json!({ "offset": 0 }));

        let page = Page {
            items: vec![AlbumTile {
                play_count: None,
                album: AlbumRef::ReleaseGroup { id: id(1).into() },
                shown_release_id: None,
                title: Some("Night".to_owned()),
                artist_credit: None,
                year: Some(1997),
                track_count: 12,
                duration_ms: 2_700_000,
                version_count: 2,
                image_id: None,
                quality: None,
            }],
            total: 1,
            offset: 0,
            catalog_revision: 42,
            library_revision: 45,
            sections: None,
        };
        let encoded = serde_json::to_value(&page).unwrap();
        assert_eq!(encoded["catalogRevision"], 42);
        assert_eq!(encoded["libraryRevision"], 45);
        assert_eq!(
            encoded["items"][0]["ref"],
            json!({ "type": "release_group", "id": ReleaseGroupId::from(id(1)) })
        );
        assert_eq!(
            serde_json::from_value::<Page<AlbumTile>>(encoded).unwrap(),
            page
        );
    }

    #[test]
    fn locate_params_tag_their_target() {
        let locate = AlbumsLocateParams {
            text: None,
            filter: None,
            sort: Some(SortKey::Artist),
            as_of_at_ms: None,
            target: AlbumLocateTarget::Album {
                album: AlbumRef::ReleaseGroup { id: id(2).into() },
            },
        };
        let wire = json!({
            "sort": "artist",
            "target": {
                "type": "album",
                "ref": { "type": "release_group", "id": ReleaseGroupId::from(id(2)) },
            },
        });
        assert_eq!(serde_json::to_value(&locate).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<AlbumsLocateParams>(wire).unwrap(),
            locate
        );
    }

    #[test]
    fn every_kind_names_its_sorts_and_the_first_is_its_default() {
        let support = ListSupport::all();
        assert_eq!(support.len(), 3);
        assert_eq!(support[0].sorts, [SortKey::Name, SortKey::Plays]);
        assert!(support[0].predicates.contains(&PredicateName::PlayedDuring));
        let old = ListSupport::for_version(18);
        assert_eq!(old[0].sorts, [SortKey::Name]);
        assert!(old[0].predicates.is_empty());
        assert_eq!(support[1].sorts[0], SortKey::Artist);
        assert_eq!(
            support[2].predicates,
            [
                PredicateName::ByArtist,
                PredicateName::NoRecord,
                PredicateName::RatedAtLeast,
                PredicateName::AddedWithin,
                PredicateName::PlayedWithin,
                PredicateName::Plays,
                PredicateName::PlayedDuring,
                PredicateName::Released,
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
                json!({ "type": "rated_at_least", "rating": 80 }),
            ),
            (
                Predicate::Plays {
                    at_least: None,
                    at_most: Some(0),
                },
                json!({"type":"plays","atMost":0}),
            ),
            (
                Predicate::PlayedDuring {
                    year: 2022,
                    month: Some(3),
                    at_least: Some(10),
                },
                json!({"type":"played_during","year":2022,"month":3,"atLeast":10}),
            ),
            (
                Predicate::Released {
                    from_year: 1980,
                    through_year: 1989,
                },
                json!({"type":"released","fromYear":1980,"throughYear":1989}),
            ),
            (
                Predicate::PlayedWithin { days: 30 },
                json!({ "type": "played_within", "days": 30 }),
            ),
            (
                Predicate::OfKind {
                    kind: RecordType::Ep,
                },
                json!({ "type": "of_kind", "kind": "ep" }),
            ),
            (
                Predicate::Artists {
                    artist_ids: vec![id(1).into()],
                },
                json!({ "type": "artists", "artistIds": [ArtistId::from(id(1))] }),
            ),
            (
                Predicate::Albums {
                    albums: vec![AlbumRef::ReleaseGroup { id: id(2).into() }],
                },
                json!({
                    "type": "albums",
                    "albums": [{ "type": "release_group", "id": ReleaseGroupId::from(id(2)) }],
                }),
            ),
            (
                Predicate::Tracks {
                    track_ids: vec![id(3).into()],
                },
                json!({ "type": "tracks", "trackIds": [TrackId::from(id(3))] }),
            ),
            (
                Predicate::Match {
                    state: MatchState::Review,
                },
                json!({ "type": "match", "state": "review" }),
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
    fn match_filter_is_of_lists_alone_and_since_23() {
        let state = MatchState::Looking;
        let nested = Predicate::All {
            of: vec![Predicate::Match { state }],
        };
        assert!(nested.list_only() && nested.reads_mutable_state());
        assert_eq!(nested.min_contract_version(), 23);
        let kinds = |version| {
            let all = ListSupport::for_version(version).into_iter();
            let taking = all.filter(|of| of.predicates.contains(&PredicateName::Match));
            taking.map(|of| of.kind).collect::<Vec<_>>()
        };
        assert_eq!(kinds(23), [ListKind::Albums]);
        assert_eq!(kinds(22), []);
        let read = |state: &str| {
            let filter = json!({"version": 1, "where": {"type": "match", "state": state}});
            serde_json::from_value::<ListParams>(json!({ "filter": filter }))
        };
        read("unmatched").unwrap();
        read("later").unwrap_err();
    }

    #[test]
    fn predicates_nest_and_a_discography_section_names_its_shelf() {
        let wire = json!({
            "type": "all",
            "of": [
                { "type": "by_artist", "artistId": ArtistId::from(id(1)) },
                { "type": "no_record" },
            ],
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

    #[test]
    fn list_and_locate_params_reject_unknown_fields() {
        let err = serde_json::from_str::<ListParams>(r#"{"limit":10,"bogus":true}"#).unwrap_err();
        assert!(err.to_string().contains("bogus"), "{err}");

        let artist_id = ArtistId::from(id(1));
        let artists_err = serde_json::from_value::<ArtistsLocateParams>(json!({
            "target": { "type": "artist", "artistId": artist_id },
            "bogus": 1,
        }))
        .unwrap_err();
        assert!(artists_err.to_string().contains("bogus"), "{artists_err}");
        let artist_target_err = serde_json::from_value::<ArtistsLocateParams>(json!({
            "target": { "type": "prefix", "text": "a", "bogus": 1 },
        }))
        .unwrap_err();
        assert!(
            artist_target_err.to_string().contains("bogus"),
            "{artist_target_err}"
        );

        let albums_err = serde_json::from_value::<AlbumsLocateParams>(json!({
            "target": { "type": "prefix", "text": "b" },
            "bogus": 1,
        }))
        .unwrap_err();
        assert!(albums_err.to_string().contains("bogus"), "{albums_err}");
        let tracks_err = serde_json::from_value::<TracksLocateParams>(json!({
            "target": { "type": "prefix", "text": "c" },
            "bogus": 1,
        }))
        .unwrap_err();
        assert!(tracks_err.to_string().contains("bogus"), "{tracks_err}");

        // Shared `Filter`, `Predicate`, `Query`, and `AlbumRef` stay tolerant for
        // responses while request parameters strictly reject unknown keys.
        assert!(
            serde_json::from_value::<Filter>(json!({
                "version": 1,
                "where": { "type": "no_record", "futureKey": true },
                "futureFilterKey": true,
            }))
            .is_ok()
        );
        assert!(
            serde_json::from_value::<Query>(json!({
                "text": "abc",
                "futureQueryKey": true,
            }))
            .is_ok()
        );

        let filter_err = serde_json::from_value::<ListParams>(json!({
            "filter": {
                "version": 1,
                "where": { "type": "no_record" },
                "bogus": true,
            }
        }))
        .unwrap_err();
        assert!(filter_err.to_string().contains("bogus"), "{filter_err}");

        let pred_err = serde_json::from_value::<ListParams>(json!({
            "filter": {
                "version": 1,
                "where": { "type": "rated_at_least", "rating": 80, "bogus": true },
            }
        }))
        .unwrap_err();
        assert!(pred_err.to_string().contains("bogus"), "{pred_err}");

        let nested_unit_err = serde_json::from_value::<ArtistsLocateParams>(json!({
            "filter": {
                "version": 1,
                "where": {
                    "type": "all",
                    "of": [{ "type": "no_record", "bogus": true }],
                },
            },
            "target": { "type": "prefix", "text": "a" },
        }))
        .unwrap_err();
        assert!(
            nested_unit_err.to_string().contains("bogus"),
            "{nested_unit_err}"
        );

        // AlbumRef tolerates additive response fields in `AlbumTile`, while
        // `AlbumsLocateParams` and `Predicate::Albums` inside requests reject them.
        let future_album_ref = json!({
            "type": "release_group",
            "id": ReleaseGroupId::from(id(2)),
            "futureNote": "v17",
        });
        let tile = serde_json::from_value::<AlbumTile>(json!({
            "ref": future_album_ref,
            "title": "Record",
            "trackCount": 1,
            "durationMs": 1000,
            "versionCount": 1,
        }))
        .unwrap();
        assert_eq!(
            tile.album,
            AlbumRef::ReleaseGroup {
                id: ReleaseGroupId::from(id(2)),
            }
        );
        let locate_album_err = serde_json::from_value::<AlbumsLocateParams>(json!({
            "target": {
                "type": "album",
                "ref": future_album_ref,
            },
        }))
        .unwrap_err();
        assert!(
            locate_album_err.to_string().contains("futureNote"),
            "{locate_album_err}"
        );
        let filter_album_err = serde_json::from_value::<ListParams>(json!({
            "filter": {
                "version": 1,
                "where": {
                    "type": "albums",
                    "albums": [future_album_ref],
                }
            }
        }))
        .unwrap_err();
        assert!(
            filter_album_err.to_string().contains("futureNote"),
            "{filter_album_err}"
        );

        let array_filter_err = serde_json::from_value::<ListParams>(json!({
            "filter": [1, { "type": "no_record" }]
        }))
        .unwrap_err();
        assert!(
            array_filter_err.to_string().contains("expected an object"),
            "{array_filter_err}"
        );

        let array_pred_err = serde_json::from_value::<ListParams>(json!({
            "filter": { "version": 1, "where": ["no_record"] }
        }))
        .unwrap_err();
        assert!(
            array_pred_err.to_string().contains("expected an object"),
            "{array_pred_err}"
        );

        let null_query_filter = serde_json::from_value::<Query>(json!({
            "text": "miles",
            "filter": null,
            "sort": [{ "key": "title" }],
        }))
        .unwrap();
        assert!(null_query_filter.filter.is_none());

        let checked_null_query = strict_with::<Query, _>(
            json!({ "text": null, "filter": null, "sort": null }),
            check_strict_query,
        )
        .unwrap();
        assert!(checked_null_query.filter.is_none());
    }

    /// Credits whose artists are not a parse of their text: one that names
    /// none, and one that names fewer than its text does, one of them twice.
    /// `scripts/tests/contract-swift.swift` reads the same file.
    const CREDITS: &str = include_str!("tests/credits.json");

    #[test]
    fn credit_artists_may_be_empty_short_or_repeated() {
        let credits: serde_json::Value = serde_json::from_str(CREDITS).unwrap();
        let tile: AlbumTile = serde_json::from_value(credits["AlbumTile"].clone()).unwrap();
        assert_eq!(serde_json::to_value(&tile).unwrap(), credits["AlbumTile"]);
        let credit = tile.artist_credit.unwrap();
        assert_eq!(credit.text, "Unattributed Players");
        assert!(credit.artist_ids.is_empty());

        let row: TrackRow = serde_json::from_value(credits["TrackRow"].clone()).unwrap();
        assert_eq!(serde_json::to_value(&row).unwrap(), credits["TrackRow"]);
        let ids = row.artist_credit.unwrap().artist_ids;
        assert_eq!(ids, [ArtistId::from(id(0x62)); 2]);
    }
}
