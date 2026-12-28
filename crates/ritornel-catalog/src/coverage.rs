//! What the coverage of the library counts: its releases and its artists, whether
//! anything is looked for of them or not. See "Coverage" in docs/internals/contract.md.

use std::collections::{BTreeMap, BTreeSet};

use ritornel_contract::{AlbumRef, IdentificationOutcome, LibrarySubject};
use ritornel_domain::identify::Identifier;
use rusqlite::Connection;

use crate::credit_store::matches;
use crate::identification_store::outcomes;
use crate::list::canonical_id;
use crate::list::pages::group_and_release;
use crate::resolver_task::rows;
use crate::{Catalog, Error, Id};

/// What of the library is meant. Everything is where there is no scope.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Scope {
    releases: BTreeSet<i64>,
    artists: BTreeSet<i64>,
}

/// Which picture shows for a release or an artist before anybody is asked for one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnPicture {
    /// None.
    None,
    /// One of the listener's files.
    Local,
    /// The listener said what is to show, which may be nothing.
    Chosen,
}

/// A release that is on the wall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoveredRelease {
    /// Its row, which is its age: the release that came last has the highest.
    pub row: i64,
    /// It.
    pub id: Id,
    /// Its title.
    pub title: String,
    /// Who it is by.
    pub artist: String,
    /// What was found out about which album it is.
    pub outcome: IdentificationOutcome,
    /// What it is matched to at a service.
    pub matched: Option<Identifier>,
    /// Its cover.
    pub cover: OwnPicture,
}

/// An artist that is on the wall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoveredArtist {
    /// Their row, as of a release.
    pub row: i64,
    /// They.
    pub id: Id,
    /// Their name.
    pub name: String,
    /// Their portrait.
    pub portrait: OwnPicture,
    /// The wide picture of them.
    pub header: OwnPicture,
}

/// All that coverage counts, what came last first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Covered {
    /// The releases.
    pub releases: Vec<CoveredRelease>,
    /// The artists.
    pub artists: Vec<CoveredArtist>,
}

fn own_picture(is_chosen: bool, is_local: bool) -> OwnPicture {
    match (is_chosen, is_local) {
        (true, _) => OwnPicture::Chosen,
        (false, true) => OwnPicture::Local,
        (false, false) => OwnPicture::None,
    }
}

fn keys(connection: &Connection, sql: &str, of: i64) -> Result<BTreeSet<i64>, Error> {
    let mut found = connection.prepare_cached(sql)?;
    let found = found.query_map([of], |row| row.get(0))?;
    Ok(found.collect::<Result<_, _>>()?)
}

/// The releases that are shown of a group, and the artists that a release is by.
const RELEASES_OF_GROUP: &str = "SELECT id FROM release
     WHERE release_group_id = ?1 AND tile_key IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = release.id)";
const ARTISTS_OF_RELEASE: &str = "SELECT coalesce(s.successor_id, n.artist_id)
     FROM release r JOIN artist_credit_name n ON n.artist_credit_id = r.display_artist_credit_id
     LEFT JOIN entity_successor s ON s.entity_id = n.artist_id
     WHERE r.id = ?1";
const RELEASES_OF_ARTIST: &str = "SELECT r.id
     FROM release r JOIN artist_credit_name n ON n.artist_credit_id = r.display_artist_credit_id
     LEFT JOIN entity_successor s ON s.entity_id = n.artist_id
     WHERE coalesce(s.successor_id, n.artist_id) = ?1 AND r.tile_key IS NOT NULL";

/// What a subject stands for, or `None` when the library has no such thing any more.
fn scope(connection: &Connection, subject: LibrarySubject) -> Result<Option<Scope>, Error> {
    let releases = match subject {
        LibrarySubject::Artist { id } => {
            let Some(artist) = canonical_id(connection, "artist", id.into())? else {
                return Ok(None);
            };
            return Ok(Some(Scope {
                releases: keys(connection, RELEASES_OF_ARTIST, artist)?,
                artists: [artist].into(),
            }));
        }
        LibrarySubject::Album { id } => {
            let Some(group) = canonical_id(connection, "release_group", id.into())? else {
                return Ok(None);
            };
            keys(connection, RELEASES_OF_GROUP, group)?
        }
        LibrarySubject::Release { id } => {
            let found = group_and_release(connection, AlbumRef::Release { id })?;
            found.map(|(_, release)| release).into_iter().collect()
        }
    };
    let mut artists = BTreeSet::new();
    for release in &releases {
        artists.append(&mut keys(connection, ARTISTS_OF_RELEASE, *release)?);
    }
    let scope = Scope { releases, artists };
    Ok((!scope.releases.is_empty()).then_some(scope))
}

