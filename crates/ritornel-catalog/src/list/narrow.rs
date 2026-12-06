//! What a filter narrows a list to by what is known of its songs and
//! records: their ratings, their plays, when they came, what kind they are,
//! and sets of them.

use std::collections::{HashMap, HashSet};

use ritornel_contract::{AlbumRef, Id, MAX_FILTER_IDS, Predicate, RecordType};
use rusqlite::{Connection, ToSql};

use super::{ListError, reached};
use crate::Error;

const DAY_MS: i64 = 86_400_000;

/// Refuses a figure or a set no list takes.
pub(super) fn check(predicate: &Predicate) -> Result<(), ListError> {
    let refused = match predicate {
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

/// The canonical keys of the rows of `table` with these public IDs, as a JSON
/// array for `json_each`, following `entity_successor`.
fn keys_json(
    connection: &Connection,
    table: &str,
    ids: impl Iterator<Item = Id>,
) -> Result<String, Error> {
    let mut keys: Vec<i64> = Vec::new();
    for id in ids {
        if let Some(key) = super::canonical_id(connection, table, id)? {
            keys.push(key);
        }
    }
    Ok(serde_json::to_string(&keys)?)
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
        keys_json(connection, "release_group", groups)?,
        keys_json(connection, "release", releases)?,
    ))
}

/// The credits that name any of the artists in the JSON array `?1`.
const CREDITS: &str = "SELECT acn.artist_credit_id FROM artist_credit_name acn
     LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
     WHERE coalesce(sa.successor_id, acn.artist_id) IN (SELECT value FROM json_each(?1))";

/// A song by its key, with the release it is on.
type Found = (i64, Option<i64>);

fn found(connection: &Connection, sql: &str, with: &[&dyn ToSql]) -> Result<Vec<Found>, Error> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map(with, |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The songs a predicate holds of. What is said or heard of a song says
/// something of its record, so for that a song is only one a file reaches:
/// the rest are narrowed again by whoever asked.
fn songs(connection: &Connection, predicate: &Predicate, now_ms: i64) -> Result<Vec<Found>, Error> {
    match predicate {
        Predicate::RatedAtLeast { rating } => {
            let rated = ritornel_store::ratings::rated_at_least(connection, i64::from(*rating))?;
            let keys = serde_json::to_string(&rated)?;
            found(
                connection,
                concat!(
                    "SELECT ta.id, ta.release_id FROM track ta
                     LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
                     WHERE coalesce(sr.successor_id, ta.recording_id)
                           IN (SELECT value FROM json_each(?1))
                       AND NOT EXISTS (
                         SELECT 1 FROM entity_successor WHERE entity_id = ta.id
                       ) AND ",
                    reached!("ta")
                ),
                &[&keys],
            )
        }
        Predicate::AddedWithin { days } => found(
            connection,
            "SELECT id, release_id FROM track
             WHERE display_added_at_ms >= ?1 AND display_added_at_ms <= ?2",
            &[&since(now_ms, *days), &now_ms],
        ),
        Predicate::PlayedWithin { days } => {
            // Never decide from plays a rebuild has half derived.
            ritornel_store::HistorySnapshotToken::take(connection)?;
            found(
                connection,
                concat!(
                    "SELECT ta.id, ta.release_id FROM track ta
                     LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
                     WHERE coalesce(sr.successor_id, ta.recording_id) IN (
                       SELECT coalesce(sr_pe.successor_id, pe.recording_id)
                       FROM play_event pe
                       LEFT JOIN entity_successor sr_pe ON sr_pe.entity_id = pe.recording_id
                       WHERE pe.listener_id = (SELECT min(id) FROM listener)
                         AND pe.counts = 1 AND pe.excluded = 0
                         AND pe.event_at_utc_ms >= ?1 AND pe.event_at_utc_ms <= ?2)
                       AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id)
                       AND ",
                    reached!("ta")
                ),
                &[&since(now_ms, *days), &now_ms],
            )
        }
        Predicate::OfKind { kind } => found(
            connection,
            "SELECT ta.id, ta.release_id FROM track ta
             JOIN release r ON r.id = ta.release_id
             JOIN release_group rg ON rg.id = r.release_group_id
             WHERE rg.display_primary_type = ?1",
            &[&kind_name(*kind)],
        ),
        Predicate::Artists { artist_ids } => {
            let keys = keys_json(connection, "artist", artist_ids.iter().map(|&id| id.into()))?;
            found(
                connection,
                &format!(
                    "SELECT ta.id, ta.release_id FROM track ta
                     LEFT JOIN release r ON r.id = ta.release_id
                     WHERE ta.display_artist_credit_id IN ({CREDITS})
                        OR r.display_artist_credit_id IN ({CREDITS})"
                ),
                &[&keys],
            )
        }
        Predicate::Albums { albums } => {
            let (groups, releases) = album_keys(connection, albums)?;
            found(
                connection,
                "SELECT ta.id, ta.release_id FROM track ta
                 JOIN release r ON r.id = ta.release_id
                 LEFT JOIN entity_successor srel ON srel.entity_id = r.id
                 WHERE r.release_group_id IN (SELECT value FROM json_each(?1))
                    OR coalesce(srel.successor_id, r.id) IN (SELECT value FROM json_each(?2))",
                &[&groups, &releases],
            )
        }
        Predicate::Tracks { track_ids } => {
            let keys = keys_json(connection, "track", track_ids.iter().map(|&id| id.into()))?;
            found(
                connection,
                "SELECT id, release_id FROM track
                 WHERE id IN (SELECT value FROM json_each(?1))",
                &[&keys],
            )
        }
        Predicate::ByArtist { .. }
        | Predicate::WithArtist { .. }
        | Predicate::NoRecord
        | Predicate::All { .. } => Err(Error::Invalid("not a predicate that narrows")),
    }
}

