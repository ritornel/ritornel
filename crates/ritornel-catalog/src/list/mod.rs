//! Catalog stateless lists, locating, and link totals. See "Large lists" in
//! docs/internals/contract.md.
//!
//! [`Catalog::list_artists`], [`Catalog::list_albums`], and [`Catalog::list_tracks`]
//! resolve a query inside one short read snapshot, slice `[offset, offset + limit)`,
//! read the rows in the same snapshot transaction, and stamp `catalogRevision`
//! from `projected_catalog_revision`.
//!
//! Indexed SQL orders rows by their stored filing keys. Filters restrict membership
//! in that same order for list pages, sections, playback and locating.

pub mod discography;
pub mod fold;
mod narrow;
mod open;
#[cfg(feature = "test-helpers")]
pub use open::hot_list_queries;
pub(crate) mod pages;
mod rows;
mod search;
#[cfg(feature = "test-helpers")]
pub use search::song_search_sql_for;

use std::collections::HashMap;
use std::fmt;

use ritornel_contract::{
    AlbumLocateTarget, AlbumPage, AlbumRef, AlbumTile, AlbumsLocateParams, ArtistLocateTarget,
    ArtistPage, ArtistRow, ArtistsLocateParams, Filter, Id, ListKind, ListParams, Located, Page,
    Query, QueryCollection, Section, SortKey, TrackId, TrackLocateTarget, TrackRow,
    TracksLocateParams,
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
    pub(super) catalog_revision: u64,
    pub(super) library_revision: u64,
    pub(super) total: u64,
    pub(super) offset: u64,
    pub(super) ids: Vec<i64>,
    pub(super) counts: Option<HashMap<i64, u64>>,
    /// For tiles that are to show another release than they do by themselves, or
    /// may be: which.
    pub(super) shown: HashMap<i64, i64>,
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

impl Catalog {
    fn list_page<T>(
        &self,
        kind: ListKind,
        params: &ListParams,
        automatic_lookups: bool,
        read_rows: impl FnOnce(&Connection, &Resolved) -> Result<Vec<Option<T>>, Error> + Send,
        set_count: impl Fn(&mut T, u64) + Send,
    ) -> Result<Page<T>, ListError> {
        let limit = params.limit.unwrap_or(DEFAULT_PAGE_ROWS);
        if limit > MAX_PAGE_ROWS {
            return Err(ListError::PageTooLarge);
        }
        let (offset, limit) = (
            usize::try_from(params.offset).unwrap_or(usize::MAX),
            usize::try_from(limit).unwrap_or(usize::MAX),
        );
        let mut plan = open::Plan::from_parts(
            kind,
            params.text.as_deref(),
            params.filter.as_ref(),
            params.sort.clone(),
        )?;
        plan.automatic_lookups = automatic_lookups;
        let include_sections = params.include_sections.unwrap_or(false);
        let now_ms = params.as_of_at_ms.unwrap_or_else(|| self.now_ms());
        self.read_snapshot(move |connection| {
            let resolved = open::resolve(
                connection,
                &plan,
                now_ms,
                Some((offset, limit)),
                include_sections,
            )?;
            let items = if resolved.ids.is_empty() {
                Vec::new()
            } else {
                read_rows(connection, &resolved)?
                    .into_iter()
                    .zip(&resolved.ids)
                    .filter_map(|(item, id)| {
                        let mut item = item?;
                        if let Some(n) = resolved.counts.as_ref().and_then(|counts| counts.get(id))
                        {
                            set_count(&mut item, *n);
                        }
                        Some(item)
                    })
                    .collect()
            };
            Ok(Page {
                items,
                total: resolved.total,
                offset: resolved.offset,
                catalog_revision: resolved.catalog_revision,
                library_revision: resolved.library_revision,
                sections: include_sections.then_some(resolved.sections),
            })
        })
        .map_err(ListError::Engine)
    }

    /// Reads one stateless page of artists matching `params`.
    pub fn list_artists(&self, params: &ListParams) -> Result<Page<ArtistRow>, ListError> {
        self.list_page(
            ListKind::Artists,
            params,
            false,
            |connection, of| rows::artists(connection, &of.ids),
            |artist, n| artist.play_count = Some(n),
        )
    }

    /// Reads one stateless page of albums matching `params`. `automatic_lookups`
    /// says whether the hub looks albums up by itself, which a `match` filter goes
    /// by.
    pub fn list_albums(
        &self,
        params: &ListParams,
        automatic_lookups: bool,
    ) -> Result<Page<AlbumTile>, ListError> {
        self.list_page(
            ListKind::Albums,
            params,
            automatic_lookups,
            |connection, of| rows::albums_as(connection, &of.ids, &of.shown),
            |tile, n| tile.play_count = Some(n),
        )
    }

    /// Reads one stateless page of track appearances matching `params`.
    pub fn list_tracks(&self, params: &ListParams) -> Result<Page<TrackRow>, ListError> {
        self.list_page(
            ListKind::Tracks,
            params,
            false,
            |connection, of| rows::songs(connection, &of.ids),
            |track, n| track.play_count = n,
        )
    }

    fn locate_in(
        &self,
        (kind, automatic_lookups): (ListKind, bool),
        (text, filter, sort, as_of_ms): (
            &Option<String>,
            &Option<Filter>,
            Option<SortKey>,
            Option<i64>,
        ),
        target: open::LocateTarget,
    ) -> Result<Located, ListError> {
        let mut plan = open::Plan::from_parts(kind, text.as_deref(), filter.as_ref(), sort)?;
        plan.automatic_lookups = automatic_lookups;
        let now_ms = as_of_ms.unwrap_or_else(|| self.now_ms());
        self.read_snapshot(move |connection| open::locate(connection, &plan, now_ms, target))
            .map_err(ListError::Engine)
    }

    /// Locates an artist by ID or prefix within the resolved `artists.list` order.
    pub fn locate_artist(&self, p: &ArtistsLocateParams) -> Result<Located, ListError> {
        let target = match &p.target {
            ArtistLocateTarget::Artist { artist_id } => open::LocateTarget::Key {
                id: (*artist_id).into(),
                album_group: None,
            },
            ArtistLocateTarget::Prefix { text } => open::LocateTarget::Prefix(text.clone()),
        };
        self.locate_in(
            (ListKind::Artists, false),
            (&p.text, &p.filter, p.sort.clone(), p.as_of_at_ms),
            target,
        )
    }

    /// Locates an album by `AlbumRef` or prefix within the resolved `albums.list` order,
    /// with `automatic_lookups` as for [`list_albums`](Self::list_albums).
    pub fn locate_album(
        &self,
        p: &AlbumsLocateParams,
        automatic_lookups: bool,
    ) -> Result<Located, ListError> {
        let target = match &p.target {
            AlbumLocateTarget::Album { album } => open::LocateTarget::Key {
                id: album.id(),
                album_group: Some(matches!(album, AlbumRef::ReleaseGroup { .. })),
            },
            AlbumLocateTarget::Prefix { text } => open::LocateTarget::Prefix(text.clone()),
        };
        self.locate_in(
            (ListKind::Albums, automatic_lookups),
            (&p.text, &p.filter, p.sort.clone(), p.as_of_at_ms),
            target,
        )
    }

    /// Locates a track by ID or prefix within the resolved `tracks.list` order.
    pub fn locate_track(&self, p: &TracksLocateParams) -> Result<Located, ListError> {
        let target = match &p.target {
            TrackLocateTarget::Track { track_id } => open::LocateTarget::Key {
                id: (*track_id).into(),
                album_group: None,
            },
            TrackLocateTarget::Prefix { text } => open::LocateTarget::Prefix(text.clone()),
        };
        self.locate_in(
            (ListKind::Tracks, false),
            (&p.text, &p.filter, p.sort.clone(), p.as_of_at_ms),
            target,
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
        let plan = open::Plan::from_parts(ListKind::Tracks, text, filter, sort)?;
        let now_ms = self.now_ms();
        self.read_snapshot(move |connection| {
            let resolved = open::resolve(connection, &plan, now_ms, None, false)?;
            let start = match start_track_id {
                Some(tid) => match open::key_of(connection, &ListKind::Tracks, tid.into(), None)? {
                    None => return Ok(Err("that song is gone".to_owned())),
                    Some(k) => match resolved.ids.iter().position(|id| *id == k) {
                        None => return Ok(Err("that song is not in the query".to_owned())),
                        pos => pos,
                    },
                },
                None => None,
            };
            let mut found = HashMap::new();
            for_each_in(
                connection,
                "SELECT id, public_uuid FROM track WHERE id IN ({}) AND filed_title IS NOT NULL",
                &resolved.ids,
                |row| {
                    found.insert(row.get::<_, i64>(0)?, Id::from_bytes(row.get(1)?));
                    Ok(())
                },
            )?;
            let mut tracks = Vec::with_capacity(resolved.ids.len());
            let mut adjusted = None;
            for (idx, key) in resolved.ids.iter().enumerate() {
                if let Some(&id) = found.get(key) {
                    if start == Some(idx) {
                        adjusted = Some(tracks.len());
                    }
                    tracks.push(id);
                }
            }
            if start.is_some() && adjusted.is_none() {
                return Ok(Err("that song is gone".to_owned()));
            }
            Ok(Ok((tracks, adjusted)))
        })
        .map_err(ListError::Engine)?
        .map_err(ListError::NotFound)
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

    /// The page of the artist with this ID, without the colour of their picture.
    /// `None` if the library has no such artist.
    pub fn artist_page(&self, artist: Id) -> Result<Option<ArtistPage>, Error> {
        self.read_snapshot(move |connection| pages::artist(connection, artist))
    }
}

/// A row of a list as the tracks it stands for: each an appearance and its
/// release.
pub type RowTracks = Vec<(i64, Option<i64>)>;

/// The entities whose rows are the JSON array `?1`, and every one that was
/// merged into them: what an `IN` takes to find what still names either.
pub const WITH_MERGED: &str = "(SELECT value FROM json_each(?1)
     UNION ALL SELECT entity_id FROM entity_successor
     WHERE successor_id IN (SELECT value FROM json_each(?1)))";

/// The first `limit` rows of a query on a list of albums or songs, each as its
/// tracks: a song, or the tracks of the release an album's tile shows, in
/// disc and track order. `connection` is already in a read transaction.
///
/// The songs `held` are read by their own rows as well as by their albums', so
/// that whether a row names one never hangs on the search for its album's songs:
/// a device's copy of a song that no row names is removed.
pub fn row_tracks(
    connection: &Connection,
    kind: ListKind,
    query: &Query,
    limit: Option<usize>,
    now_ms: i64,
    held: &[i64],
) -> Result<Vec<RowTracks>, ListError> {
    if kind == ListKind::Artists {
        return Err(ListError::Invalid(
            "a device's source is a list of albums or of songs".to_owned(),
        ));
    }
    let plan = open::Plan::of(kind.clone(), query)?;
    let ids = open::resolve(
        connection,
        &plan,
        now_ms,
        Some((0, limit.unwrap_or(usize::MAX))),
        false,
    )?
    .ids;
    if kind == ListKind::Tracks {
        let mut releases: HashMap<i64, Option<i64>> = HashMap::new();
        for_each_in(
            connection,
            "SELECT ta.id, coalesce(srel.successor_id, ta.release_id)
             FROM track ta
             LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
             WHERE ta.id IN ({}) AND ta.filed_title IS NOT NULL",
            &ids,
            |row| {
                releases.insert(row.get(0)?, row.get(1)?);
                Ok(())
            },
        )?;
        return Ok(ids
            .into_iter()
            .map(|id| vec![(id, releases.get(&id).copied().flatten())])
            .collect());
    }
    let shown = listed_releases(connection, &ids)?;
    let releases: Vec<i64> = shown.values().copied().collect();
    let mut statement = connection.prepare(&format!(
        "SELECT ta.id, coalesce(srel.successor_id, ta.release_id)
         FROM track ta
         LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
         WHERE (ta.release_id IN {WITH_MERGED} OR ta.id IN (SELECT value FROM json_each(?2)))
           AND ta.filed_title IS NOT NULL
         ORDER BY ta.display_disc_number IS NULL, ta.display_disc_number,
                  ta.display_track_number IS NULL, ta.display_track_number, ta.id"
    ))?;
    let json = |ids: &[i64]| serde_json::to_string(ids).map_err(Error::from);
    let mut rows = statement.query([json(&releases)?, json(held)?])?;
    let mut on: HashMap<i64, RowTracks> = HashMap::new();
    while let Some(row) = rows.next()? {
        if let Some(release) = row.get(1)? {
            on.entry(release)
                .or_default()
                .push((row.get(0)?, Some(release)));
        }
    }
    Ok(ids
        .into_iter()
        .map(|key| {
            shown
                .get(&key)
                .and_then(|r| on.get(r))
                .cloned()
                .unwrap_or_default()
        })
        .collect())
}

const LISTED_RELEASE_BY_TILE_SQL: &str =
    "SELECT tile_key, id FROM release WHERE tile_key IN ({}) AND likely(listed = 1)";
const LISTED_RELEASE_BY_GROUP_SQL: &str = "SELECT r.release_group_id, r.id FROM release r
         JOIN release_group g ON g.id = r.release_group_id
         WHERE r.release_group_id IN ({}) AND likely(r.listed = 1)
         ORDER BY r.release_group_id, (r.id IS g.display_release_id) DESC,
                  r.sort_year IS NULL, r.sort_year, r.id";

/// The release shown by each listed tile key.
fn listed_releases(connection: &Connection, keys: &[i64]) -> Result<HashMap<i64, i64>, Error> {
    let mut shown = HashMap::new();
    for_each_in(connection, LISTED_RELEASE_BY_TILE_SQL, keys, |row| {
        shown.insert(row.get(0)?, row.get(1)?);
        Ok(())
    })?;
    let groups: Vec<_> = keys
        .iter()
        .copied()
        .filter(|key| *key > 0 && !shown.contains_key(key))
        .collect();
    for_each_in(connection, LISTED_RELEASE_BY_GROUP_SQL, &groups, |row| {
        shown.entry(row.get(0)?).or_insert(row.get(1)?);
        Ok(())
    })?;
    Ok(shown)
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
pub(crate) fn canonical_id(
    connection: &Connection,
    table: &str,
    id: Id,
) -> Result<Option<i64>, Error> {
    let sql = format!(
        "SELECT coalesce(s.successor_id, t.id) FROM {table} t
         LEFT JOIN entity_successor s ON s.entity_id = t.id
         WHERE t.public_uuid = ?1"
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

#[cfg(test)]
mod tests {
    use ritornel_contract::{ListKind, Query, Sort, SortKey};
    use ritornel_store::{REPLICA_SCHEMA, SystemClock, migrate};
    use rusqlite::Connection;

    use super::{open, rows};

    #[test]
    fn secondary_listener_is_ignored_for_sort_and_rows() {
        let replica = Connection::open_in_memory().unwrap();
        replica.execute_batch(REPLICA_SCHEMA).unwrap();
        replica
            .execute_batch(
                "INSERT INTO listener (id, public_uuid, name)
                 VALUES (1, randomblob(16), 'first'), (2, randomblob(16), 'second');
                 INSERT INTO library_meta
                   (id, library_uuid, hub_server_id, hub_epoch, rev, derived_schema_version,
                    normalizer_version, created_at_ms, history_input_revision, catalog_revision,
                    projected_catalog_revision, history_rebuild_pending)
                 VALUES (1, randomblob(16), 1, 1, 10, 1, 3, 100, 10, 1, 1, 0);
                 INSERT INTO entity (id, kind, public_uuid, rev)
                 VALUES (10, 'recording', randomblob(16), 1),
                        (11, 'recording', randomblob(16), 1),
                        (20, 'release_group', randomblob(16), 1),
                        (21, 'release', randomblob(16), 1),
                        (22, 'release_group', randomblob(16), 1),
                        (23, 'release', randomblob(16), 1),
                        (30, 'track', randomblob(16), 1),
                        (31, 'track', randomblob(16), 1);
                 INSERT INTO recording (id, public_uuid, rev)
                 VALUES (10, randomblob(16), 1), (11, randomblob(16), 1);
                 INSERT INTO release_group (id, public_uuid, rev)
                 VALUES (20, randomblob(16), 1), (22, randomblob(16), 1);
                 INSERT INTO release
                   (id, public_uuid, release_group_id, tile_key, display_title,
                    plain_title, filed_artist, listed, plays, rev)
                 VALUES (21, randomblob(16), 20, 20, 'Album A', 'album a', 'artist', 1, 0, 1),
                        (23, randomblob(16), 22, 22, 'Album B', 'album b', 'artist', 1, 0, 1);
                 INSERT INTO track
                   (id, public_uuid, recording_id, release_id, display_title,
                    filed_title, listed, plays, rev)
                 VALUES (30, randomblob(16), 10, 21, 'Song A', 'song a', 1, 0, 1),
                        (31, randomblob(16), 11, 23, 'Song B', 'song b', 1, 0, 1);",
            )
            .unwrap();

        // What a hub's projection writes for the first listener (min(id) = 1):
        // 9 > 5. The second listener's reversed 1 < 20 must not leak into the
        // sort or the rows.
        replica
            .execute_batch(
                "INSERT INTO listener_recording_state
                   (listener_id, recording_id, plays, loved_sources, updated_at_revision, rev)
                 VALUES (1, 10, 9, 0, 12, 12), (1, 11, 5, 0, 12, 12),
                        (2, 10, 1, 0, 12, 12), (2, 11, 20, 0, 12, 12);
                 INSERT INTO album_play_totals
                   (listener_id, tile_key, plays, updated_at_revision, rev)
                 VALUES (1, 20, 9, 12, 12), (1, 22, 5, 12, 12),
                        (2, 20, 1, 12, 12), (2, 22, 20, 12, 12);
                 UPDATE track SET plays = 9 WHERE id = 30;
                 UPDATE track SET plays = 5 WHERE id = 31;
                 UPDATE release SET plays = 9 WHERE id = 21;
                 UPDATE release SET plays = 5 WHERE id = 23;",
            )
            .unwrap();

        let q = Query {
            sort: Some(vec![Sort {
                key: SortKey::Plays,
            }]),
            ..Query::default()
        };
        let song_plan = open::Plan::of(ListKind::Tracks, &q).unwrap();
        let song_view = open::resolve(&replica, &song_plan, 0, None, false).unwrap();
        assert_eq!(song_view.ids, [30, 31]);
        let song_rows = rows::songs(&replica, &song_view.ids).unwrap();
        let song_plays: Vec<_> = song_rows
            .into_iter()
            .map(|r| {
                let s = r.expect("song row");
                (s.title, s.play_count)
            })
            .collect();
        assert_eq!(
            song_plays,
            [
                (Some("Song A".to_owned()), 9),
                (Some("Song B".to_owned()), 5)
            ]
        );

        let album_plan = open::Plan::of(ListKind::Albums, &q).unwrap();
        let album_view = open::resolve(&replica, &album_plan, 0, None, false).unwrap();
        assert_eq!(album_view.ids, [20, 22]);
        let album_rows = rows::albums(&replica, &album_view.ids).unwrap();
        let album_titles: Vec<_> = album_rows
            .into_iter()
            .map(|r| r.expect("album row").title)
            .collect();
        assert_eq!(
            album_titles,
            [Some("Album A".to_owned()), Some("Album B".to_owned())]
        );
    }

    /// A song that a device holds is found on its album by its own row, even
    /// where the search for the album's songs misses it: here its index has
    /// lost its entries.
    #[test]
    fn held_song_is_on_its_album_whatever_the_search_by_album_finds() {
        let library = Connection::open_in_memory().unwrap();
        library.execute_batch(REPLICA_SCHEMA).unwrap();
        library
            .execute_batch(
                "PRAGMA foreign_keys = OFF;
                 INSERT INTO listener (id, public_uuid, name) VALUES (1, randomblob(16), 'first');
                 INSERT INTO library_meta
                   (id, library_uuid, hub_server_id, hub_epoch, rev, derived_schema_version,
                    normalizer_version, created_at_ms, history_input_revision, catalog_revision,
                    projected_catalog_revision, history_rebuild_pending)
                 VALUES (1, randomblob(16), 1, 1, 10, 1, 3, 100, 10, 1, 1, 0);
                 INSERT INTO release
                   (id, public_uuid, release_group_id, tile_key, plain_title, filed_title,
                    filed_artist, listed, rev)
                 VALUES (21, randomblob(16), 20, 20, 'a', 'a', 'a', 1, 1);
                 INSERT INTO track (id, public_uuid, recording_id, release_id, filed_title, listed, rev)
                 VALUES (30, randomblob(16), 10, 21, 'a', 1, 1),
                        (31, randomblob(16), 11, 21, 'b', 1, 1),
                        (32, randomblob(16), 12, 22, 'c', 1, 1);
                 DROP INDEX track_release;
                 CREATE INDEX track_release ON track (release_id) WHERE release_id < 0;
                 PRAGMA writable_schema = ON;
                 UPDATE sqlite_schema SET sql = 'CREATE INDEX track_release ON track (release_id)'
                 WHERE name = 'track_release';
                 PRAGMA writable_schema = RESET;",
            )
            .unwrap();
        let named = |held: &[i64]| {
            super::row_tracks(&library, ListKind::Albums, &Query::default(), None, 0, held).unwrap()
        };
        assert_eq!(
            named(&[]),
            vec![Vec::new()],
            "the index is whole: this shows nothing"
        );
        assert_eq!(named(&[31, 32]), [[(31, Some(21))]]);
    }

    #[test]
    fn listed_releases_queries_use_tile_and_group_indexes() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(ritornel_store::REPLICA_SCHEMA).unwrap();
        let explain = |sql_template: &str| -> Vec<String> {
            let sql = sql_template.replace("{}", "?, ?, ?");
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map([1_i64, 2_i64, 3_i64], |row| row.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        for analyzed in [false, true] {
            if analyzed {
                conn.execute_batch("ANALYZE;").unwrap();
            }
            let by_tile = explain(super::LISTED_RELEASE_BY_TILE_SQL);
            assert!(
                by_tile.iter().any(|step| step.contains("release_tile")),
                "analyzed={analyzed} missed release_tile: {by_tile:?}"
            );
            assert!(
                by_tile.iter().all(|step| !step.contains("album_")),
                "analyzed={analyzed} scanned album index: {by_tile:?}"
            );
            let by_group = explain(super::LISTED_RELEASE_BY_GROUP_SQL);
            assert!(
                by_group
                    .iter()
                    .any(|step| step.contains("release_release_group")),
                "analyzed={analyzed} missed release_release_group: {by_group:?}"
            );
            assert!(
                by_group.iter().all(|step| !step.contains("album_")),
                "analyzed={analyzed} scanned album index: {by_group:?}"
            );
        }
    }

    /// An artist's own records are a range of the discography index, before
    /// and after `ANALYZE`, with many records of others beside them and all
    /// of them listed.
    #[test]
    fn own_records_queries_search_the_discography_index() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate::run(&mut conn, migrate::LIBRARY, &SystemClock).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        let shelve = "INSERT INTO artist_tile_shelf (artist_id, shelf, filed_title, tile_key, rev)
                      VALUES (?1, ?2, 'a', ?3, 1)";
        for key in 0..2_000_i64 {
            let shelf = if key < 2 {
                0
            } else {
                super::discography::APPEARS_ON
            };
            conn.execute(shelve, (key % 3, shelf, key)).unwrap();
            conn.execute(
                "INSERT INTO release (id, public_uuid, release_group_id, tile_key, listed, rev)
                 VALUES (?1, randomblob(16), ?1, ?1, 1, 1)",
                [key],
            )
            .unwrap();
        }
        let explain = |sql: &str| -> String {
            let sql = sql.replace("{}", "?");
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let params = vec![1_i64; stmt.parameter_count()];
            let steps: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(params), |row| row.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            steps.join("; ")
        };
        let range = "USING COVERING INDEX discography (artist_id=? AND shelf<?)";
        let (discography, count) =
            open::list_sql(&ListKind::Albums, &SortKey::Discography, false, false);
        for analyzed in [false, true] {
            if analyzed {
                conn.execute_batch("ANALYZE;").unwrap();
            }
            let own = [
                rows::own_records_sql(),
                super::narrow::OWN_RECORDS.to_owned(),
            ];
            for sql in own.iter().chain([&discography, &count]) {
                let plan = explain(sql);
                assert!(plan.contains(range), "analyzed={analyzed}: {plan}");
                assert!(!plan.contains("SCAN"), "analyzed={analyzed}: {plan}");
            }
        }
    }
}
