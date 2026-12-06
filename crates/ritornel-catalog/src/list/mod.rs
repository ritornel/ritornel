//! Catalog list views. See "Large lists" in
//! docs/internals/contract.md.
//!
//! [`Catalog::list_open`] resolves a query once, in one short read
//! transaction, into the ordered row IDs a view holds, the sections that
//! jump to a letter or a year, and the library revision it was resolved at.
//! The IDs are the tables' own integer keys, one `i64` a row, and never
//! leave the server. An Albums tile is a release group shown as one tile,
//! held as its key, or a release of a group shown expanded, held as its key
//! negated.
//!
//! [`Catalog::list_rows`] reads the rows of a stretch of those IDs as
//! the library has them now. A row the library no longer has is
//! [`Row::Gone`].
//!
//! The order is worked out here and not in SQL, because it is the order a
//! person files things in (`fold`), which SQLite's collations do not know:
//! a leading article set aside, accents and case ignored, names that start
//! with no letter after Z.

pub mod discography;
pub mod fold;
mod narrow;
mod open;
#[cfg(feature = "test-helpers")]
pub use open::{HOT_LIST_QUERIES, by_name_for_tests};
mod pages;
mod rows;
mod search;
#[cfg(feature = "test-helpers")]
pub use search::song_search_sql_for;

use std::fmt;

use ritornel_contract::{
    AlbumPage, AlbumRef, ArtistRow, Id, ListKind, Query, Row, Section, SortKey,
};
use rusqlite::{Connection, OptionalExtension};

use crate::{Catalog, Error};

/// A query resolved into the rows a view holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// What the rows are.
    pub kind: ListKind,
    /// The order they are in.
    pub sort: SortKey,
    /// Whether plays decide which rows there are, or their order.
    pub by_plays: bool,
    /// Whether ratings decide which rows there are.
    pub by_ratings: bool,
    /// The library revision the query was resolved at.
    pub revision: i64,
    /// The rows, in order, by their keys in `library.db`.
    pub ids: Vec<i64>,
    /// Where each letter, year or stretch of time begins.
    pub sections: Vec<Section>,
}

impl View {
    /// Whether its rows show plays: a song's play count and when it was
    /// last played, which a play taken in changes.
    pub fn shows_plays(&self) -> bool {
        matches!(self.kind, ListKind::Songs)
    }

    /// What the view costs to hold, in bytes, near enough.
    pub fn bytes(&self) -> usize {
        self.ids.capacity() * std::mem::size_of::<i64>()
            + self
                .sections
                .iter()
                .map(|section| std::mem::size_of::<Section>() + section.label.capacity())
                .sum::<usize>()
    }
}

/// Why a list could not be opened.
#[derive(Debug)]
pub enum ListError {
    /// The query is wrong for the list: an order or a predicate it does not
    /// take, or more than one order.
    Invalid(String),
    /// The query is written in a version of the filter language this
    /// server does not read.
    Unsupported(String),
    /// Reading the library failed.
    Engine(Error),
}

