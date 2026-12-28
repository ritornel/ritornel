//! The pages about one thing: an album with its parts, and an artist's
//! row with their pictures. Their lists (an artist's records and songs) are stateless list
//! queries like any other; these are the reads that are one entity each.

use ritornel_contract::{
    AlbumDisc, AlbumPage, AlbumRef, AlbumVersion, ArtistAlias, ArtistPage, ArtworkSource,
    CoverSource, Id,
};
use ritornel_domain::artwork::ArtworkRole;
use ritornel_store::fetched_cover_first;
use rusqlite::{Connection, OptionalExtension};

use super::{discography, for_each_in, rows};
use crate::Error;
use crate::artwork_store::OWN;
use crate::curation_store::files_of;
use crate::reconciliation::set_in_force;

fn revisions(connection: &Connection) -> Result<(u64, u64), Error> {
    ritornel_store::list_catalog_revisions(connection)
}

/// The page of the artist with this public ID, followed to the one they were
/// merged into, without its colour.
pub(super) fn artist(connection: &Connection, artist: Id) -> Result<Option<ArtistPage>, Error> {
    let Some(key) = super::canonical_id(connection, "artist", artist)? else {
        return Ok(None);
    };
    let Some(row) = rows::artists(connection, &[key])?.pop().flatten() else {
        return Ok(None);
    };
    let header = fetched(connection, ArtworkRole::Header, key)?;
    let (header_image_id, header_source) = header.unzip();
    let (_, portrait_source) = fetched(connection, ArtworkRole::Portrait, key)?.unzip();
    let (library_revision, catalog_revision) = revisions(connection)?;
    Ok(Some(ArtistPage {
        artist: row,
        dominant_color: None,
        header_image_id: header_image_id.map(Into::into),
        portrait_source,
        header_source,
        also_tagged_as: aliases(connection, key)?,
        library_revision,
        catalog_revision,
    }))
}

/// The other names that lead to an artist, each once, in the order of the alphabet.
fn aliases(connection: &Connection, artist: i64) -> Result<Vec<ArtistAlias>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT min(a.id), a.public_uuid, a.display_name AS name
         FROM entity_successor s JOIN artist a ON a.id = s.entity_id
         JOIN artist now ON now.id = s.successor_id
         WHERE s.successor_id = ?1 AND s.kind = 'artist'
           AND a.display_name IS NOT NULL AND a.display_name IS NOT now.display_name
         GROUP BY a.display_name ORDER BY a.display_name",
    )?;
    let found = statement.query_map([artist], |row| {
        Ok(ArtistAlias {
            artist_id: Id::from_bytes(row.get("public_uuid")?).into(),
            name: row.get("name")?,
        })
    })?;
    Ok(found.collect::<Result<_, _>>()?)
}

/// The discs of a joined multi-disc release, while a disc set is why it is one.
fn discs(connection: &Connection, release: i64) -> Result<Vec<AlbumDisc>, Error> {
    let files = files_of(connection, release)?.into_iter().collect();
    let set = set_in_force(connection, &files)?;
    let discs = set.into_iter().flat_map(|set| set.discs);
    Ok(discs
        .filter(|disc| disc.items.iter().any(|item| files.contains(item)))
        .map(|disc| AlbumDisc {
            disc: disc.disc,
            title: disc.title,
        })
        .collect())
}

