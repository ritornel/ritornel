//! Catalog stateless lists, locating, and link totals. See "Large lists" in
//! docs/internals/contract.md.
//!
//! [`Catalog::list_artists`], [`Catalog::list_albums`], and [`Catalog::list_tracks`]
//! resolve a query inside one short read snapshot, slice `[offset, offset + limit)`,
//! read the rows in the same snapshot transaction, and stamp `catalogRevision`
//! from `max(projected_catalog_revision, reachability_revision)`.
//!
//! The order is worked out here and not in SQL, because it is the order a
//! person files things in (`fold`), which SQLite's collations do not know:
//! a leading article set aside, accents and case ignored, names that start
//! with no letter after Z.

pub(crate) use ritornel_store::{REACHED_RELEASE_R, reached, reached_release};

mod discography;
#[cfg(feature = "test-helpers")]
pub mod fold;
#[cfg(not(feature = "test-helpers"))]
pub(crate) mod fold;
mod narrow;
mod open;
#[cfg(feature = "test-helpers")]
pub use open::by_name_for_tests;
mod pages;
mod rows;
mod search;
mod totals;

use std::fmt;

use ritornel_contract::{
    AlbumLocateTarget, AlbumPage, AlbumRef, AlbumTile, AlbumsLocateParams, ArtistLocateTarget,
    ArtistRow, ArtistsLocateParams, Filter, Id, LinkTotalsSince, LinkTotalsSinceParams, ListKind,
    ListParams, Located, Page, Query, QueryCollection, Section, SongRow, SortKey, TrackId,
    TrackLocateTarget, TracksLocateParams,
};
use rusqlite::{Connection, OptionalExtension};

use crate::{Catalog, Error};

/// The most rows one `{artists,albums,tracks}.list` page returns.
pub const MAX_PAGE_ROWS: u64 = 500;
/// The default page size when `limit` is omitted.
const DEFAULT_PAGE_ROWS: u64 = 100;

/// Internal resolved query result within one read snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Resolved {
    pub(super) kind: ListKind,
    pub(super) sort: SortKey,
    pub(super) catalog_revision: u64,
    pub(super) library_revision: u64,
    pub(super) ids: Vec<i64>,
    pub(super) sections: Vec<Section>,
}

/// Why a list or locate query could not be fulfilled.
#[derive(Debug)]
pub enum ListError {
    /// The query is wrong for the list: an order or a predicate it does not
    /// take.
    Invalid(String),
    /// A requested page limit exceeds `MAX_PAGE_ROWS`.
    PageTooLarge,
    /// A requested start track or entity was not found in the resolved list.
    NotFound(String),
    /// The query is written in a version of the filter language this
    /// server does not read.
    Unsupported(String),
    /// Reading the library failed.
    Engine(Error),
}

impl fmt::Display for ListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) | Self::NotFound(why) | Self::Unsupported(why) => f.write_str(why),
            Self::PageTooLarge => write!(f, "a page is at most {MAX_PAGE_ROWS} rows"),
            Self::Engine(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ListError {}

impl From<Error> for ListError {
    fn from(error: Error) -> Self {
        Self::Engine(error)
    }
}

impl From<rusqlite::Error> for ListError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Engine(Error::Sqlite(error))
    }
}

fn page_bounds(params: &ListParams) -> Result<(usize, usize), ListError> {
    let limit = params.limit.unwrap_or(DEFAULT_PAGE_ROWS);
    if limit > MAX_PAGE_ROWS {
        return Err(ListError::PageTooLarge);
    }
    let offset = usize::try_from(params.offset).unwrap_or(usize::MAX);
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    Ok((offset, limit))
}

fn position_of(
    connection: &Connection,
    kind: ListKind,
    id: Id,
    album_kind: Option<open::AlbumKind>,
    resolved: &Resolved,
) -> Result<Option<u64>, Error> {
    let key = open::key_of(connection, kind, id, album_kind)?;
    Ok(key
        .and_then(|key| resolved.ids.iter().position(|entry| *entry == key))
        .map(|pos| pos as u64))
}

