//! What a filter narrows a list to by what is known of its songs and
//! records: their ratings, their plays, when they came, what kind they are,
//! and sets of them.

use std::collections::{HashMap, HashSet};

use ritornel_contract::{AlbumRef, Id, ListKind, MAX_FILTER_IDS, Predicate, RecordType};
use rusqlite::{Connection, ToSql};

use super::{ListError, discography};
use crate::Error;

const DAY_MS: i64 = 86_400_000;

/// Refuses a figure or a set no list takes.
pub(super) fn check(predicate: &Predicate) -> Result<(), ListError> {
    let refused = match predicate {
        Predicate::Plays { at_least, at_most }
            if (at_least.is_none() && at_most.is_none())
                || at_least.zip(*at_most).is_some_and(|(lo, hi)| lo > hi) =>
        {
            return Err(ListError::Invalid(
                "give a play count bound or an ordered pair of bounds".into(),
            ));
        }
        Predicate::Released {
            from_year,
            through_year,
        } if !(1..=9999).contains(from_year)
            || through_year < from_year
            || *through_year > 9999 =>
        {
            return Err(ListError::Invalid(
                "release years must run forwards within 1 to 9999".into(),
            ));
        }
        Predicate::PlayedDuring {
            year,
            month,
            at_least,
        } if !(1..=9999).contains(year)
            || month.is_some_and(|m| !(1..=12).contains(&m))
            || *at_least == Some(0) =>
        {
            return Err(ListError::Invalid(
                "give a calendar year, an optional month and a positive play count".into(),
            ));
        }
        Predicate::RatedAtLeast { rating } => !(1..=100).contains(rating),
        Predicate::AddedWithin { days } | Predicate::PlayedWithin { days } => *days == 0,
        Predicate::Artists { artist_ids } => artist_ids.len() > MAX_FILTER_IDS,
        Predicate::Tracks { track_ids } => track_ids.len() > MAX_FILTER_IDS,
        Predicate::Albums { albums } => albums.len() > MAX_FILTER_IDS,
        _ => false,
    };
    if refused {
        return Err(ListError::Invalid(format!(
            "a {:?} filter takes a rating from 1 to 100, at least a day, or at most \
             {MAX_FILTER_IDS} IDs",
            predicate.name()
        )));
    }
    Ok(())
}

/// The first instant of the last `days` days.
fn since(now_ms: i64, days: u32) -> i64 {
    now_ms.saturating_sub(i64::from(days) * DAY_MS)
}

/// A kind of record as it is stored.
fn kind_name(kind: RecordType) -> &'static str {
    match kind {
        RecordType::Album => "album",
        RecordType::Ep => "ep",
        RecordType::Single => "single",
        RecordType::Broadcast => "broadcast",
        RecordType::Other => "other",
    }
}

/// Canonical row keys for public IDs, following `entity_successor`.
fn canonical_keys(
    connection: &Connection,
    table: &str,
    ids: impl Iterator<Item = Id>,
) -> Result<HashSet<i64>, Error> {
    let mut keys = HashSet::new();
    for id in ids {
        if let Some(key) = super::canonical_id(connection, table, id)? {
            keys.insert(key);
        }
    }
    Ok(keys)
}

/// The groups and the releases a set of records names, each as a JSON array.
fn album_keys(connection: &Connection, albums: &[AlbumRef]) -> Result<(String, String), Error> {
    let groups = albums.iter().filter_map(|album| match album {
        AlbumRef::ReleaseGroup { id } => Some(Id::from(*id)),
        AlbumRef::Release { .. } => None,
    });
    let releases = albums.iter().filter_map(|album| match album {
        AlbumRef::Release { id } => Some(Id::from(*id)),
        AlbumRef::ReleaseGroup { .. } => None,
    });
    Ok((
        serde_json::to_string(&canonical_keys(connection, "release_group", groups)?)?,
        serde_json::to_string(&canonical_keys(connection, "release", releases)?)?,
    ))
}

/// The credits that name any of the artists in the JSON array `?1`.
const CREDITS: &str = "SELECT acn.artist_credit_id FROM artist_credit_name acn
     LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
     WHERE coalesce(sa.successor_id, acn.artist_id) IN (SELECT value FROM json_each(?1))";