/// The songs every one of the predicates holds of. `None` when there are no
/// predicates.
pub(super) fn songs_of(
    connection: &Connection,
    predicates: &[Predicate],
    now_ms: i64,
) -> Result<Option<HashSet<i64>>, Error> {
    let mut held: Option<HashSet<i64>> = None;
    for predicate in predicates {
        let next = songs(connection, predicate, now_ms)?
            .into_iter()
            .map(|(song, _)| song);
        held = Some(match held {
            Some(before) => next.filter(|song| before.contains(song)).collect(),
            None => next.collect(),
        });
    }
    Ok(held)
}

/// What a record is told by, to a predicate about it.
pub(super) struct Record<'a> {
    /// Its release group.
    pub(super) group: i64,
    /// The release its tile shows.
    pub(super) shown: i64,
    /// Every release the tile stands for.
    pub(super) releases: &'a [i64],
    /// Its kind, as stored.
    pub(super) kind: Option<&'a str>,
    /// When it came into the library.
    pub(super) added: Option<i64>,
}

/// One predicate worked out, to ask of each record.
pub(super) enum Records {
    /// Any of its releases is one of these.
    Any(HashSet<i64>),
    /// The release shown is one of these.
    Shown(HashSet<i64>),
    /// Its group or any of its releases is one of these.
    Set(HashSet<i64>, HashSet<i64>),
    /// It is of this kind.
    Kind(&'static str),
    /// It came within `[since, until]`.
    Added(i64, i64),
}

impl Records {
    pub(super) fn of(
        connection: &Connection,
        predicate: &Predicate,
        now_ms: i64,
    ) -> Result<Self, Error> {
        Ok(match predicate {
            Predicate::OfKind { kind } => Self::Kind(kind_name(*kind)),
            Predicate::AddedWithin { days } => Self::Added(since(now_ms, *days), now_ms),
            Predicate::Albums { albums } => {
                let (groups, releases) = album_keys(connection, albums)?;
                Self::Set(
                    serde_json::from_str(&groups)?,
                    serde_json::from_str(&releases)?,
                )
            }
            Predicate::Artists { artist_ids } => {
                let keys = keys_json(connection, "artist", artist_ids.iter().map(|&id| id.into()))?;
                let mut statement = connection.prepare(&format!(
                    "SELECT id FROM release WHERE display_artist_credit_id IN ({CREDITS})"
                ))?;
                let rows = statement.query_map([keys], |row| row.get(0))?;
                Self::Shown(rows.collect::<Result<_, _>>()?)
            }
            _ => Self::Any(
                songs(connection, predicate, now_ms)?
                    .into_iter()
                    .filter_map(|(_, release)| release)
                    .collect(),
            ),
        })
    }

    pub(super) fn holds(&self, record: &Record<'_>) -> bool {
        match self {
            Self::Any(releases) => record.releases.iter().any(|one| releases.contains(one)),
            Self::Shown(releases) => releases.contains(&record.shown),
            Self::Set(groups, releases) => {
                groups.contains(&record.group)
                    || record.releases.iter().any(|one| releases.contains(one))
            }
            Self::Kind(kind) => record.kind == Some(kind),
            Self::Added(since, until) => {
                record.added.is_some_and(|at| at >= *since && at <= *until)
            }
        }
    }
}

/// How many plays of each canonical recording count.
pub(super) fn plays(connection: &Connection) -> Result<HashMap<i64, u64>, Error> {
    // Never sort from plays a rebuild has half derived.
    ritornel_store::HistorySnapshotToken::take(connection)?;
    let mut statement = connection.prepare(
        "SELECT coalesce(sr.successor_id, pe.recording_id) AS rec, count(*)
         FROM play_event pe
         LEFT JOIN entity_successor sr ON sr.entity_id = pe.recording_id
         WHERE pe.listener_id = (SELECT min(id) FROM listener)
           AND pe.counts = 1
           AND pe.excluded = 0
           AND pe.recording_id IS NOT NULL
         GROUP BY rec",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get(0)?,
            u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The recordings with plays on each release.
pub(super) fn played_on(
    connection: &Connection,
    plays: &HashMap<i64, u64>,
) -> Result<HashMap<i64, Vec<i64>>, Error> {
    let mut on: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut statement = connection.prepare(concat!(
        "SELECT DISTINCT ta.release_id, coalesce(sr.successor_id, ta.recording_id)
         FROM track ta
         LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
         WHERE ta.release_id IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id) AND ",
        reached!("ta")
    ))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let recording: i64 = row.get(1)?;
        if plays.contains_key(&recording) {
            on.entry(row.get(0)?).or_default().push(recording);
        }
    }
    Ok(on)
}
