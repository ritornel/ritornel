//! Choosing the cover of one album, or a picture of one artist: `artwork.offers`, `artwork.look`,
//! `artwork.choose` and `artwork.undo`. See "Choosing a picture" in
//! docs/internals/contract.md.

use serde::{Deserialize, Serialize};

use crate::{AlbumRef, ArtistId, CommandId, DecisionId, ImageId, OpenValue, Receipt, ReleaseId};

open_enum! {
    /// Which picture an album or an artist shows, and why.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    pub enum ArtworkInForce {
        /// The art that its files have, or the artist's portrait in a picture folder.
        /// `decisionId` is there where the listener said so of a small cover.
        Own = "own",
        /// The first that was found, if any was, as there is none of its own, or only a
        /// small cover.
        Automatic = "automatic",
        /// The one that the listener picked. It shows none while `pickState` is
        /// there.
        Picked = "picked",
        /// None, as the listener says, not even its own.
        None = "none",
    }
}

open_enum! {
    /// What a tile is.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    pub enum ArtworkTileKind {
        /// The art that the album's files have, or the artist's portrait in a picture
        /// folder.
        Own = "own",
        /// A picture that services have.
        Found = "found",
    }
}

open_enum! {
    /// How far a service is with one thing that it can be asked by.
    ///
    /// The set is open: a client shows a word a newer server adds as it came.
    pub enum ArtworkKeyState {
        /// It was not asked. `artwork.look` has it asked.
        NotAsked = "not_asked",
        /// It is being asked, or its pictures downloaded, or either is next.
        /// Looking is over once neither a key nor `pickState` is in this state.
        Asking = "asking",
        /// It has pictures.
        There = "there",
        /// It has none.
        NotThere = "not_there",
        /// It could not say, or is left alone after an outage. It is asked again
        /// later.
        NotNow = "not_now",
        /// The settings say that it is not asked, or not by this.
        Off = "off",
        /// It is asked with a token, and there is none that can be used.
        NoToken = "no_token",
        /// It refused the token, and is not asked again before the server restarts.
        TokenRefused = "token_refused",
    }
}

/// A service that has the picture of a tile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ArtworkTileSource {
    /// What it goes by: the `key` of its [`LookupService`](crate::LookupService).
    pub key: String,
    /// Its name, to show.
    pub name: String,
    /// Whether it may be the cover of another edition: it was found by the album or
    /// by its names, and not by the very release.
    pub edition_unsure: bool,
    /// The line to show with it, where the service asks for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit: Option<String>,
    /// The page that this line links to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_url: Option<String>,
}

/// One picture that an album or an artist can show. The same picture from two services is one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ArtworkTile {
    /// What `artwork.choose` names it by. It has no other meaning.
    pub tile_id: String,
    /// What it is.
    #[cfg_attr(test, ts(as = "crate::open::Open<ArtworkTileKind>"))]
    pub kind: ArtworkTileKind,
    /// The services that have it, the one that stands for it first. None for its
    /// own.
    pub sources: Vec<ArtworkTileSource>,
    /// The picture. It is left out until it was downloaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
    /// How many pixels wide the picture is, once it was downloaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// And how high.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Whether it was found by a release that is all cassettes.
    pub cassette_only: bool,
    /// Whether it is what shows without a choice. A small cover of the files never is, though
    /// it shows until a better one is found: picking it is a choice.
    pub is_automatic: bool,
    /// Whether the listener picked it.
    pub is_chosen: bool,
}

/// One thing that a service can be asked by for these pictures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ArtworkKeyProgress {
    /// The service, by the `key` of its [`LookupService`](crate::LookupService).
    pub source: String,
    /// Its name, to show.
    pub name: String,
    /// What it is asked by, as a word such as `release` or `names`.
    pub asked_by: String,
    /// How far it is.
    #[cfg_attr(test, ts(as = "crate::open::Open<ArtworkKeyState>"))]
    pub state: ArtworkKeyState,
}

