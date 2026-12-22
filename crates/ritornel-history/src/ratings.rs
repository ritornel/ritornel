//! The listener's stars and loves, as they stand for each recording. See
//! "Ratings and loves" in docs/internals/schema.md: a row is never changed, the
//! newest row of each kind from each source is that source's answer, what
//! is said here names a recording, and what a service reports names a
//! source item and reaches a recording through its current assignment.

use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::OptionalExtension;

pub use ritornel_store::ratings::Said;

use crate::{Error, Id, WriteRequest, Written};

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
        let scoped = request
            .scoped(WriteScope::NonCatalog, InvalidationSet::RATINGS)
            .search_when_marked();
        self.write(scoped, move |write| {
            let connection = write.connection();
            let found: Option<(i64, i64, [u8; 16])> = connection
                .query_row(
                    "SELECT r.id, c.id, c.public_uuid FROM recording r
                     LEFT JOIN entity_successor s ON s.entity_id = r.id
                     JOIN recording c ON c.id = coalesce(s.successor_id, r.id)
                     WHERE r.public_uuid = ?1",
                    [recording.as_bytes()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((key, canonical_key, now_id)) = found else {
                return Err(Error::NotFound("no such recording"));
            };
            let listener: Option<i64> =
                connection.query_row("SELECT min(id) FROM listener", [], |row| row.get(0))?;
            let listener = listener.ok_or(Error::Invalid("the library has no listener"))?;
            connection.execute(
                "INSERT INTO listener_rating
                   (listener_id, recording_id, kind, value, cleared, actor_kind, actor_session_uuid,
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
            connection.execute(
                "UPDATE library_meta SET history_input_revision = ?1 WHERE id = 1",
                [write.rev()],
            )?;
            crate::totals::sync_for_recordings(
                connection,
                write.rev(),
                listener,
                &[canonical_key],
            )?;
            Ok(answer(write.rev(), Id::from_bytes(now_id)))
        })
    }
}