/// The downloaded picture that shows for an artist in this role, and where it comes
/// from.
fn fetched(
    connection: &Connection,
    role: ArtworkRole,
    artist: i64,
) -> Result<Option<(Id, ArtworkSource)>, Error> {
    let fetched = connection
        .prepare_cached(concat!(
            "SELECT p.public_uuid, ad.source, ad.credit_line, ad.credit_url
             FROM artwork_display ad JOIN image p ON p.id = ad.image_id
             WHERE ad.subject_kind = ?1 AND ad.entity_id = ?2
               AND (ad.override_own = 1 OR ?1 <> 'artist_portrait' OR ",
            ritornel_store::folder_portrait!("?2"),
            " IS NULL)"
        ))?
        .query_row((role.name(), artist), |row| {
            let source = ArtworkSource {
                source: row.get("source")?,
                credit: row.get("credit_line")?,
                credit_url: row.get("credit_url")?,
            };
            Ok((Id::from_bytes(row.get("public_uuid")?), source))
        })
        .optional()?;
    Ok(fetched)
}

/// What a release group is, as an album's page needs it.
struct Group {
    public_id: Id,
    primary: Option<String>,
    marks: Option<String>,
}

fn group(connection: &Connection, key: i64) -> Result<Option<Group>, Error> {
    Ok(connection
        .query_row(
            "SELECT public_uuid, display_primary_type, display_secondary_types_json
             FROM release_group WHERE id = ?1",
            [key],
            |row| {
                Ok(Group {
                    primary: row.get(1)?,
                    marks: row.get(2)?,
                    public_id: Id::from_bytes(row.get(0)?),
                })
            },
        )
        .optional()?)
}

/// A live version with its public metadata and whether the group tile shows it.
type Version = (i64, Id, Option<String>, Option<i64>, bool);

/// The live releases of a group, oldest first: by year, those with none
/// last, then by when they came into the catalogue.
fn versions(connection: &Connection, group: i64) -> Result<Vec<Version>, Error> {
    let mut statement = connection.prepare(
        "SELECT id, public_uuid, display_title, display_year, listed = 1 AND tile_key = ?1
         FROM release
         WHERE release_group_id = ?1 AND tile_key IS NOT NULL
         ORDER BY display_year IS NULL, display_year, id",
    )?;
    let mut found = Vec::new();
    let mut rows = statement.query([group])?;
    while let Some(row) = rows.next()? {
        found.push((
            row.get(0)?,
            Id::from_bytes(row.get(1)?),
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
        ));
    }
    Ok(found)
}

/// The rows of an album's group and of the release that is shown of it, if the
/// library has it. A release that has nothing left in it is not there.
pub(crate) fn group_and_release(
    connection: &Connection,
    album: AlbumRef,
) -> Result<Option<(i64, i64)>, Error> {
    let found = match album {
        AlbumRef::ReleaseGroup { id } => {
            let Some(key) = super::canonical_id(connection, "release_group", id.into())? else {
                return Ok(None);
            };
            let Some(&shown) = super::listed_releases(connection, &[key])?.get(&key) else {
                return Ok(None);
            };
            (key, shown)
        }
        AlbumRef::Release { id } => {
            // An old ID still resolves, to the release it was merged into.
            let found: Option<(i64, i64)> = connection
                .query_row(
                    "SELECT c.id, c.release_group_id FROM release r
                     LEFT JOIN entity_successor s ON s.entity_id = r.id
                     JOIN release c ON c.id = coalesce(s.successor_id, r.id)
                     WHERE r.public_uuid = ?1 AND c.tile_key IS NOT NULL",
                    [id.as_bytes()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((release, group)) = found else {
                return Ok(None);
            };
            (group, release)
        }
    };
    Ok(Some(found))
}

/// The tracks of the release of this row, in disc and track order, each with
/// its ID and its title. One without a number comes after those with one.
pub(crate) fn tracks_of(
    connection: &Connection,
    release: i64,
) -> Result<Vec<(i64, Id, Option<String>)>, Error> {
    let tracks = connection
        .prepare_cached(
            "SELECT id, public_uuid, display_title FROM track
             WHERE release_id = ?1 AND filed_title IS NOT NULL
             ORDER BY display_disc_number IS NULL, display_disc_number,
                      display_track_number IS NULL, display_track_number, id",
        )?
        .query_map([release], |row| {
            Ok((row.get(0)?, Id::from_bytes(row.get(1)?), row.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(tracks)
}

/// Where the cover of the release of this row comes from, when one that was downloaded
/// shows and not that of its own files.
fn cover_source(connection: &Connection, release: i64) -> Result<Option<CoverSource>, Error> {
    let source = connection
        .prepare_cached(concat!(
            "SELECT ad.source, ad.edition_unsure, ad.credit_line, ad.credit_url
             FROM artwork_display ad JOIN release r ON r.id = ad.entity_id
             WHERE ad.subject_kind = 'album_cover' AND ad.entity_id = ?1
               AND ad.image_id IS NOT NULL AND ad.source <> ?2
               AND (r.display_image_id IS NULL OR ",
            fetched_cover_first!("r", "ad"),
            ")"
        ))?
        .query_row((release, OWN), |row| {
            Ok(CoverSource {
                source: row.get("source")?,
                edition_unsure: row.get("edition_unsure")?,
                credit: row.get("credit_line")?,
                credit_url: row.get("credit_url")?,
            })
        })
        .optional()?;
    Ok(source)
}

/// One album's page: the release `album` names, or the one its group is set
/// to show, with its tracks and the group's other versions. `None` if the
/// library has no such record, or no live release of it.
pub(super) fn album(connection: &Connection, album: AlbumRef) -> Result<Option<AlbumPage>, Error> {
    let Some((group_key, release_key)) = group_and_release(connection, album)? else {
        return Ok(None);
    };
    let Some(group) = group(connection, group_key)? else {
        return Ok(None);
    };
    // The tile, as the Albums list would draw it.
    let tile_key = match album {
        AlbumRef::ReleaseGroup { .. } => group_key,
        AlbumRef::Release { .. } => -release_key,
    };
    let Some(mut tile) = rows::albums(connection, &[tile_key])?.pop().flatten() else {
        return Ok(None);
    };
    // A release asked for by an ID it was merged from is named by the one
    // it is now.
    let release_id: Id = connection.query_row(
        "SELECT public_uuid FROM release WHERE id = ?1",
        [release_key],
        |row| Ok(Id::from_bytes(row.get(0)?)),
    )?;
    if let AlbumRef::Release { .. } = album {
        tile.album = AlbumRef::Release {
            id: release_id.into(),
        };
    }

    // Its tracks, in disc and track order; a track with no number after
    // those with one.
    let keys: Vec<i64> = tracks_of(connection, release_key)?
        .into_iter()
        .map(|(key, ..)| key)
        .collect();
    let tracks = rows::songs(connection, &keys)?
        .into_iter()
        .flatten()
        .collect();

    // The other versions, each with how many tracks and its best copy.
    let live = versions(connection, group_key)?;
    let others: Vec<i64> = live
        .iter()
        .map(|(key, ..)| *key)
        .filter(|key| *key != release_key)
        .collect();
    let counts = rows::track_counts(connection, &others)?;
    let mut release_of = std::collections::HashMap::new();
    for_each_in(
        connection,
        "SELECT id, release_id FROM track
         WHERE release_id IN ({}) AND filed_title IS NOT NULL",
        &others,
        |row| {
            release_of.insert(row.get::<_, i64>(0)?, row.get::<_, i64>(1)?);
            Ok(())
        },
    )?;
    let qualities = rows::qualities(connection, &release_of)?;
    let versions = live
        .into_iter()
        .filter(|(key, ..)| *key != release_key)
        .map(|(key, id, title, year, shown)| AlbumVersion {
            release_id: id.into(),
            title,
            year,
            track_count: counts.get(&key).map_or(0, |(count, _)| *count),
            quality: qualities.get(&key).cloned(),
            shown,
        })
        .collect();

    let record_type = discography::record_type(group.primary.as_deref());
    let marks = discography::marks(group.marks.as_deref());
    let (library_revision, catalog_revision) = revisions(connection)?;
    Ok(Some(AlbumPage {
        tile,
        release_id: release_id.into(),
        release_group_id: group.public_id.into(),
        record_type,
        shelf: discography::shelf(record_type, &marks, true),
        tracks,
        discs: discs(connection, release_key)?,
        versions,
        dominant_color: None,
        cover_source: cover_source(connection, release_key)?,
        library_revision,
        catalog_revision,
    }))
}