/// What `artwork.offers` is asked about: a kind of picture, and whose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ArtworkSubject {
    /// The cover of an album.
    AlbumCover {
        /// The release, or the group whose release it is.
        #[serde(deserialize_with = "crate::list::strict_album_ref")]
        album: AlbumRef,
    },
    /// The portrait of an artist.
    ArtistPortrait {
        /// The artist.
        artist_id: ArtistId,
    },
    /// The wide picture across an artist's page.
    ArtistHeader {
        /// The artist.
        artist_id: ArtistId,
    },
}

/// The one thing that a choice is made for: a kind of picture, and whose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ArtworkTarget {
    /// The cover of a release.
    AlbumCover {
        /// The release of the library.
        release_id: ReleaseId,
    },
    /// The portrait of an artist.
    ArtistPortrait {
        /// The artist.
        artist_id: ArtistId,
    },
    /// The wide picture across an artist's page.
    ArtistHeader {
        /// The artist.
        artist_id: ArtistId,
    },
}

impl From<ArtworkTarget> for ArtworkSubject {
    fn from(target: ArtworkTarget) -> Self {
        match target {
            ArtworkTarget::AlbumCover { release_id: id } => Self::AlbumCover {
                album: AlbumRef::Release { id },
            },
            ArtworkTarget::ArtistPortrait { artist_id } => Self::ArtistPortrait { artist_id },
            ArtworkTarget::ArtistHeader { artist_id } => Self::ArtistHeader { artist_id },
        }
    }
}

/// The params of `artwork.offers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArtworkOffersParams {
    /// What to give the pictures of.
    pub subject: ArtworkSubject,
}

/// The result of `artwork.offers`: the pictures that its subject can show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ArtworkOffers {
    /// What this is about, which `artwork.look` and `artwork.choose` take. It is kept
    /// whole when it is one that this side cannot read, which neither call can be made
    /// for.
    pub target: OpenValue<ArtworkTarget>,
    /// Stands for all that a choice would rest on. `artwork.choose` takes it.
    pub seen: String,
    /// The pictures in order, its own first.
    pub tiles: Vec<ArtworkTile>,
    /// Who can be asked, and by what.
    pub keys: Vec<ArtworkKeyProgress>,
    /// What shows, and why.
    #[cfg_attr(test, ts(as = "crate::open::Open<ArtworkInForce>"))]
    pub in_force: ArtworkInForce,
    /// The listener's choice, while one is in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<DecisionId>,
    /// Why the picture that the listener picked does not show, while the server does
    /// not have it. Nothing shows in its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(as = "Option<crate::open::Open<ArtworkKeyState>>"))]
    pub pick_state: Option<ArtworkKeyState>,
    /// The library revision that this was read at.
    pub library_revision: u64,
}

/// The params of `artwork.look`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArtworkLookParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// What to look for, as `artwork.offers` gave it.
    pub target: ArtworkTarget,
}

/// The result of `artwork.look`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ArtworkLookResult {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// Whether anybody is asked now. `artwork.offers` says how far each is, and a
    /// `library` event with `artwork_offers` when to read it again.
    pub looking: bool,
}

/// What `artwork.choose` has an album or an artist show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ArtworkChoice {
    /// The picture of a tile. Its own is what shows without a choice, unless it is a small
    /// cover that gives way to one that was found.
    Tile {
        /// Its `tileId`.
        tile_id: String,
    },
    /// None, not even its own.
    None {},
    /// What shows without a choice.
    Automatic {},
}

/// The params of `artwork.choose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArtworkChooseParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// What it is for, as `artwork.offers` gave it.
    pub target: ArtworkTarget,
    /// The `seen` of its offers, as the listener was shown them. When that is
    /// another by now, nothing is chosen, and the answer is `plan_stale`.
    pub seen: String,
    /// What it is to show.
    pub choice: ArtworkChoice,
}

/// The result of `artwork.choose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ArtworkChosen {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// What `artwork.undo` takes it back by.
    pub decision_id: DecisionId,
}

/// The params of `artwork.undo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArtworkUndoParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// What to take back, as `artwork.choose` gave it. When another choice was made
    /// for any of the same files, or for the same picture of the artist, since, nothing
    /// is undone, and the answer is `plan_stale`.
    pub decision_id: DecisionId,
}