fn releases(connection: &Connection) -> Result<Vec<CoveredRelease>, Error> {
    let mut outcomes: BTreeMap<i64, IdentificationOutcome> = outcomes(connection)?;
    let mut matches = matches(connection)?;
    let releases = rows(
        connection,
        "SELECT r.id, r.public_uuid, coalesce(r.display_title, '') AS title,
                coalesce(c.display_text, '') AS artist, r.display_image_id IS NOT NULL AS is_local,
                coalesce(d.override_own, 0) AS is_chosen
         FROM release r LEFT JOIN artist_credit c ON c.id = r.display_artist_credit_id
         LEFT JOIN artwork_display d ON d.subject_kind = 'album_cover' AND d.entity_id = r.id
         WHERE r.tile_key IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
         ORDER BY r.id DESC",
        |row| {
            Ok(CoveredRelease {
                row: row.get("id")?,
                id: Id::from_bytes(row.get("public_uuid")?),
                title: row.get("title")?,
                artist: row.get("artist")?,
                outcome: IdentificationOutcome::Pending,
                matched: None,
                cover: own_picture(row.get("is_chosen")?, row.get("is_local")?),
            })
        },
    )?;
    let releases = releases.into_iter().map(|release| CoveredRelease {
        outcome: outcomes.remove(&release.row).unwrap_or(release.outcome),
        matched: matches.remove(&release.row).and_then(|of| of.to().cloned()),
        ..release
    });
    Ok(releases.collect())
}

fn artists(connection: &Connection) -> Result<Vec<CoveredArtist>, Error> {
    rows(
        connection,
        "SELECT a.id, a.public_uuid, a.display_name AS name,
                EXISTS (SELECT 1 FROM artist_image i
                        WHERE i.artist_id = a.id AND i.kind = 'portrait') AS is_local,
                coalesce(p.override_own, 0) AS chose_portrait,
                coalesce(h.override_own, 0) AS chose_header
         FROM artist a
         LEFT JOIN artwork_display p ON p.subject_kind = 'artist_portrait' AND p.entity_id = a.id
         LEFT JOIN artwork_display h ON h.subject_kind = 'artist_header' AND h.entity_id = a.id
         WHERE a.listed = 1
         ORDER BY a.id DESC",
        |row| {
            Ok(CoveredArtist {
                row: row.get("id")?,
                id: Id::from_bytes(row.get("public_uuid")?),
                name: row.get("name")?,
                portrait: own_picture(row.get("chose_portrait")?, row.get("is_local")?),
                header: own_picture(row.get("chose_header")?, false),
            })
        },
    )
}

impl Catalog {
    /// The releases and artists of a scope, or of the whole library. `None` when there is
    /// no such scope.
    pub fn covered(&self, of: Option<LibrarySubject>) -> Result<Option<Covered>, Error> {
        self.read_snapshot(|connection| {
            let within = match of.map(|of| scope(connection, of)).transpose()? {
                None => None,
                Some(None) => return Ok(None),
                Some(within) => within,
            };
            let mut covered = Covered {
                releases: releases(connection)?,
                artists: artists(connection)?,
            };
            if let Some(within) = within {
                let Scope { releases, artists } = within;
                covered.releases.retain(|of| releases.contains(&of.row));
                covered.artists.retain(|of| artists.contains(&of.row));
            }
            Ok(Some(covered))
        })
    }

    /// The releases that a subject stands for, by their public IDs: those of an album, or
    /// that an artist is credited on.
    pub fn releases_of(&self, subject: LibrarySubject) -> Result<Vec<Id>, Error> {
        self.read_snapshot(|connection| {
            let within = scope(connection, subject)?.unwrap_or_default();
            let ids = within.releases.into_iter();
            ids.map(|id| crate::identification::public_id(connection, id))
                .collect()
        })
    }

    /// What these releases are matched to at a service.
    pub fn matches_of(&self, releases: &BTreeSet<Id>) -> Result<BTreeSet<Identifier>, Error> {
        if releases.is_empty() {
            return Ok(BTreeSet::new());
        }
        self.read_snapshot(|connection| {
            let mut matches = matches(connection)?;
            let mut to = BTreeSet::new();
            for release in releases {
                if let Some(row) = canonical_id(connection, "release", *release)? {
                    to.extend(matches.remove(&row).and_then(|of| of.to().cloned()));
                }
            }
            Ok(to)
        })
    }
}