fn keys(connection: &Connection, sql: &str, params: &[&dyn ToSql]) -> Result<HashSet<i64>, Error> {
    Ok(connection
        .prepare_cached(sql)?
        .query_map(params, |row| row.get(0))?
        .collect::<Result<_, _>>()?)
}

/// An artist's own records, `?1`'s shelves below `?2`, the records of others:
/// a range of the discography index rather than every shelf of theirs.
pub(super) const OWN_RECORDS: &str =
    "SELECT tile_key FROM artist_tile_shelf WHERE artist_id = ?1 AND shelf < ?2";

pub(super) fn artist_members(
    connection: &Connection,
    kind: &ListKind,
    artist: i64,
    appears: bool,
) -> Result<HashSet<i64>, Error> {
    if *kind == ListKind::Albums {
        return if appears {
            keys(
                connection,
                "SELECT tile_key FROM artist_tile_shelf WHERE artist_id = ?1",
                &[&artist],
            )
        } else {
            keys(
                connection,
                OWN_RECORDS,
                &[&artist, &discography::APPEARS_ON],
            )
        };
    }
    keys(
        connection,
        "SELECT id FROM track WHERE display_artist_credit_id IN (
           SELECT acn.artist_credit_id FROM artist_credit_name acn
           LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
           WHERE coalesce(sa.successor_id, acn.artist_id) = ?1)",
        &[&artist],
    )
}

// A live song on any edition can qualify its tile.
fn history_members(
    connection: &Connection,
    albums: bool,
    condition: &str,
    params: &[&dyn ToSql],
) -> Result<HashSet<i64>, Error> {
    let source = if albums {
        "SELECT r.tile_key FROM track t JOIN release r ON r.id = t.release_id
         AND r.tile_key IS NOT NULL"
    } else {
        "SELECT t.id FROM track t"
    };
    let sql = format!(
        "{source}
         LEFT JOIN entity_successor sr ON sr.entity_id = t.recording_id
         WHERE t.filed_title IS NOT NULL AND coalesce(sr.successor_id, t.recording_id) IN (
           SELECT recording_id FROM listener_recording_state
           WHERE listener_id = (SELECT min(id) FROM listener) AND {condition})"
    );
    keys(connection, &sql, params)
}

/// Count the matched credits of the song as heard. The projection already
/// folds merged artists and repeated credits, and keeps name-only imports separate.
/// Seek the listener/artist/date index once per artist, including zeroes.
pub(super) fn artist_plays(
    connection: &Connection,
    dates: Option<(i64, i64)>,
) -> Result<HashMap<i64, u64>, Error> {
    let range = if dates.is_some() {
        "AND local_date_ymd BETWEEN ?1 AND ?2"
    } else {
        ""
    };
    let sql = format!(
        "SELECT a.id AS member, (SELECT count(*) FROM play_event_artist
         WHERE listener_id=(SELECT min(id) FROM listener) AND counted=1
         AND heard_artist_id=h.id {range}) AS plays
         FROM artist a LEFT JOIN heard_artist h ON h.artist_id=a.id WHERE a.listed=1"
    );
    let bounds = dates.map(|(start, end)| [start, end]);
    let params = rusqlite::params_from_iter(bounds.iter().flatten());
    Ok(connection
        .prepare_cached(&sql)?
        .query_map(params, |r| {
            Ok((r.get("member")?, r.get::<_, i64>("plays")? as u64))
        })?
        .collect::<Result<_, _>>()?)
}

pub(super) fn period_bounds(year: u16, month: Option<u8>) -> (i64, i64) {
    let base = i64::from(year) * 10000;
    let start = base + i64::from(month.unwrap_or(1)) * 100 + 1;
    let end = base + i64::from(month.unwrap_or(12)) * 100 + 31;
    (start, end)
}