impl Catalog {
    fn list_page<T>(
        &self,
        kind: ListKind,
        params: &ListParams,
        read_rows: impl FnOnce(&Connection, &[i64]) -> Result<Vec<Option<T>>, Error> + Send,
    ) -> Result<Page<T>, ListError> {
        let plan = open::Plan::from_parts(
            kind,
            params.text.as_deref(),
            params.filter.as_ref(),
            params.sort,
        )?;
        let (offset, limit) = page_bounds(params)?;
        let include_sections = params.include_sections.unwrap_or(false);
        let now_ms = params.as_of_ms.unwrap_or_else(|| self.now_ms());
        self.read_snapshot(move |connection| {
            let resolved = open::resolve(connection, &plan, now_ms)?;
            let total = resolved.ids.len() as u64;
            let start = offset.min(resolved.ids.len());
            let end = start.saturating_add(limit).min(resolved.ids.len());
            let slice = resolved.ids.get(start..end).unwrap_or_default();
            let items = if slice.is_empty() {
                Vec::new()
            } else {
                read_rows(connection, slice)?
                    .into_iter()
                    .flatten()
                    .collect()
            };
            Ok(Page {
                items,
                total,
                offset: start as u64,
                catalog_revision: resolved.catalog_revision,
                library_revision: resolved.library_revision,
                sections: include_sections.then_some(resolved.sections),
            })
        })
        .map_err(ListError::Engine)
    }

    /// Reads one stateless page of artists matching `params`.
    pub fn list_artists(&self, params: &ListParams) -> Result<Page<ArtistRow>, ListError> {
        self.list_page(ListKind::Artists, params, rows::artists)
    }

    /// Reads one stateless page of albums matching `params`.
    pub fn list_albums(&self, params: &ListParams) -> Result<Page<AlbumTile>, ListError> {
        self.list_page(ListKind::Albums, params, rows::albums)
    }

    /// Reads one stateless page of track appearances matching `params`.
    pub fn list_tracks(&self, params: &ListParams) -> Result<Page<SongRow>, ListError> {
        self.list_page(ListKind::Songs, params, rows::songs)
    }

    fn locate_in(
        &self,
        kind: ListKind,
        text: Option<&str>,
        filter: Option<&Filter>,
        sort: Option<SortKey>,
        as_of_ms: Option<i64>,
        find_index: impl FnOnce(&Connection, &open::Plan, &Resolved) -> Result<Option<u64>, Error>
        + Send,
    ) -> Result<Located, ListError> {
        let plan = open::Plan::from_parts(kind, text, filter, sort)?;
        let now_ms = as_of_ms.unwrap_or_else(|| self.now_ms());
        self.read_snapshot(move |connection| {
            let resolved = open::resolve(connection, &plan, now_ms)?;
            let total = resolved.ids.len() as u64;
            let index = find_index(connection, &plan, &resolved)?;
            Ok(Located {
                index,
                total,
                catalog_revision: resolved.catalog_revision,
                library_revision: resolved.library_revision,
            })
        })
        .map_err(ListError::Engine)
    }

    /// Locates an artist by ID or prefix within the resolved `artists.list` order.
    pub fn locate_artist(&self, params: &ArtistsLocateParams) -> Result<Located, ListError> {
        let target = params.target.clone();
        self.locate_in(
            ListKind::Artists,
            params.text.as_deref(),
            params.filter.as_ref(),
            params.sort,
            params.as_of_ms,
            move |connection, _, resolved| match target {
                ArtistLocateTarget::Artist { artist_id } => position_of(
                    connection,
                    ListKind::Artists,
                    artist_id.into(),
                    None,
                    resolved,
                ),
                ArtistLocateTarget::Prefix { text } => {
                    open::locate_prefix(connection, resolved, &text)
                }
            },
        )
    }

    /// Locates an album by `AlbumRef` or prefix within the resolved `albums.list` order.
    pub fn locate_album(&self, params: &AlbumsLocateParams) -> Result<Located, ListError> {
        let target = params.target.clone();
        self.locate_in(
            ListKind::Albums,
            params.text.as_deref(),
            params.filter.as_ref(),
            params.sort,
            params.as_of_ms,
            move |connection, _, resolved| match target {
                AlbumLocateTarget::Album { album } => {
                    let kind = match album {
                        AlbumRef::ReleaseGroup { .. } => Some(open::AlbumKind::Group),
                        AlbumRef::Release { .. } => Some(open::AlbumKind::Release),
                    };
                    position_of(connection, ListKind::Albums, album.id(), kind, resolved)
                }
                AlbumLocateTarget::Prefix { text } => {
                    open::locate_prefix(connection, resolved, &text)
                }
            },
        )
    }

    /// Locates a track by ID or prefix within the resolved `tracks.list` order.
    pub fn locate_track(&self, params: &TracksLocateParams) -> Result<Located, ListError> {
        let target = params.target.clone();
        self.locate_in(
            ListKind::Songs,
            params.text.as_deref(),
            params.filter.as_ref(),
            params.sort,
            params.as_of_ms,
            move |connection, _, resolved| match target {
                TrackLocateTarget::Track { track_id } => {
                    position_of(connection, ListKind::Songs, track_id.into(), None, resolved)
                }
                TrackLocateTarget::Prefix { text } => {
                    open::locate_prefix(connection, resolved, &text)
                }
            },
        )
    }

