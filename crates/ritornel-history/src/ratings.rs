//! The listener's stars and loves, as they stand for each recording. See
//! "Ratings and loves" in docs/internals/schema.md: a row is never changed, the
//! newest row of each kind from each source is that source's answer, what
//! is said here names a recording, and what a service reports names a
//! source item and reaches a recording through its current assignment.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension};

use crate::{Error, Id, WriteRequest, Written};

/// What stands for one recording.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Said {
    /// The listener's stars, said here: 0 to 100, ten to the half star.
    pub rating: Option<i64>,
    /// Whether some source's newest love of it stands.
    pub loved: bool,
}

/// What stands for each of `recordings`, by their canonical keys. One
/// nothing is said of is left out.
pub fn said(connection: &Connection, recordings: &[i64]) -> Result<HashMap<i64, Said>, Error> {
    let wanted: HashSet<i64> = recordings.iter().copied().collect();
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    said_where(connection, |recording| wanted.contains(&recording))
}

/// The recordings, by their canonical keys, whose stars are at least
/// `rating`.
pub fn rated_at_least(connection: &Connection, rating: i64) -> Result<Vec<i64>, Error> {
    Ok(said_where(connection, |_| true)?
        .into_iter()
        .filter(|(_, said)| said.rating.is_some_and(|stars| stars >= rating))
        .map(|(recording, _)| recording)
        .collect())
}

/// What stands for each recording that is wanted.
fn said_where(
    connection: &Connection,
    wanted: impl Fn(i64) -> bool,
) -> Result<HashMap<i64, Said>, Error> {
    let mut found: HashMap<i64, Said> = HashMap::new();
    // Every row of the listener's that reaches a recording, in the order
    // they were said, so that the last seen of each source and subject is
    // its answer. The table is small: one row for each thing said.
    let mut statement = connection.prepare_cached(
        "SELECT lr.kind,
                coalesce(sra.successor_id, a.recording_id, srr.successor_id, lr.recording_id),
                coalesce(lr.endpoint_id, -1),
                coalesce(lr.source_item_id, -lr.recording_id), lr.value, lr.cleared
         FROM listener_rating lr
         LEFT JOIN assignment a ON a.source_item_id = lr.source_item_id
                               AND a.superseded_at_ms IS NULL
         LEFT JOIN entity_successor sra ON sra.entity_id = a.recording_id
         LEFT JOIN entity_successor srr ON srr.entity_id = lr.recording_id
         WHERE lr.listener_id = (SELECT min(id) FROM listener)
         ORDER BY lr.id",
    )?;
    let mut rows = statement.query([])?;
    let mut loves: HashMap<(i64, i64, i64), bool> = HashMap::new();
    while let Some(row) = rows.next()? {
        let Some(recording) = row.get::<_, Option<i64>>(1)? else {
            continue;
        };
        if !wanted(recording) {
            continue;
        }
        let kind: String = row.get(0)?;
        let (source, subject): (i64, i64) = (row.get(2)?, row.get(3)?);
        let cleared: bool = row.get(5)?;
        match kind.as_str() {
            // Stars are said here, of the song: the newest of them, on the
            // recording or on one merged into it, stands.
            "rating" if source < 0 => {
                let value: Option<i64> = row.get(4)?;
                found.entry(recording).or_default().rating = value.filter(|_| !cleared);
            }
            "love" => {
                loves.insert((recording, source, subject), cleared);
            }
            _ => {}
        }
    }
    for ((recording, _, _), cleared) in loves {
        if !cleared {
            found.entry(recording).or_default().loved = true;
        }
    }
    Ok(found)
}

impl crate::History<'_> {
    /// Gives a recording the listener's stars, or takes them away: a new
    /// row, as a rating is never changed. `answer` is given the write's
    /// revision and the recording as it is now, one merged since being
    /// named by the one it was merged into, and returns what the command
    /// answers with.
    pub fn set_rating<F>(
        &self,
        request: WriteRequest,
        recording: Id,
        value: Option<u32>,
        answer: F,
    ) -> Result<Written, Error>
    where
        F: FnOnce(i64, Id) -> String + Send + 'static,
    {
        if value.is_some_and(|value| value > ritornel_contract::MAX_RATING) {
            return Err(Error::Invalid("a rating is 0 to 100"));
        }
        let (actor, session) = request.actor();
        self.write(request, move |write| {
            write.mark_non_catalog();
            let connection = write.connection();
            let found: Option<(i64, [u8; 16])> = connection
                .query_row(
                    "SELECT r.id, c.public_id FROM recording r
                     LEFT JOIN entity_successor s ON s.entity_id = r.id
                     JOIN recording c ON c.id = coalesce(s.successor_id, r.id)
                     WHERE r.public_id = ?1",
                    [recording.as_bytes()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((key, now_id)) = found else {
                return Err(Error::NotFound("no such recording"));
            };
            let listener: Option<i64> =
                connection.query_row("SELECT min(id) FROM listener", [], |row| row.get(0))?;
            let listener = listener.ok_or(Error::Invalid("the library has no listener"))?;
            connection.execute(
                "INSERT INTO listener_rating
                   (listener_id, recording_id, kind, value, cleared, actor_kind, actor_session_pid,
                    rated_at_ms, rev)
                 VALUES (?1, ?2, 'rating', ?3, ?4, ?5, ?6, ?7, ?8)",
                rusqlite::params![
                    listener,
                    key,
                    value,
                    value.is_none(),
                    actor,
                    session,
                    write.now_ms(),
                    write.rev(),
                ],
            )?;
            Ok(answer(write.rev(), Id::from_bytes(now_id)))
        })
    }
}