/// Counts each recording that was heard first, then finds its songs, and those
/// of the recordings merged into it, by index: a month takes no longer in a
/// large library than in a small one. As in the lifetime album totals, a
/// recording contributes only once per tile even when it appears on several
/// editions.
pub(super) fn period_plays(
    connection: &Connection,
    albums: bool,
    year: u16,
    month: Option<u8>,
    minimum: u32,
) -> Result<HashMap<i64, u64>, Error> {
    let (first, last) = period_bounds(year, month);
    let (member, of) = if albums {
        (
            "DISTINCT r.tile_key AS member, heard.recording_id",
            "CROSS JOIN release r ON r.id=t.release_id
             WHERE t.filed_title IS NOT NULL AND r.tile_key IS NOT NULL",
        )
    } else {
        ("t.id AS member", "WHERE t.listed=1")
    };
    let sql = format!(
        "WITH heard AS MATERIALIZED (
           SELECT recording_id,count(*) AS n FROM play_event INDEXED BY counted_date
           WHERE listener_id=(SELECT min(id) FROM listener) AND counts=1 AND excluded=0
             AND local_date_ymd BETWEEN ?1 AND ?2 AND recording_id IS NOT NULL
           GROUP BY recording_id
         ), members AS (
           SELECT {member}, n FROM heard
           CROSS JOIN track t INDEXED BY track_recording ON t.recording_id IN (
             SELECT heard.recording_id
             WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id=heard.recording_id)
             UNION ALL
             SELECT entity_id FROM entity_successor INDEXED BY entity_successor_successor
             WHERE successor_id=heard.recording_id AND kind='recording')
           {of}
         )
         SELECT member,sum(n) AS plays FROM members GROUP BY member HAVING sum(n)>=?3"
    );
    Ok(connection
        .prepare_cached(&sql)?
        .query_map((first, last, minimum), |r| {
            Ok((r.get("member")?, r.get::<_, i64>("plays")? as u64))
        })?
        .collect::<Result<_, _>>()?)
}

pub(super) fn members(
    connection: &Connection,
    kind: &ListKind,
    predicate: &Predicate,
    now_ms: i64,
) -> Result<HashSet<i64>, Error> {
    let albums = *kind == ListKind::Albums;
    match predicate {
        Predicate::Released {
            from_year,
            through_year,
        } => keys(
            connection,
            if albums {
                "SELECT tile_key FROM release WHERE listed=1 AND sort_year BETWEEN ?1 AND ?2"
            } else {
                "SELECT id FROM track WHERE listed=1 AND album_year BETWEEN ?1 AND ?2"
            },
            &[from_year, through_year],
        ),
        Predicate::Plays { at_least, at_most } => keys(
            connection,
            if albums {
                "SELECT tile_key FROM release WHERE listed=1 AND plays BETWEEN ?1 AND ?2"
            } else {
                "SELECT id FROM track WHERE listed=1 AND coalesce(plays,0) BETWEEN ?1 AND ?2"
            },
            &[&at_least.unwrap_or(0), &at_most.map_or(i64::MAX, i64::from)],
        ),
        Predicate::RatedAtLeast { rating } => {
            history_members(connection, albums, "rating >= ?1", &[&i64::from(*rating)])
        }
        Predicate::PlayedWithin { days } => history_members(
            connection,
            albums,
            "last_played_at_ms BETWEEN ?1 AND ?2",
            &[&since(now_ms, *days), &now_ms],
        ),
        Predicate::AddedWithin { days } => keys(
            connection,
            if albums {
                ALBUM_ADDED_WITHIN
            } else {
                "SELECT id FROM track WHERE display_added_at_ms BETWEEN ?1 AND ?2"
            },
            &[&since(now_ms, *days), &now_ms],
        ),
        Predicate::OfKind { kind } => keys(
            connection,
            if albums {
                "SELECT r.tile_key FROM release r
                 JOIN release_group rg ON rg.id = r.release_group_id
                 WHERE r.listed = 1 AND rg.display_primary_type = ?1"
            } else {
                "SELECT t.id FROM track t JOIN release r ON r.id = t.release_id
                 JOIN release_group rg ON rg.id = r.release_group_id
                 WHERE rg.display_primary_type = ?1"
            },
            &[&kind_name(*kind)],
        ),
        Predicate::Artists { artist_ids } => {
            let ids = canonical_keys(connection, "artist", artist_ids.iter().map(|&id| id.into()))?;
            let sql = if albums {
                format!(
                    "SELECT tile_key FROM release WHERE listed = 1
                         AND display_artist_credit_id IN ({CREDITS})"
                )
            } else {
                format!(
                    "SELECT t.id FROM track t LEFT JOIN release r ON r.id = t.release_id
                         WHERE t.display_artist_credit_id IN ({CREDITS})
                            OR r.display_artist_credit_id IN ({CREDITS})"
                )
            };
            keys(connection, &sql, &[&serde_json::to_string(&ids)?])
        }
        Predicate::Albums { albums: refs } => {
            let (groups, releases) = album_keys(connection, refs)?;
            let sql = if albums {
                "SELECT tile_key FROM release WHERE tile_key IS NOT NULL AND
                 (release_group_id IN (SELECT value FROM json_each(?1))
                  OR id IN (SELECT value FROM json_each(?2)))"
            } else {
                "SELECT id FROM track WHERE release_id IN (
                   SELECT id FROM release
                   WHERE release_group_id IN (SELECT value FROM json_each(?1))
                   UNION ALL SELECT value FROM json_each(?2)
                   UNION ALL SELECT entity_id FROM entity_successor WHERE kind = 'release'
                     AND successor_id IN (SELECT value FROM json_each(?2)))"
            };
            keys(connection, sql, &[&groups, &releases])
        }
        Predicate::NoRecord => keys(
            connection,
            "SELECT id FROM track WHERE release_id IS NULL",
            &[],
        ),
        Predicate::Tracks { track_ids } => {
            let named = canonical_keys(connection, "track", track_ids.iter().map(|&id| id.into()))?;
            keys(
                connection,
                "SELECT coalesce((
                   SELECT min(copy.id) FROM track copy
                   JOIN release edition ON edition.id = copy.release_id
                   WHERE t.listed = 0 AND copy.recording_id = t.recording_id AND copy.listed = 1
                     AND edition.release_group_id = r.release_group_id
                 ), t.id)
                 FROM track t LEFT JOIN release r ON r.id = t.release_id
                 WHERE t.id IN (SELECT value FROM json_each(?1)) AND t.filed_title IS NOT NULL",
                &[&serde_json::to_string(&named)?],
            )
        }
        _ => Err(Error::Invalid("not a predicate that narrows")),
    }
}