    /// Resolves a playback query into ordered public track IDs and optional
    /// start index for `start_track_id`.
    pub fn resolve_playback_query(
        &self,
        collection: QueryCollection,
        sort: Option<SortKey>,
        filter: Option<&Filter>,
        text: Option<&str>,
        start_track_id: Option<TrackId>,
    ) -> Result<(Vec<Id>, Option<usize>), ListError> {
        let QueryCollection::Tracks = collection;
        let plan = open::Plan::from_parts(ListKind::Songs, text, filter, sort)?;
        let now_ms = self.now_ms();
        let outcome = self
            .read_snapshot(move |connection| {
                let resolved = open::resolve(connection, &plan, now_ms)?;
                let start_key = match start_track_id {
                    Some(track_id) => {
                        open::key_of(connection, ListKind::Songs, track_id.into(), None)?
                    }
                    None => None,
                };
                let start = match (start_track_id, start_key) {
                    (Some(_), None) => return Ok(Err("that song is gone".to_owned())),
                    (Some(_), Some(key)) => {
                        let Some(pos) = resolved.ids.iter().position(|id| *id == key) else {
                            return Ok(Err("that song is not in the query".to_owned()));
                        };
                        Some(pos)
                    }
                    (None, _) => None,
                };
                let public_ids = song_public_ids(connection, &resolved.ids)?;
                let mut tracks = Vec::with_capacity(public_ids.len());
                let mut adjusted_start = None;
                for (idx, maybe_id) in public_ids.into_iter().enumerate() {
                    if start == Some(idx) {
                        adjusted_start = Some(tracks.len());
                    }
                    if let Some(id) = maybe_id {
                        tracks.push(id);
                    }
                }
                if start.is_some() && adjusted_start.is_none() {
                    return Ok(Err("that song is gone".to_owned()));
                }
                Ok(Ok((tracks, adjusted_start)))
            })
            .map_err(ListError::Engine)?;
        outcome.map_err(ListError::NotFound)
    }

    /// Reads one chunk of recording and album totals updated after
    /// `params.since_revision`.
    pub fn totals_since_page(
        &self,
        params: &LinkTotalsSinceParams,
    ) -> Result<LinkTotalsSince, Error> {
        let params = params.clone();
        self.read_snapshot(move |connection| totals::read(connection, &params))
    }

    /// Reads recording and album totals updated after `since_revision`.
    pub fn totals_since(&self, since_revision: u64) -> Result<LinkTotalsSince, Error> {
        self.totals_since_page(&LinkTotalsSinceParams {
            since_revision,
            cursor: None,
            limit: None,
        })
    }

    /// Validates that `query` is well-formed for `kind`.
    pub fn validate_query(&self, kind: ListKind, query: &Query) -> Result<(), ListError> {
        open::Plan::of(kind, query).map(|_| ())
    }

    fn now_ms(&self) -> i64 {
        self.clock().now_ms()
    }

    /// An album's page: the release `album` names, or the one its group is
    /// set to show, with its tracks in disc and track order and the other
    /// versions of its group. `None` if the library has no such record.
    /// Its colour is the cover cache's to say, and is left `None`.
    pub fn album_page(&self, album: AlbumRef) -> Result<Option<AlbumPage>, Error> {
        self.read_snapshot(move |connection| pages::album(connection, album))
    }

    /// The artist with this ID, as the Artists list has them, with the
    /// library and projected catalog revisions they were read at. `None` if
    /// the library has no such artist.
    pub fn artist_row(&self, artist: Id) -> Result<Option<(ArtistRow, u64, u64)>, Error> {
        self.read_snapshot(move |connection| pages::artist(connection, artist))
    }
}

/// Reads public UUIDs for track keys in order within an active snapshot.
fn song_public_ids(connection: &Connection, keys: &[i64]) -> Result<Vec<Option<Id>>, Error> {
    let mut found: std::collections::HashMap<i64, Option<Id>> =
        keys.iter().map(|&key| (key, None)).collect();
    let mut each = |row: &rusqlite::Row<'_>| {
        if let Some(song) = found.get_mut(&row.get::<_, i64>(0)?) {
            *song = Some(Id::from_bytes(row.get(1)?));
        }
        Ok(())
    };
    if keys.len() > 4 * CHUNK {
        let mut statement = connection.prepare(concat!(
            "SELECT id, public_id FROM track
             WHERE NOT EXISTS (
               SELECT 1 FROM entity_successor WHERE entity_id = track.id
             ) AND ",
            reached!("track")
        ))?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            each(row)?;
        }
    } else {
        for_each_in(
            connection,
            concat!(
                "SELECT id, public_id FROM track
                 WHERE id IN ({})
                   AND NOT EXISTS (
                     SELECT 1 FROM entity_successor WHERE entity_id = track.id
                   ) AND ",
                reached!("track")
            ),
            keys,
            each,
        )?;
    }
    Ok(keys
        .iter()
        .map(|key| found.get(key).copied().flatten())
        .collect())
}