impl fmt::Display for ListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) | Self::Unsupported(why) => f.write_str(why),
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
    /// Resolves `query` on a list of `kind` into the rows a view holds.
    pub fn list_open(&self, kind: ListKind, query: &Query) -> Result<View, ListError> {
        let plan = open::Plan::of(kind, query)?;
        let now_ms = self.now_ms();
        // One read transaction, so the revision is the one the rows were
        // read at.
        self.read_snapshot(move |connection| open::resolve(connection, &plan, now_ms))
            .map_err(ListError::Engine)
    }

    /// The rows of a list of `kind` with these keys, in the same order, as
    /// the library has them now.
    pub fn list_rows(&self, kind: ListKind, ids: &[i64]) -> Result<Vec<Row>, Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = ids.to_vec();
        self.read_snapshot(move |connection| rows::read(connection, kind, &ids))
    }

    /// The key a row of a list of `kind` is held by, from the ID a client
    /// knows it by: the row's prefixed ID, which names the kind of album it
    /// is, or its bare UUID, which may name either. `None` if no row of that
    /// kind has that ID.
    pub fn list_key(&self, kind: ListKind, id: &str) -> Result<Option<i64>, Error> {
        use open::AlbumKind;
        use ritornel_contract::{ArtistId, ReleaseGroupId, ReleaseId, TrackId};
        let typed = match kind {
            ListKind::Artists => id.parse::<ArtistId>().map(|id| (id.into(), None)),
            ListKind::Albums => (id.parse::<ReleaseGroupId>())
                .map(|id| (id.into(), Some(AlbumKind::Group)))
                .or_else(|_| {
                    let release = id.parse::<ReleaseId>()?;
                    Ok((release.into(), Some(AlbumKind::Release)))
                }),
            ListKind::Songs => id.parse::<TrackId>().map(|id| (id.into(), None)),
        };
        let Ok((id, album)) = typed.or_else(|_| id.parse::<crate::Id>().map(|id| (id, None)))
        else {
            return Ok(None);
        };
        self.read(move |connection| open::key_of(connection, kind, id, album))
    }

    /// The index in `resolved` of the first row whose sort text starts with
    /// `prefix`, or of the first one after where it would be. `None` for an
    /// order by when or by kind of record, or a view with no rows.
    pub fn list_locate_prefix(&self, resolved: &View, prefix: &str) -> Result<Option<u64>, Error> {
        if matches!(
            resolved.sort,
            SortKey::Added | SortKey::Discography | SortKey::Plays
        ) || resolved.ids.is_empty()
        {
            return Ok(None);
        }
        self.read(|connection| open::locate_prefix(connection, resolved, prefix))
    }

    fn now_ms(&self) -> i64 {
        self.clock().now_ms()
    }

    /// The public IDs of the songs a view of songs holds, by their keys,
    /// in the order given: `None` for one the library no longer has.
    pub fn song_ids(&self, keys: &[i64]) -> Result<Vec<Option<Id>>, Error> {
        self.read(|connection| {
            // Even when scanning the catalog, keep only the requested view's keys.
            let mut found: std::collections::HashMap<i64, Option<Id>> =
                keys.iter().map(|&key| (key, None)).collect();
            let mut each = |row: &rusqlite::Row<'_>| {
                if let Some(song) = found.get_mut(&row.get::<_, i64>(0)?) {
                    *song = Some(Id::from_bytes(row.get(1)?));
                }
                Ok(())
            };
            // A long view is most of the table, which one scan reads faster
            // than a lookup a row.
            if keys.len() > 4 * CHUNK {
                let mut statement = connection
                    .prepare("SELECT id, public_uuid FROM track WHERE filed_title IS NOT NULL")?;
                let mut rows = statement.query([])?;
                while let Some(row) = rows.next()? {
                    each(row)?;
                }
            } else {
                for_each_in(
                    connection,
                    "SELECT id, public_uuid FROM track
                     WHERE id IN ({}) AND filed_title IS NOT NULL",
                    keys,
                    each,
                )?;
            }
            Ok(keys
                .iter()
                .map(|key| found.get(key).copied().flatten())
                .collect())
        })
    }

    /// An album's page: the release `album` names, or the one its group is
    /// set to show, with its tracks in disc and track order and the other
    /// versions of its group. `None` if the library has no such record.
    /// Its colour is the cover cache's to say, and is left `None`.
    pub fn album_page(&self, album: AlbumRef) -> Result<Option<AlbumPage>, Error> {
        self.read_snapshot(move |connection| pages::album(connection, album))
    }

    /// The artist with this ID, as the Artists list has them, and the
    /// library revision they were read at. `None` if the library has no
    /// such artist.
    pub fn artist_row(&self, artist: Id) -> Result<Option<(ArtistRow, u64)>, Error> {
        self.read_snapshot(move |connection| pages::artist(connection, artist))
    }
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
    let mut statement = connection.prepare(
        "SELECT ta.id,
                CASE WHEN ta.release_id IS NOT NULL
                     THEN coalesce(srel.successor_id, ta.release_id) END
         FROM track ta
         LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
         WHERE ta.filed_title IS NOT NULL
         ORDER BY ta.display_disc_number IS NULL, ta.display_disc_number,
                  ta.display_track_number IS NULL, ta.display_track_number, ta.id",
    )?;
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
pub fn album_tiles(connection: &Connection, groups: &[i64]) -> Result<Vec<Row>, Error> {
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    rows::read(connection, ListKind::Albums, groups)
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
    use ritornel_contract::{ListKind, Query, Row, Sort, SortKey};
    use ritornel_store::{
        REPLICA_SCHEMA, ReplicaAlbumTotal, ReplicaRecordingState, sync_replica_totals,
    };
    use rusqlite::Connection;

    use super::{open, rows};

    #[test]
    fn sync_replica_totals_ignores_secondary_listener_for_sort_and_rows() {
        let mut replica = Connection::open_in_memory().unwrap();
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
                 UPDATE release_group SET display_release_id = id + 1 WHERE id IN (20, 22);
                 INSERT INTO track
                   (id, public_uuid, recording_id, release_id, display_title,
                    filed_title, listed, plays, rev)
                 VALUES (30, randomblob(16), 10, 21, 'Song A', 'song a', 1, 0, 1),
                        (31, randomblob(16), 11, 23, 'Song B', 'song b', 1, 0, 1);",
            )
            .unwrap();

        let rec = |listener_id, recording_id, plays| ReplicaRecordingState {
            listener_id,
            recording_id,
            plays,
            last_played_at_ms: None,
            last_played_date_ymd: None,
            rating: None,
            loved_sources: 0,
            updated_at_revision: 12,
            rev: 12,
        };
        let alb = |listener_id, tile_key, plays| ReplicaAlbumTotal {
            listener_id,
            tile_key,
            plays,
            last_played_at_ms: None,
            last_played_date_ymd: None,
            updated_at_revision: 12,
            rev: 12,
        };
        // Listener 1 (active: min(id) = 1) has 9 > 5; listener 2 has reversed 1 < 20.
        sync_replica_totals(
            &mut replica,
            12,
            &[rec(1, 10, 9), rec(1, 11, 5), rec(2, 10, 1), rec(2, 11, 20)],
            &[alb(1, 20, 9), alb(1, 22, 5), alb(2, 20, 1), alb(2, 22, 20)],
        )
        .unwrap();

        let q = Query {
            sort: Some(vec![Sort {
                key: SortKey::Plays,
            }]),
            ..Query::default()
        };
        let song_plan = open::Plan::of(ListKind::Songs, &q).unwrap();
        let song_view = open::resolve(&replica, &song_plan, 0).unwrap();
        assert_eq!(song_view.ids, [30, 31]);
        let song_rows = rows::read(&replica, ListKind::Songs, &song_view.ids).unwrap();
        let song_plays: Vec<_> = song_rows
            .into_iter()
            .map(|r| match r {
                Row::Song(s) => (s.title, s.play_count),
                other => panic!("unexpected row {other:?}"),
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
        let album_view = open::resolve(&replica, &album_plan, 0).unwrap();
        assert_eq!(album_view.ids, [20, 22]);
        let album_rows = rows::read(&replica, ListKind::Albums, &album_view.ids).unwrap();
        let album_titles: Vec<_> = album_rows
            .into_iter()
            .map(|r| match r {
                Row::Album(a) => a.title,
                other => panic!("unexpected row {other:?}"),
            })
            .collect();
        assert_eq!(
            album_titles,
            [Some("Album A".to_owned()), Some("Album B".to_owned())]
        );
        let rel_plays: (i64, i64) = (
            replica
                .query_row("SELECT plays FROM release WHERE id = 21", [], |r| r.get(0))
                .unwrap(),
            replica
                .query_row("SELECT plays FROM release WHERE id = 23", [], |r| r.get(0))
                .unwrap(),
        );
        assert_eq!(rel_plays, (9, 5));
    }
}