pub(super) fn text_members(
    connection: &Connection,
    kind: &ListKind,
    needle: &str,
) -> Result<HashSet<i64>, Error> {
    if *kind == ListKind::Tracks && needle.chars().count() >= 3 {
        let phrase = format!("\"{}\"", needle.replace('"', "\"\""));
        return keys(
            connection,
            "SELECT rowid FROM search_text WHERE search_text MATCH ?1",
            &[&phrase],
        );
    }
    let sql = match kind {
        ListKind::Artists => {
            "SELECT id, display_name, display_sort_name FROM artist WHERE listed = 1"
        }
        ListKind::Albums => {
            "SELECT r.tile_key, r.display_title, ac.display_text, a.display_name
             FROM release r
             LEFT JOIN artist_credit ac ON ac.id = r.display_artist_credit_id
             LEFT JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id
             LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
             LEFT JOIN artist a ON a.id = coalesce(sa.successor_id, acn.artist_id)
             WHERE r.listed = 1"
        }
        ListKind::Tracks => "SELECT rowid, title, artist, album FROM search_text",
        // A plan is of a kind this server knows.
        ListKind::Unrecognized(_) => return Ok(HashSet::new()),
    };
    let mut found = HashSet::new();
    let mut statement = connection.prepare_cached(sql)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let key: i64 = row.get(0)?;
        if found.contains(&key) {
            continue;
        }
        for col in 1..row.as_ref().column_count() {
            if row
                .get::<_, Option<String>>(col)?
                .is_some_and(|s| super::fold::matches(&s, needle))
            {
                found.insert(key);
                break;
            }
        }
    }
    Ok(found)
}

