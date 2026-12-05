//! The listener's stars and loves, as they stand for each recording. See
//! "Ratings and loves" in docs/internals/schema.md: a row is never changed, the
//! newest row of each kind from each source is that source's answer, what
//! is said here names a recording, and what a service reports names a
//! source item and reaches a recording through its current assignment.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension};

use crate::{Error, Id, LibraryStore, WriteRequest, Written};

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
pub(crate) fn said(
    connection: &Connection,
    recordings: &[i64],
) -> Result<HashMap<i64, Said>, Error> {
    let wanted: HashSet<i64> = recordings.iter().copied().collect();
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    said_where(connection, |recording| wanted.contains(&recording))
}

/// The recordings, by their canonical keys, whose stars are at least
/// `rating`.
pub(crate) fn rated_at_least(connection: &Connection, rating: i64) -> Result<Vec<i64>, Error> {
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

impl LibraryStore {
    /// What stands for the recording of each of `recordings`, by their
    /// canonical keys.
    #[cfg(test)]
    pub(crate) fn said_of(&self, recordings: Vec<i64>) -> Result<HashMap<i64, Said>, Error> {
        self.read(move |connection| said(connection, &recordings))
    }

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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::testing::{CountingEntropy, FixedClock};
    use crate::{Command, Fingerprint, ServerStore, SubjectKind};

    fn library() -> (LibraryStore, Vec<(i64, Id)>) {
        let clock = Arc::new(FixedClock::at(1_794_776_400_000));
        let entropy = Arc::new(CountingEntropy::default());
        let server = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let (library, _) = LibraryStore::create_in_memory(
            &identity,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            clock,
            entropy,
        )
        .unwrap();
        server.claim_library(library.library_id()).unwrap();
        server.add_root("music", "/invented/music").unwrap();
        let (tracks, _) = crate::playback::tests::catalog(
            &library,
            identity.server_id,
            &crate::playback::tests::ALBUM,
        );
        let recordings = tracks
            .iter()
            .map(|track| {
                let shown = library.track(*track).unwrap().unwrap();
                let id = shown.recording.unwrap();
                let key = library
                    .read(move |connection| {
                        Ok(connection.query_row(
                            "SELECT id FROM recording WHERE public_id = ?1",
                            [id.as_bytes()],
                            |row| row.get::<_, i64>(0),
                        )?)
                    })
                    .unwrap();
                (key, id)
            })
            .collect();
        (library, recordings)
    }

    fn rate(library: &LibraryStore, key: u8, recording: Id, value: Option<u32>) -> Written {
        library
            .set_rating(
                WriteRequest {
                    method: "ratings.set",
                    command: Some(Command {
                        id: Id::from_bytes([key; 16]),
                        fingerprint: Fingerprint::of("ratings.set", &[key]),
                    }),
                    client: None,
                },
                recording,
                value,
                |rev, _| rev.to_string(),
            )
            .unwrap()
    }

    #[test]
    fn the_newest_stars_stand_and_taking_them_away_leaves_none() {
        let (library, recordings) = library();
        let [(first, first_id), (second, second_id), ..] = recordings[..] else {
            panic!("the album has four tracks");
        };
        assert!(library.said_of(vec![first]).unwrap().is_empty());
        rate(&library, 1, first_id, Some(60));
        rate(&library, 2, first_id, Some(100));
        rate(&library, 3, second_id, Some(40));
        let said = library.said_of(vec![first, second]).unwrap();
        assert_eq!(said[&first].rating, Some(100));
        assert_eq!(said[&second].rating, Some(40));
        assert!(!said[&first].loved);

        rate(&library, 4, first_id, None);
        let said = library.said_of(vec![first, second]).unwrap();
        assert_eq!(said[&first].rating, None);
        assert_eq!(said[&second].rating, Some(40));
    }

    #[test]
    fn a_rating_sent_again_is_answered_from_its_receipt_and_one_out_of_range_is_refused() {
        let (library, recordings) = library();
        let (key, id) = recordings[0];
        let first = rate(&library, 9, id, Some(80));
        let again = rate(&library, 9, id, Some(80));
        assert!(again.replayed);
        assert_eq!(again.result_json, first.result_json);
        assert_eq!(library.said_of(vec![key]).unwrap()[&key].rating, Some(80));
        let refused = library.set_rating(
            WriteRequest {
                method: "ratings.set",
                command: None,
                client: None,
            },
            id,
            Some(101),
            |rev, _| rev.to_string(),
        );
        assert!(matches!(refused, Err(Error::Invalid(_))));
        let unknown = library.set_rating(
            WriteRequest {
                method: "ratings.set",
                command: None,
                client: None,
            },
            Id::from_bytes([0xee; 16]),
            Some(20),
            |rev, _| rev.to_string(),
        );
        assert!(matches!(unknown, Err(Error::NotFound(_))));
    }

    /// A library brought from schema 9, with ratings in it, to this one.
    #[test]
    fn a_library_from_before_servers_were_attributed_keeps_its_ratings_and_takes_a_servers() {
        let scratch = crate::testing::Scratch::new();
        let path = scratch.path().join("library.db");
        let clock = Arc::new(FixedClock::at(1_794_780_000_000));
        let mut connection = rusqlite::Connection::open(&path).unwrap();
        crate::testing::library_at_schema_nine(&mut connection);
        drop(connection);
        let library = LibraryStore::open(
            &path,
            Id::from_bytes([0x01; 16]),
            clock,
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        assert_eq!(library.schema_version(), crate::LIBRARY_SCHEMA_VERSION);
        let (rec1, rec2) = (8 + 2, 2 * 8 + 2);
        let said = library.said_of(vec![rec1, rec2]).unwrap();
        assert_eq!((said[&rec1].rating, said[&rec1].loved), (Some(80), true));
        assert_eq!(said[&rec2].rating, None);

        for (kind, value) in [
            (SubjectKind::Person, 20),
            (SubjectKind::Agent, 40),
            (SubjectKind::Server, 60),
        ] {
            let session = Id::from_bytes([0x7c; 16]);
            let request = |method| WriteRequest {
                method,
                command: None,
                client: Some(crate::Client { session, kind }),
            };
            library
                .set_rating(
                    request("ratings.set"),
                    Id::from_bytes([0x42; 16]),
                    Some(value),
                    |_, _| String::new(),
                )
                .unwrap();
            assert_eq!(
                library.said_of(vec![rec2]).unwrap()[&rec2].rating,
                Some(i64::from(value))
            );
            library
                .set_metadata_edit(
                    request("edit.set"),
                    ritornel_domain::library::Kind::Recording,
                    Id::from_bytes([0x42; 16]),
                    "title",
                    &format!("Salt Lantern {value}"),
                )
                .unwrap();
            for (table, session_col) in [
                ("listener_rating", "actor_session_pid"),
                ("curation_decision", "actor_session_uuid"),
            ] {
                let newest: (String, [u8; 16]) = library
                    .read(move |connection| {
                        Ok(connection.query_row(
                            &format!(
                                "SELECT actor_kind, {session_col} FROM {table}
                                 ORDER BY id DESC LIMIT 1"
                            ),
                            [],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )?)
                    })
                    .unwrap();
                assert_eq!(newest, (kind.as_str().to_owned(), [0x7c; 16]), "{table}");
            }
        }
    }

    fn merge_recording(library: &LibraryStore, from: i64, into: i64) {
        library
            .write(
                WriteRequest {
                    method: "test.mergeRecording",
                    command: None,
                    client: None,
                },
                move |write| {
                    write.connection().execute(
                        "INSERT OR REPLACE INTO entity_successor
                           (entity_id, kind, successor_id, rev)
                         VALUES (?1, 'recording', ?2, ?3)",
                        (from, into, write.rev()),
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();
    }

    fn unmerge_recording(library: &LibraryStore, row: i64) {
        library
            .write(
                WriteRequest {
                    method: "test.unmergeRecording",
                    command: None,
                    client: None,
                },
                move |write| {
                    write.connection().execute(
                        "DELETE FROM entity_successor WHERE entity_id = ?1 AND kind = 'recording'",
                        [row],
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();
    }

    #[test]
    fn rating_a_redirected_recording_keeps_the_named_entity_after_undo() {
        let (library, recordings) = library();
        let [(rec_a, id_a), (rec_b, id_b), ..] = recordings[..] else {
            panic!("the album has four tracks");
        };
        // Merge B into A, then rate B while it redirects to A.
        merge_recording(&library, rec_b, rec_a);
        let written = library
            .set_rating(
                WriteRequest {
                    method: "ratings.set",
                    command: None,
                    client: None,
                },
                id_b,
                Some(80),
                |_, canonical| canonical.to_string(),
            )
            .unwrap();
        // The response names the canonical recording A, while the stored row
        // names B.
        assert_eq!(written.result_json, id_a.to_string());
        assert_eq!(
            library.said_of(vec![rec_a]).unwrap()[&rec_a].rating,
            Some(80)
        );

        // Undo the merge: the rating belongs to B (the recording rated), not A.
        unmerge_recording(&library, rec_b);
        let after = library.said_of(vec![rec_a, rec_b]).unwrap();
        assert_eq!(after.get(&rec_a).and_then(|s| s.rating), None);
        assert_eq!(after[&rec_b].rating, Some(80));
    }

    #[test]
    fn competing_ratings_and_clears_across_a_merge_and_its_undo() {
        let (library, recordings) = library();
        let [(rec_a, id_a), (rec_b, id_b), ..] = recordings[..] else {
            panic!("the album has four tracks");
        };

        // 1. Competing ratings before merge: A=60 then B=80 -> merged shows 80.
        rate(&library, 11, id_a, Some(60));
        rate(&library, 12, id_b, Some(80));
        merge_recording(&library, rec_b, rec_a);
        assert_eq!(
            library.said_of(vec![rec_a]).unwrap()[&rec_a].rating,
            Some(80)
        );

        // 2. Rating A while merged (90) beats B's earlier 80; clearing B while
        //    merged beats A's 90 so the merged song shows no stars.
        rate(&library, 13, id_a, Some(90));
        assert_eq!(
            library.said_of(vec![rec_a]).unwrap()[&rec_a].rating,
            Some(90)
        );
        rate(&library, 14, id_b, None);
        assert_eq!(library.said_of(vec![rec_a]).unwrap()[&rec_a].rating, None);

        // 3. Undoing the merge restores A=90 and B=cleared (None).
        unmerge_recording(&library, rec_b);
        let after = library.said_of(vec![rec_a, rec_b]).unwrap();
        assert_eq!(after[&rec_a].rating, Some(90));
        assert_eq!(after[&rec_b].rating, None);

        // 4. Symmetric clear on A while merged: B=40, merge B->A, clear A ->
        //    merged shows None; undo restores A=None, B=40.
        rate(&library, 15, id_b, Some(40));
        merge_recording(&library, rec_b, rec_a);
        assert_eq!(
            library.said_of(vec![rec_a]).unwrap()[&rec_a].rating,
            Some(40)
        );
        rate(&library, 16, id_a, None);
        assert_eq!(library.said_of(vec![rec_a]).unwrap()[&rec_a].rating, None);
        unmerge_recording(&library, rec_b);
        let symmetric = library.said_of(vec![rec_a, rec_b]).unwrap();
        assert_eq!(symmetric[&rec_a].rating, None);
        assert_eq!(symmetric[&rec_b].rating, Some(40));
    }
}
