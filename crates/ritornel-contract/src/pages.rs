//! Detail pages for an artist and an album. See "Entities and identifiers"
//! and "Method summary" in docs/internals/contract.md.
//!
//! - `artists.get` takes an [`ArtistGetParams`] and returns an
//!   [`ArtistPage`]: the artist's row, the colour of their picture and their header.
//!   Their records are a list, read through `albums.list` filtered
//!   [`Predicate::WithArtist`](crate::Predicate) and ordered
//!   [`SortKey::Discography`](crate::SortKey), whose sections are the
//!   shelves; their songs on no record are `tracks.list`, filtered by
//!   artist and [`Predicate::NoRecord`](crate::Predicate).
//! - `albums.get` takes an [`AlbumGetParams`] and returns an [`AlbumPage`]:
//!   one release with its tracks, in disc and track order, and the other
//!   versions of its group.
//!
//! An ID that names nothing the library has fails with `not_found`.

use serde::{Deserialize, Serialize};

use crate::{AlbumRef, AlbumTile, ArtistRow, Quality, Shelf, TrackRow};
use crate::{ArtistId, ImageId, ReleaseGroupId, ReleaseId};

/// The colour a picture is mostly made of: the hue it has most of,
/// counting each pixel by how coloured it is, and how strong the colour
/// is there. It is a hue and not a colour to paint with: a client sets its
/// lightness for its own palette, so that it reads on a dark window and a
/// light one alike. It is omitted where it would be given for a picture
/// that is close to grey all over, or one that could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DominantColor {
    /// The hue, in degrees from 0 to 359.
    pub hue: u16,
    /// How strong the colour is where it is that hue, from 0 to 100.
    pub saturation: u8,
}

/// The params of `artists.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArtistGetParams {
    /// The artist.
    pub artist_id: ArtistId,
}

/// Where a picture comes from that an online service has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ArtworkSource {
    /// The service, by the `key` of its [`Provider`](crate::Provider).
    pub source: String,
    /// The line to show with it, where the service asks for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit: Option<String>,
    /// The page that this line links to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_url: Option<String>,
}

/// The result of `artists.get`: one artist, as the Artists list has them,
/// the colour of their picture, and the wide picture across their page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ArtistPage {
    /// The artist's row. Their `imageId` is what their page is drawn from.
    #[serde(flatten)]
    pub artist: ArtistRow,
    /// The colour of that picture. Omitted when it has none, or it is close
    /// to grey.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dominant_color: Option<DominantColor>,
    /// The picture to show across the top of their page, three times as wide as it
    /// is high. Omitted when there is none, and the page is then drawn from their
    /// `imageId`. Since contract 23, as are the next two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_image_id: Option<ImageId>,
    /// Where their portrait comes from, when an online service has it. Omitted for
    /// one of a picture folder, and when they have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portrait_source: Option<ArtworkSource>,
    /// Where their header comes from. Omitted when they have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_source: Option<ArtworkSource>,
    /// The other names that files give them, each once. Left out when there are none.
    /// Since contract 25.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<ArtistAlias>>"))]
    pub also_tagged_as: Vec<ArtistAlias>,
    /// The library revision this was read at.
    pub library_revision: u64,
    /// The projected catalog revision this was read at.
    pub catalog_revision: u64,
}

/// A name that files give an artist, besides the one they are shown by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ArtistAlias {
    /// The artist of that name, to keep apart from this one with `curation.apply`.
    pub artist_id: ArtistId,
    /// The name.
    pub name: String,
}

/// The params of `albums.get`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AlbumGetParams {
    /// The album: a release group, which gives the release the group is
    /// set to show, or one release.
    #[serde(rename = "ref", deserialize_with = "crate::list::strict_album_ref")]
    pub album: AlbumRef,
}

/// What kind of record a release group is, as a release-type tag writes it
/// (MusicBrainz's primary type).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RecordType {
    /// An album.
    Album,
    /// An EP.
    Ep,
    /// A single.
    Single,
    /// A broadcast.
    Broadcast,
    /// Something else.
    Other,
}

/// One version of a record: a release of its group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AlbumVersion {
    /// The release, for `albums.get`.
    pub release_id: ReleaseId,
    /// Its title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The year it came out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i64>,
    /// How many tracks it has.
    pub track_count: u64,
    /// The best copy across its tracks. Omitted when none has a copy the
    /// library has read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<Quality>,
    /// Whether it is the one the group is set to show.
    pub shown: bool,
}

/// Where a cover comes from that is not of the album's own files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct CoverSource {
    /// The service that has it, by the `key` of its
    /// [`Provider`](crate::Provider).
    pub source: String,
    /// Whether it may be the cover of another edition: it was found by the album
    /// or by its names, and not by the very release.
    pub edition_unsure: bool,
    /// The line to show with it, where the service asks for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit: Option<String>,
    /// The page that this line links to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_url: Option<String>,
}

/// One disc of a release that was put together of several folders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AlbumDisc {
    /// Its number, as its tracks have it.
    pub disc: i64,
    /// What it is called, where it has a title of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// The result of `albums.get`: one release, with what an album's page