// `(added_at_ms IS NULL) = 0` matches the leading expression column of covering
// index `album_added` so SQLite range-seeks `added_at_ms` instead of scanning
// every listed release.
const ALBUM_ADDED_WITHIN: &str = "SELECT tile_key FROM release
    WHERE listed = 1 AND (added_at_ms IS NULL) = 0 AND added_at_ms BETWEEN ?1 AND ?2";

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI32, Ordering};

    use ritornel_store::{SystemClock, migrate};
    use rusqlite::StatementStatus::VmStep;
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use rusqlite::{Connection, types::Value};

    use super::ALBUM_ADDED_WITHIN;

    #[test]
    fn artist_totals_use_counted_library_credits() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE listener(id);
             CREATE TABLE artist(id,listed);
             CREATE TABLE heard_artist(id,artist_id,library_artist_id);
             CREATE TABLE play_event_artist(heard_artist_id,play_event_id,listener_id,
                 counted,local_date_ymd);
             INSERT INTO listener VALUES(1),(2);
             INSERT INTO artist VALUES(1,1),(2,1),(3,1),(4,0);
             INSERT INTO heard_artist VALUES(11,1,NULL),(12,2,NULL),(13,NULL,3),(14,4,NULL);
             INSERT INTO play_event_artist VALUES
               (11,1,1,1,20241031),(11,2,1,1,20241101),(12,2,1,1,20241101),
               (11,3,1,1,NULL),(11,4,1,0,20241102),(11,5,2,1,20241102),
               (13,6,1,1,20241102),(14,7,1,1,20241102);",
        )
        .unwrap();
        assert_eq!(
            super::artist_plays(&conn, None).unwrap(),
            [(1, 3), (2, 1), (3, 0)].into()
        );
        let dates = super::period_bounds(2024, Some(11));
        assert_eq!(
            super::artist_plays(&conn, Some(dates)).unwrap(),
            [(1, 1), (2, 1), (3, 0)].into()
        );
    }

    #[test]
    fn period_counts_each_recording_once_per_tile() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE listener(id);
             CREATE TABLE entity_successor(entity_id,successor_id,kind);
             CREATE TABLE release(id,tile_key,listed,display_year,sort_year);
             CREATE TABLE track(id,release_id,recording_id,filed_title,listed,album_year);
             CREATE TABLE play_event(recording_id,listener_id,counts,excluded,local_date_ymd);
             CREATE INDEX counted_date ON play_event(listener_id,local_date_ymd);
             CREATE INDEX track_recording ON track(recording_id);
             CREATE INDEX entity_successor_successor ON entity_successor(successor_id);
             INSERT INTO listener VALUES(1);
             INSERT INTO release VALUES (1,10,0,1975,1975),(2,10,1,2011,1975),(3,-3,1,2020,2020);
             INSERT INTO entity_successor VALUES (11,12,'recording');
             INSERT INTO track VALUES (1,1,11,'first',0,1975),(2,2,12,'next',1,1975),
                (3,3,12,'also',1,2020),(4,3,13,'another',1,2020);
             INSERT INTO play_event VALUES (12,1,1,0,20241101),(12,1,1,0,20241130),
                 (12,1,1,0,20241201),(12,1,1,0,NULL),(12,1,1,1,20241102),
                 (12,1,0,0,20241105),(12,2,1,0,20241105),(13,1,1,0,20241115);",
        )
        .unwrap();
        let counts = super::period_plays(&conn, true, 2024, Some(11), 1).unwrap();
        assert_eq!(counts, [(10, 2), (-3, 3)].into());
        assert_eq!(
            super::period_plays(&conn, false, 2024, Some(11), 2).unwrap(),
            [(2, 2), (3, 2)].into()
        );
    }

    /// `songs` songs, each on a record of its own. The first forty were heard in
    /// May 2024, one to four times, and the files of every third are of a
    /// recording merged into the one that was heard.
    fn library_of(songs: i64) -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate::run(&mut conn, migrate::LIBRARY, &SystemClock).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO listener (id, public_uuid, name, rev) VALUES (1, randomblob(16), 'one', 1);
             CREATE TEMP TABLE song AS
               WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM n WHERE id < {songs})
               SELECT id, printf('%05d', id) AS name FROM n;
             INSERT INTO release (id, public_uuid, release_group_id, tile_key, listed, rev)
             SELECT id, randomblob(16), id, id, 1, 1 FROM song;
             INSERT INTO track (id, public_uuid, recording_id, release_id, filed_title, listed, rev)
             SELECT id, randomblob(16), iif(id % 3 = 0, 100000 + id, id), id, name, 1, 1 FROM song;
             INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
             SELECT 100000 + id, 'recording', id, 1 FROM song WHERE id % 3 = 0;
             INSERT INTO play_event (public_uuid, listener_id, recording_id, time_anchor,
                                     clock_basis, zone_basis, local_date_ymd, calendar_basis,
                                     evidence_class, outcome, counts, count_basis,
                                     play_rule_version, grouper_version, is_ours, rev)
             SELECT randomblob(16), 1, song.id, 'start', 'source_utc', 'none', 20240501, 'offset',
                    'observed', 'listened', 1, 'source_verdict', 2, 7, 0, 1
             FROM song JOIN json_each('[0,1,2,3]') nth ON nth.value <= song.id % 4
             WHERE song.id <= 40;"
        ))
        .unwrap();
        conn
    }

    #[test]
    fn period_costs_what_was_heard_and_not_the_whole_library() {
        let due = (1..=40).map(|id| (id, 1 + id as u64 % 4)).collect();
        let steps = [100, 5_000].map(|songs| {
            let mut conn = library_of(songs);
            let steps = Arc::new(AtomicI32::new(0));
            let counted = Arc::clone(&steps);
            let profile = move |event: TraceEvent<'_>| {
                if let TraceEvent::Profile(statement, _) = event {
                    counted.fetch_add(statement.get_status(VmStep), Ordering::Relaxed);
                }
            };
            conn.trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(profile))
                .unwrap();
            for albums in [true, false] {
                let plays = super::period_plays(&conn, albums, 2024, Some(5), 1).unwrap();
                assert_eq!(plays, due, "albums: {albums}, of {songs} songs");
            }
            steps.load(Ordering::Relaxed)
        });
        assert!(steps[1] < steps[0] * 2, "{steps:?}");
    }

    #[test]
    fn release_filter_follows_the_tile_when_editions_are_expanded() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE release(tile_key,listed,display_year,sort_year);
             CREATE TABLE track(id,listed,album_year);
             INSERT INTO release VALUES (10,1,2011,1975);
             INSERT INTO track VALUES (2,1,1975);",
        )
        .unwrap();
        let released = |kind, year| {
            super::members(
                &conn,
                &kind,
                &super::Predicate::Released {
                    from_year: year,
                    through_year: year,
                },
                0,
            )
            .unwrap()
        };
        assert_eq!(released(super::ListKind::Albums, 1975), [10].into());
        assert_eq!(released(super::ListKind::Tracks, 1975), [2].into());
        assert!(released(super::ListKind::Tracks, 2011).is_empty());
        conn.execute_batch(
            "UPDATE release SET tile_key=-2, sort_year=display_year;
             UPDATE track SET album_year=2011;",
        )
        .unwrap();
        assert_eq!(released(super::ListKind::Albums, 2011), [-2].into());
        assert_eq!(released(super::ListKind::Tracks, 2011), [2].into());
        assert!(released(super::ListKind::Tracks, 1975).is_empty());
    }

    #[test]
    fn album_added_within_uses_covering_index() {
        #[derive(Debug)]
        struct ZeroClock;
        impl ritornel_store::Clock for ZeroClock {
            fn now_ms(&self) -> i64 {
                0
            }
        }
        let mut conn = Connection::open_in_memory().unwrap();
        ritornel_store::migrate::run(&mut conn, ritornel_store::migrate::LIBRARY, &ZeroClock)
            .unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO release
               (id, public_uuid, release_group_id, tile_key, listed, added_at_ms, rev)
             SELECT 30000 + n, randomblob(16), 20000 + n, 20000 + n, 1, 1000 + n, 1 FROM seq;",
        )
        .unwrap();
        for analyzed in [false, true] {
            if analyzed {
                conn.execute_batch("ANALYZE").unwrap();
            }
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {ALBUM_ADDED_WITHIN}"))
                .unwrap();
            let params = vec![Value::Null; stmt.parameter_count()];
            let steps: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(params), |row| row.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                steps
                    .iter()
                    .any(|s| s.contains("COVERING INDEX album_added")),
                "album_added covering index unused (analyzed={analyzed}): {steps:?}"
            );
        }
    }
}