/// A row of a list as the tracks it stands for: each an appearance and its
/// release.
pub type RowTracks = Vec<(i64, Option<i64>)>;

/// The first `limit` rows of a query on a list of albums or songs, each as its
/// tracks: a song, or the tracks of the release an album's tile shows, in
/// disc and track order. `connection` is already in a read transaction.
pub fn row_tracks(
    connection: &Connection,
    kind: ListKind,
    query: &Query,
    limit: Option<usize>,
    now_ms: i64,
) -> Result<Vec<RowTracks>, ListError> {
    let plan = open::Plan::of(kind, query)?;
    let mut ids = open::resolve(connection, &plan, now_ms)?.ids;
    ids.truncate(limit.unwrap_or(usize::MAX));
    let mut statement = connection.prepare(concat!(
        "SELECT ta.id,
                CASE WHEN ta.release_id IS NOT NULL
                     THEN coalesce(srel.successor_id, ta.release_id) END
         FROM track ta
         LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
         WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id) AND ",
        reached!("ta"),
        " ORDER BY ta.display_disc_number IS NULL, ta.display_disc_number,
                   ta.display_track_number IS NULL, ta.display_track_number, ta.id"
    ))?;
    let tracks: RowTracks = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    match kind {
        ListKind::Artists => Err(ListError::Invalid(
            "a device's source is a list of albums or of songs".to_owned(),
        )),
        ListKind::Songs => {
            let releases: std::collections::HashMap<i64, Option<i64>> =
                tracks.into_iter().collect();
            Ok(ids
                .into_iter()
                .map(|id| vec![(id, releases.get(&id).copied().flatten())])
                .collect())
        }
        ListKind::Albums => {
            let mut on: std::collections::HashMap<i64, RowTracks> =
                std::collections::HashMap::new();
            for (track, release) in tracks {
                if let Some(release) = release {
                    on.entry(release).or_default().push((track, Some(release)));
                }
            }
            let releases = open::releases(connection, None)?;
            let shown: std::collections::HashMap<i64, i64> = open::tiles(&releases)
                .into_iter()
                .filter_map(|tile| Some((tile.key, releases.get(tile.shown)?.id)))
                .collect();
            Ok(ids
                .into_iter()
                .map(|key| {
                    shown
                        .get(&key)
                        .and_then(|release| on.get(release))
                        .cloned()
                        .unwrap_or_default()
                })
                .collect())
        }
    }
}

/// The Albums tiles of these release groups, in the same order, read on a
/// connection already in a read transaction.
pub fn album_tiles(
    connection: &Connection,
    groups: &[i64],
) -> Result<Vec<Option<AlbumTile>>, Error> {
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    rows::albums(connection, groups)
}

/// Canonical entity key for a catalog table row by public ID, following
/// `entity_successor` when present.
pub(super) fn canonical_id(
    connection: &Connection,
    table: &str,
    id: Id,
) -> Result<Option<i64>, Error> {
    let sql = format!(
        "SELECT coalesce(s.successor_id, t.id) FROM {table} t
         LEFT JOIN entity_successor s ON s.entity_id = t.id
         WHERE t.public_id = ?1"
    );
    Ok(connection
        .prepare_cached(&sql)?
        .query_row([id.as_bytes()], |row| row.get(0))
        .optional()?)
}

/// `?, ?, ?` for `count` parameters.
fn placeholders(count: usize) -> String {
    let mut text = String::with_capacity(count * 3);
    for index in 0..count {
        if index > 0 {
            text.push_str(", ");
        }
        text.push('?');
    }
    text
}

/// The most parameters one statement is given. SQLite allows more.
const CHUNK: usize = 5_000;

/// Runs `sql`, which has one `{}` where an `IN` list of keys goes, over
/// `keys` a chunk at a time, and hands `each` every row.
fn for_each_in<F>(
    connection: &Connection,
    sql: &str,
    keys: &[i64],
    mut each: F,
) -> Result<(), Error>
where
    F: FnMut(&rusqlite::Row<'_>) -> Result<(), rusqlite::Error>,
{
    for chunk in keys.chunks(CHUNK) {
        let sql = sql.replacen("{}", &placeholders(chunk.len()), 1);
        let mut statement = connection.prepare(&sql)?;
        let mut rows = statement.query(rusqlite::params_from_iter(chunk))?;
        while let Some(row) = rows.next()? {
            each(row)?;
        }
    }
    Ok(())
}
