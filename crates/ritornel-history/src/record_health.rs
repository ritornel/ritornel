//! What says the record has stopped advancing, as far as the databases
//! hold it: listens a server could not deliver to history, imports that
//! failed, and scrobbles that may not have reached the service. A listen
//! the player could not save at all is known only to the running server.
//! See "Record health" in docs/internals/server.md.

use ritornel_store::ServerStore;
use rusqlite::OptionalExtension;

use crate::Error;
use crate::delivery_store::reason;

/// The `server_setting` row that says which scrobbles that ended unknown
/// or withdrawn have been seen and set aside: those that ended by a
/// library revision. A revision only rises, whatever a clock does.
const DISMISSED: &str = "health.dismissed";

/// A dismissal: through which library revision, by which command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Dismissal {
    pub through_revision: i64,
    pub command: crate::Id,
}

/// How many of the last dismissals' commands are kept, so that one sent
/// again, however late, is known.
const COMMANDS_KEPT: usize = 64;

/// What is kept of the dismissals: the one in force, and the commands of
/// the last [`COMMANDS_KEPT`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Held {
    through_revision: i64,
    command: crate::Id,
    #[serde(default)]
    commands: Vec<crate::Id>,
}

impl Held {
    fn dismissal(&self) -> Dismissal {
        Dismissal {
            through_revision: self.through_revision,
            command: self.command,
        }
    }
}

/// Something that has gone wrong since a time, and is still wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failing {
    /// When it first went wrong, as Unix milliseconds.
    pub since_ms: i64,
    /// How many.
    pub count: u64,
    /// What the newest said, if it said anything.
    pub detail: Option<String>,
}