/// shows of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AlbumPage {
    /// What an Albums tile says of it. Its `ref` is what was asked for: a
    /// release asked for by an ID it was merged from is named by the one
    /// it is now. Its `year` is the year the record first came out, or for
    /// one release asked for by its own ID, the year that release did.
    #[serde(flatten)]
    pub tile: AlbumTile,
    /// The release shown: for a group, the one the group is set to show.
    pub release_id: ReleaseId,
    /// The release group it is a version of.
    pub release_group_id: ReleaseGroupId,
    /// What kind of record it is, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_type: Option<RecordType>,
    /// The shelf its artist's discography files it on.
    pub shelf: Shelf,
    /// Its tracks, in disc and track order.
    pub tracks: Vec<TrackRow>,
    /// The discs of a release that the hub put together of several folders, in order.
    /// Its files are as they were, and `curation.apply` splits it. Left out for any
    /// other release. Since contract 25.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<AlbumDisc>>"))]
    pub discs: Vec<AlbumDisc>,
    /// The other versions of the record: every other release of its group,
    /// oldest first.
    pub versions: Vec<AlbumVersion>,
    /// The colour of its cover. Omitted when it has none, or it is close to
    /// grey.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dominant_color: Option<DominantColor>,
    /// Where its cover comes from, when an online service has it. Omitted for
    /// one of its own files, and when it has none. Since contract 23.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_source: Option<CoverSource>,
    /// The library revision this was read at.
    pub library_revision: u64,
    /// The projected catalog revision this was read at.
    pub catalog_revision: u64,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Id;

    #[test]
    fn artist_page_leaves_out_what_there_is_none_of() {
        let id = |byte: u8| Id::from_bytes([byte; 16]);
        let bare = json!({
            "artistId": ArtistId::from(id(1)), "albumCount": 0, "trackCount": 0,
            "portrait": false, "libraryRevision": 9, "catalogRevision": 8,
        });
        let mut page: ArtistPage = serde_json::from_value(bare.clone()).unwrap();
        assert_eq!(serde_json::to_value(&page).unwrap(), bare);
        page.header_image_id = Some(id(2).into());
        page.header_source = Some(ArtworkSource {
            source: "wikimedia".to_owned(),
            credit: Some("Ada Quill".to_owned()),
            credit_url: None,
        });
        let wire = serde_json::to_value(&page).unwrap();
        assert_eq!(wire["headerImageId"], json!(ImageId::from(id(2))));
        let source = json!({"source": "wikimedia", "credit": "Ada Quill"});
        assert_eq!(wire["headerSource"], source);
        assert!(wire.get("portraitSource").is_none());
        assert_eq!(serde_json::from_value::<ArtistPage>(wire).unwrap(), page);
    }

    #[test]
    fn an_album_page_is_its_tile_with_its_parts() {
        let id = |byte: u8| Id::from_bytes([byte; 16]);
        let page = AlbumPage {
            tile: AlbumTile {
                play_count: None,
                album: AlbumRef::ReleaseGroup { id: id(1).into() },
                shown_release_id: Some(id(2).into()),
                title: Some("Night".to_owned()),
                artist_credit: None,
                year: Some(1997),
                track_count: 0,
                duration_ms: 0,
                version_count: 2,
                image_id: None,
                quality: None,
            },
            release_id: id(2).into(),
            release_group_id: id(1).into(),
            record_type: None,
            shelf: Shelf::Albums,
            tracks: Vec::new(),
            discs: Vec::new(),
            versions: vec![AlbumVersion {
                release_id: id(3).into(),
                title: Some("Night (Remastered)".to_owned()),
                year: Some(2011),
                track_count: 12,
                quality: None,
                shown: false,
            }],
            dominant_color: Some(DominantColor {
                hue: 212,
                saturation: 40,
            }),
            cover_source: Some(CoverSource {
                source: "coverartarchive".to_owned(),
                edition_unsure: true,
                credit: None,
                credit_url: None,
            }),
            library_revision: 9,
            catalog_revision: 8,
        };
        let wire = serde_json::to_value(&page).unwrap();
        assert_eq!(
            wire["ref"],
            json!({ "type": "release_group", "id": ReleaseGroupId::from(id(1)) })
        );
        assert_eq!(wire["releaseId"], json!(ReleaseId::from(id(2))));
        assert_eq!(wire["shownReleaseId"], wire["releaseId"]);
        assert!(wire.get("recordType").is_none());
        assert_eq!(wire["shelf"], "albums");
        assert_eq!(
            wire["coverSource"],
            json!({ "source": "coverartarchive", "editionUnsure": true })
        );
        assert_eq!(wire["libraryRevision"], 9);
        assert_eq!(wire["catalogRevision"], 8);
        assert_eq!(
            wire["dominantColor"],
            json!({ "hue": 212, "saturation": 40 })
        );
        assert_eq!(wire["versions"][0]["shown"], false);
        assert_eq!(serde_json::from_value::<AlbumPage>(wire).unwrap(), page);
        let params: AlbumGetParams = serde_json::from_value(
            json!({ "ref": { "type": "release", "id": ReleaseId::from(id(4)) } }),
        )
        .unwrap();
        assert_eq!(params.album, AlbumRef::Release { id: id(4).into() });
    }
}