fn count(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// The listens waiting in the outbox that have failed to reach history
/// at least once: they are tried again, and are not lost, but are not
/// in history yet.
pub fn failing_deliveries(store: &ServerStore) -> Result<Option<Failing>, Error> {
    store.read(|connection| {
        let (n, since): (i64, Option<i64>) = connection.query_row(
            "SELECT count(*), min(queued_at_ms) FROM observation_outbox
             WHERE next_attempt_at_ms IS NOT NULL AND last_error IS NOT NULL",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let Some(since_ms) = since else {
            return Ok(None);
        };
        let detail = connection
            .query_row(
                "SELECT last_error FROM observation_outbox
                 WHERE next_attempt_at_ms IS NOT NULL AND last_error IS NOT NULL
                 ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(Some(Failing {
            since_ms,
            count: count(n),
            detail,
        }))
    })
}

/// The jobs of `kind` for `key`, such as one account's imports, that
/// failed since the last that succeeded: none once one succeeds again.
pub fn failing_jobs(store: &ServerStore, kind: &str, key: &str) -> Result<Option<Failing>, Error> {
    let (kind, key) = (kind.to_owned(), key.to_owned());
    store.read(move |connection| {
        // In the order the jobs were made, which no clock can change:
        // one job of a kind and key runs at a time.
        let (n, since, detail): (i64, Option<i64>, Option<String>) = connection.query_row(
            "WITH last AS (
               SELECT coalesce(max(id), 0) AS id FROM job
               WHERE kind = ?1 AND dedupe_key = ?2 AND state = 'succeeded'),
             failed AS (
               SELECT job.id, finished_at_ms, error FROM job, last
               WHERE kind = ?1 AND dedupe_key = ?2 AND state = 'failed' AND job.id > last.id)
             SELECT count(*),
                    (SELECT finished_at_ms FROM failed ORDER BY id LIMIT 1),
                    (SELECT error FROM failed ORDER BY id DESC LIMIT 1)
             FROM failed",
            [&kind, &key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if n == 0 {
            return Ok(None);
        }
        Ok(Some(Failing {
            since_ms: since.unwrap_or(0),
            count: count(n),
            detail: detail.map(|text| serde_json::from_str::<String>(&text).unwrap_or(text)),
        }))
    })
}

/// Since when the service has refused this server's session, while it
/// does: nothing is scrobbled until a new sign-in.
pub fn session_refused(store: &ServerStore, service: &str) -> Result<Option<i64>, Error> {
    let service = service.to_owned();
    store.read(move |connection| {
        let refused: Option<(bool, Option<String>, i64)> = connection
            .query_row(
                "SELECT s.sign_in_again, t.value_json, s.signed_in_at_ms
                 FROM service_session s
                 LEFT JOIN server_setting t ON t.key = s.service || '.refused_at_ms'
                 WHERE s.service = ?1",
                [&service],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        // A refusal recorded before its time was kept, or one older than
        // the session (a time kept for an earlier one), is said from the
        // sign-in: the earliest it can have been.
        Ok(match refused {
            Some((true, at, signed_in)) => Some(
                at.and_then(|at| at.parse::<i64>().ok())
                    .filter(|at| *at >= signed_in)
                    .unwrap_or(signed_in),
            ),
            _ => None,
        })
    })
}

/// The last dismissal of the scrobbles that ended unknown,
/// withdrawn or refused: none that ended by its revision count against the record.
pub fn record_dismissal(store: &ServerStore) -> Result<Option<Dismissal>, Error> {
    store.read(|connection| Ok(held_dismissal(connection)?.map(|held| held.dismissal())))
}

/// Sets aside every scrobble that ended unknown, withdrawn or refused by the
/// library revision of `dismissal`, and answers the dismissal in force.
/// A command already seen changes nothing, so a client that sends one
/// again for want of an answer, however late, hides nothing that ended
/// since. A dismissal never moves back.
pub fn dismiss_record(store: &ServerStore, dismissal: Dismissal) -> Result<Dismissal, Error> {
    store.transact(move |transaction, _, _| {
        let held = held_dismissal(transaction)?;
        if let Some(held) = &held
            && (held.command == dismissal.command || held.commands.contains(&dismissal.command))
        {
            return Ok(held.dismissal());
        }
        // A command not seen before is kept even when it moves nothing,
        // so that it moves nothing when it is sent again later either.
        let kept_revision = held.as_ref().map_or(i64::MIN, |held| held.through_revision);
        let (through_revision, command) = if kept_revision >= dismissal.through_revision {
            held.as_ref()
                .map_or((dismissal.through_revision, dismissal.command), |held| {
                    (held.through_revision, held.command)
                })
        } else {
            (dismissal.through_revision, dismissal.command)
        };
        let mut commands = held.map(|held| held.commands).unwrap_or_default();
        commands.push(dismissal.command);
        let excess = commands.len().saturating_sub(COMMANDS_KEPT);
        commands.drain(..excess);
        let kept = Held {
            through_revision,
            command,
            commands,
        };
        transaction.execute(
            "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
            (DISMISSED, serde_json::to_string(&kept)?),
        )?;
        Ok(kept.dismissal())
    })
}

fn held_dismissal(connection: &rusqlite::Connection) -> Result<Option<Held>, Error> {
    let value: Option<String> = connection
        .query_row(
            "SELECT value_json FROM server_setting WHERE key = ?1",
            [DISMISSED],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.map(|json| serde_json::from_str(&json)).transpose()?)
}

/// The scrobbles that may not have reached the service, by how they ended.
/// One whose echo an import has brought back since, joined to its play,
/// did reach it, and is not among them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LostScrobbles {
    /// Sent, and never answered: the service may or may not have them.
    pub unknown: Option<Failing>,
    /// Never sent, because their play stopped being one to send. Those the
    /// account already had from another player are not among them.
    pub withdrawn: Option<Failing>,
    /// Refused with the request that carried them, which is never sent
    /// again: a key the service no longer takes, or a request it cannot
    /// read. Only those since the account last took a scrobble: once one
    /// is taken, what refused them is put right.
    pub refused: Option<Failing>,
}

impl crate::History<'_> {
    /// The scrobbles that ended unknown, withdrawn or refused after the
    /// library revision `after`, and whose echo has not come back. Those
    /// refused are only of the account `signed_in`, the one there is to put
    /// right; with none signed in there are none. Those unknown that wait to
    /// be sent again to it are left out while it is `scrobbling`.
    pub fn lost_scrobbles(
        &self,
        after: i64,
        signed_in: Option<&str>,
        scrobbling: bool,
    ) -> Result<LostScrobbles, Error> {
        let signed_in = signed_in.map(str::to_owned);
        self.read(move |connection| {
            // While a restore hold is active for the signed-in account,
            // `send_again` marks will be cleared by `release_hold` instead of
            // sent, so do not hide those `unknown` deliveries.
            let scrobbling = if scrobbling && let Some(name) = signed_in.as_deref() {
                let account_uuid: Option<[u8; 16]> = connection
                    .query_row(
                        "SELECT public_uuid FROM service_account
                         WHERE service = 'lastfm' AND account_name = ?1 COLLATE NOCASE",
                        [name],
                        |row| row.get("public_uuid"),
                    )
                    .optional()?;
                match account_uuid {
                    Some(bytes) => {
                        crate::delivery_store::held_of(connection, crate::Id::from_bytes(bytes))?
                            .is_none()
                    }
                    None => true,
                }
            } else {
                scrobbling
            };
            let mut statement = connection.prepare(
                "WITH lost AS (
                   SELECT d.id, d.updated_at_ms, d.detail FROM history_delivery d
                   LEFT JOIN (
                     -- The last each account directly accepted, found once and
                     -- not for each row. One an import or restore confirmed is
                     -- no service answer since the refusal.
                     SELECT endpoint_id, max(rev) AS rev FROM history_delivery
                     WHERE ?1 = 'refused' AND state = 'accepted' AND reason_code = ?7
                     GROUP BY endpoint_id) taken
                     ON taken.endpoint_id = d.endpoint_id
                   WHERE d.state = ?1 AND d.rev > ?2 AND coalesce(d.reason_code, '') <> ?3
                     -- One an import found missing waits to be sent again.
                     AND NOT (?6 AND d.state = 'unknown' AND coalesce(d.reason_code, '') = ?5
                              AND d.endpoint_id IS (SELECT endpoint_id FROM service_account
                                                    WHERE service = 'lastfm'
                                                      AND account_name = ?4 COLLATE NOCASE))
                     -- A refusal is the signed-in account's, since the last it
                     -- took; another account's is not its to put right.
                     AND (d.state <> 'refused' OR (
                       d.endpoint_id = (SELECT endpoint_id FROM service_account
                                        WHERE service = 'lastfm'
                                          AND account_name = ?4 COLLATE NOCASE)
                       AND d.rev > coalesce(taken.rev, 0)))
                     -- A withdrawal is not lost when a sibling observation of
                     -- the same play was accepted or covered as already_scrobbled,
                     -- and a superseded withdrawal yields to any sibling
                     -- delivery that took over the play.
                     AND NOT (
                       d.state = 'withdrawn'
                       AND EXISTS (
                         SELECT 1 FROM play_event_observation mine
                         JOIN play_event_observation theirs
                           ON theirs.play_event_id = mine.play_event_id
                         JOIN history_delivery sib
                           ON sib.observation_id = theirs.observation_id
                         WHERE mine.observation_id = d.observation_id
                           AND sib.id <> d.id AND sib.endpoint_id = d.endpoint_id
                           AND (sib.state = 'accepted'
                                OR (sib.state = 'withdrawn' AND sib.reason_code = ?3)
                                OR (d.reason_code = ?8
                                    AND (sib.state <> 'withdrawn'
                                         OR coalesce(sib.reason_code, '') <> ?8)))
                       )
                     )
                     -- Its echo, imported from the account it was sent to,
                     -- joined its play and is neither paired to another play
                     -- nor contested by an unpaired legacy withdrawal.
                     AND NOT EXISTS (
                       SELECT 1 FROM play_event_observation mine
                       JOIN play_event_observation theirs
                         ON theirs.play_event_id = mine.play_event_id
                       JOIN history_observation echo ON echo.id = theirs.observation_id
                       WHERE mine.observation_id = d.observation_id
                         AND echo.endpoint_id = d.endpoint_id AND echo.kind = 'scrobble_import'
                         AND NOT EXISTS (
                           SELECT 1 FROM history_delivery paired
                           WHERE paired.scrobble_observation_id = echo.id
                             AND NOT EXISTS (
                               SELECT 1 FROM play_event_observation owner
                               WHERE owner.play_event_id = mine.play_event_id
                                 AND owner.observation_id = paired.observation_id
                             )
                         )
                         -- Deliberately broader than `contested_by_legacy_withdrawal`:
                         -- SQL lacks Unicode track normalization, so any nearby unpaired
                         -- legacy `already_scrobbled` withdrawal on another play keeps
                         -- this echo contested until a recheck, which compares track
                         -- names, can tell them apart.
                         AND NOT EXISTS (
                           SELECT 1 FROM history_delivery legacy
                           WHERE legacy.endpoint_id = d.endpoint_id
                             AND legacy.state = 'withdrawn'
                             AND legacy.reason_code = ?3
                             AND legacy.scrobble_observation_id IS NULL
                             AND echo.played_at_ms BETWEEN (legacy.sent_at_s - 1) * 1000
                                                       AND (legacy.sent_at_s + 1) * 1000 + 999
                             AND NOT EXISTS (
                               SELECT 1 FROM play_event_observation owner
                               WHERE owner.play_event_id = mine.play_event_id
                                 AND owner.observation_id = legacy.observation_id
                             )
                         )
                     ))
                 SELECT count(*) AS n, min(updated_at_ms) AS since_ms,
                        (SELECT detail FROM lost
                         ORDER BY updated_at_ms DESC, id DESC LIMIT 1) AS detail
                 FROM lost",
            )?;
            let mut of = |state: &str| -> Result<Option<Failing>, Error> {
                let (n, since, detail): (i64, Option<i64>, Option<String>) = statement.query_row(
                    (
                        state,
                        after,
                        reason::ALREADY_SCROBBLED,
                        signed_in.as_deref(),
                        reason::SEND_AGAIN,
                        scrobbling,
                        reason::SERVICE_ACCEPTED,
                        reason::SUPERSEDED,
                    ),
                    |row| Ok((row.get("n")?, row.get("since_ms")?, row.get("detail")?)),
                )?;
                Ok(since.map(|since_ms| Failing {
                    since_ms,
                    count: count(n),
                    detail,
                }))
            };
            Ok(LostScrobbles {
                unknown: of("unknown")?,
                withdrawn: of("withdrawn")?,
                refused: of("refused")?,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ritornel_store::{ServerStore, ServiceKey};

    use super::*;
    use crate::testing::{CountingEntropy, FixedClock};

    fn store() -> ServerStore {
        ServerStore::open_in_memory(
            Arc::new(FixedClock::at(1_794_776_400_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap()
    }

    fn job(
        store: &ServerStore,
        n: u8,
        state: &'static str,
        at_ms: i64,
        error: Option<&'static str>,
    ) {
        account_job(store, n, "someone", state, at_ms, error);
    }

    fn account_job(
        store: &ServerStore,
        n: u8,
        account: &'static str,
        state: &'static str,
        at_ms: i64,
        error: Option<&'static str>,
    ) {
        store
            .transact(move |transaction, _, _| {
                transaction.execute(
                    "INSERT INTO job (public_uuid, kind, dedupe_key, params_json, state, error,
                                      created_at_ms, finished_at_ms)
                     VALUES (?1, 'lastfm.sync', ?5, '{}', ?2, ?3, ?4, ?4)",
                    rusqlite::params![[n; 16], state, error, at_ms, account],
                )?;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn imports_fail_from_the_first_failure_after_the_last_success_until_the_next() {
        let store = store();
        assert_eq!(
            failing_jobs(&store, "lastfm.sync", "someone").unwrap(),
            None
        );
        job(&store, 1, "failed", 1_000, Some("\"long ago\""));
        job(&store, 2, "succeeded", 2_000, None);
        assert_eq!(
            failing_jobs(&store, "lastfm.sync", "someone").unwrap(),
            None
        );
        job(
            &store,
            3,
            "failed",
            3_000,
            Some("\"Last.fm did not answer\""),
        );
        job(&store, 4, "canceled", 3_500, None);
        job(
            &store,
            5,
            "failed",
            4_000,
            Some("the service refused the key"),
        );
        assert_eq!(
            failing_jobs(&store, "lastfm.sync", "someone").unwrap(),
            Some(Failing {
                since_ms: 3_000,
                count: 2,
                detail: Some("the service refused the key".to_owned()),
            })
        );
        // Another kind of job is not an import.
        assert_eq!(failing_jobs(&store, "scan", "someone").unwrap(), None);
        job(&store, 6, "succeeded", 5_000, None);
        assert_eq!(
            failing_jobs(&store, "lastfm.sync", "someone").unwrap(),
            None
        );
    }

    #[test]
    fn listens_fail_to_reach_history_while_the_outbox_holds_an_error() {
        let store = store();
        assert_eq!(failing_deliveries(&store).unwrap(), None);
        store
            .transact(|transaction, _, _| {
                transaction.execute_batch(
                    "INSERT INTO observation_outbox (
                       observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                       track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                       source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                       start_reason, start_position_ms, track_duration_ms, context_kind,
                       shuffle, checkpoint_position_ms, checkpoint_at_ms,
                       end_position_ms, end_reason, ended_at_ms,
                       attempts, next_attempt_at_ms, last_error, queued_at_ms)
                     VALUES
                       (x'01010101010101010101010101010101', zeroblob(16), zeroblob(16), zeroblob(16),
                        zeroblob(16), zeroblob(16), 'master', zeroblob(16), 1, 500, 0, zeroblob(16),
                        'user_pick', 0, 1000, 'manual', 0, 0, 500, 0, 'finished', 500,
                        0, 0, NULL, 500),
                       (x'02020202020202020202020202020202', zeroblob(16), zeroblob(16), zeroblob(16),
                        zeroblob(16), zeroblob(16), 'master', zeroblob(16), 1, 700, 0, zeroblob(16),
                        'user_pick', 0, 1000, 'manual', 0, 0, 700, 0, 'finished', 700,
                        2, 0, 'disk I/O error', 700),
                       (x'03030303030303030303030303030303', zeroblob(16), zeroblob(16), zeroblob(16),
                        zeroblob(16), zeroblob(16), 'master', zeroblob(16), 1, 900, 0, zeroblob(16),
                        'user_pick', 0, 1000, 'manual', 0, 0, 900, 0, 'finished', 900,
                        1, 0, 'database is locked', 900);",
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            failing_deliveries(&store).unwrap(),
            Some(Failing {
                since_ms: 700,
                count: 2,
                detail: Some("database is locked".to_owned()),
            })
        );
    }

    #[test]
    fn imports_are_taken_in_the_order_they_were_made_whatever_the_clock_said() {
        let store = store();
        // The clock went back between a failure and the success after it.
        job(&store, 1, "failed", 5_000, Some("refused"));
        job(&store, 2, "succeeded", 4_000, None);
        assert_eq!(
            failing_jobs(&store, "lastfm.sync", "someone").unwrap(),
            None
        );
        // A failure in the same millisecond as the success before it.
        job(&store, 3, "failed", 4_000, Some("refused again"));
        assert_eq!(
            failing_jobs(&store, "lastfm.sync", "someone")
                .unwrap()
                .map(|failing| (failing.since_ms, failing.count)),
            Some((4_000, 1))
        );
    }

    #[test]
    fn a_refused_session_is_said_from_when_it_was_first_refused_until_a_new_sign_in() {
        let store = store();
        assert_eq!(session_refused(&store, "lastfm").unwrap(), None);
        let save = || {
            store
                .save_service_session(
                    "lastfm",
                    crate::Id::from_bytes([7; 16]),
                    "someone",
                    &ServiceKey::new("invented"),
                    false,
                )
                .unwrap();
        };
        save();
        assert_eq!(session_refused(&store, "lastfm").unwrap(), None);
        // A refusal that came late, for a session signed out of since, is
        // not this one's.
        store
            .refuse_service_session("lastfm", "an older key")
            .unwrap();
        assert_eq!(session_refused(&store, "lastfm").unwrap(), None);
        store.refuse_service_session("lastfm", "invented").unwrap();
        assert_eq!(
            session_refused(&store, "lastfm").unwrap(),
            Some(1_794_776_400_000)
        );
        // Refused again, it is still since the first time.
        store.refuse_service_session("lastfm", "invented").unwrap();
        assert_eq!(
            session_refused(&store, "lastfm").unwrap(),
            Some(1_794_776_400_000)
        );
        save();
        assert_eq!(session_refused(&store, "lastfm").unwrap(), None);
    }

    #[test]
    fn one_accounts_imports_are_not_put_right_by_anothers() {
        let store = store();
        account_job(&store, 1, "alice", "failed", 1_000, Some("refused"));
        account_job(&store, 2, "bob", "succeeded", 2_000, None);
        assert_eq!(
            failing_jobs(&store, "lastfm.sync", "alice")
                .unwrap()
                .map(|failing| failing.since_ms),
            Some(1_000)
        );
        assert_eq!(failing_jobs(&store, "lastfm.sync", "bob").unwrap(), None);
    }

    #[test]
    fn a_dismissal_is_kept_never_moves_back_and_is_not_moved_by_its_own_command_again() {
        let store = store();
        assert_eq!(record_dismissal(&store).unwrap(), None);
        let first = Dismissal {
            through_revision: 10,
            command: crate::Id::from_bytes([1; 16]),
        };
        assert_eq!(dismiss_record(&store, first).unwrap(), first);
        // The same command, sent again when the library has moved on.
        let again = Dismissal {
            through_revision: 20,
            ..first
        };
        assert_eq!(dismiss_record(&store, again).unwrap(), first);
        // Another, through an earlier revision, moves nothing back.
        let earlier = Dismissal {
            through_revision: 5,
            command: crate::Id::from_bytes([2; 16]),
        };
        assert_eq!(dismiss_record(&store, earlier).unwrap(), first);
        // Another, through the same revision: it moves nothing, and sent
        // again later it moves nothing either.
        let idle = Dismissal {
            through_revision: 10,
            command: crate::Id::from_bytes([4; 16]),
        };
        assert_eq!(dismiss_record(&store, idle).unwrap(), first);
        let idle_again = Dismissal {
            through_revision: 25,
            ..idle
        };
        assert_eq!(dismiss_record(&store, idle_again).unwrap(), first);
        let later = Dismissal {
            through_revision: 30,
            command: crate::Id::from_bytes([3; 16]),
        };
        assert_eq!(dismiss_record(&store, later).unwrap(), later);
        assert_eq!(record_dismissal(&store).unwrap(), Some(later));
        // Kept under the namespace of the call that makes it.
        let keys: Vec<String> = store
            .read(|connection| {
                let mut statement = connection.prepare("SELECT key FROM server_setting")?;
                let keys = statement.query_map([], |row| row.get(0))?;
                Ok(keys.collect::<Result<_, _>>()?)
            })
            .unwrap();
        assert!(keys.iter().any(|key| key == "health.dismissed"), "{keys:?}");
        // The first again, long after, as a client that never had its
        // answer might send it: it hides nothing lost since the last.
        let late_retry = Dismissal {
            through_revision: 40,
            ..first
        };
        assert_eq!(dismiss_record(&store, late_retry).unwrap(), later);
    }
}
