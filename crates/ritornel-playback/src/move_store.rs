//! Durable move intent and the source releases still owed by the hub.

use ritornel_contract::{HandoffId, HandoffResult, Id, PlaybackMoveParams, Receipt};
use ritornel_store::Command;
use ritornel_store::jobs::{ReceiptScope, receipt, record_receipt, record_receipt_scoped};
use ritornel_store::sql_row;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use crate::{Error, ServerStore};

/// A load that may have reached the destination and whose source still
/// needs release, as its journal on `command_receipt.pending_move_json` keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingMove {
    pub movement: PlaybackMoveParams,
    /// The handoff this attempt loads the destination with, by which the
    /// destination answers whether it loaded: a new one for each attempt.
    pub handoff_id: HandoffId,
    /// When the load attempt was journaled, as Unix milliseconds.
    pub created_at_ms: i64,
}

/// Reserve the caller's key before touching either player.
pub fn begin_move(server: &ServerStore, command: Command) -> Result<Receipt, Error> {
    server.transact(move |tx, now, _| {
        if let Some(saved) = receipt(tx, &command)? {
            return Ok(serde_json::from_str(&saved)?);
        }
        let result = Receipt::accepted(command.id.into(), None);
        record_receipt(
            tx,
            &command,
            "playback.move",
            &serde_json::to_string(&result)?,
            now,
        )?;
        Ok(result)
    })
}

/// Remember whom to check before sending load. A lost answer is resolved
/// by asking for its receipt, without replaying audio on either player.
pub fn expect_load(server: &ServerStore, pending: PendingMove) -> Result<(), Error> {
    server.transact(move |tx, _, _| {
        let updated = tx.execute(
            "UPDATE command_receipt SET pending_move_json = ?2, retained = 1
             WHERE command_uuid = ?1 AND method = 'playback.move' AND pending_move_json IS NULL",
            (
                pending.movement.command_id.as_bytes(),
                serde_json::to_string(&pending)?,
            ),
        )?;
        if updated == 0 {
            return Err(Error::Invalid(
                "move receipt missing or load journal already recorded",
            ));
        }
        Ok(())
    })
}

pub fn accepted_load(server: &ServerStore, movement: PlaybackMoveParams) -> Result<Receipt, Error> {
    let result = Receipt::done(movement.command_id, None);
    server.transact(move |tx, _, _| {
        tx.execute(
            "UPDATE command_receipt SET result_json=?2
             WHERE command_uuid=?1 AND method='playback.move'",
            (
                movement.command_id.as_bytes(),
                serde_json::to_string(&result)?,
            ),
        )?;
        Ok(result)
    })
}

/// What a move's receipt says. The request is not checked against it.
pub fn move_receipt(
    server: &ServerStore,
    movement: PlaybackMoveParams,
) -> Result<Option<Receipt>, Error> {
    let saved: Option<String> = server.read(|db| {
        Ok(db
            .query_row(
                "SELECT result_json FROM command_receipt
                 WHERE command_uuid = ?1 AND method = 'playback.move'",
                [movement.command_id.as_bytes()],
                sql_row::scalar,
            )
            .optional()?)
    })?;
    Ok(saved.and_then(|json| serde_json::from_str(&json).ok()))
}

pub fn pending_moves(server: &ServerStore) -> Result<Vec<(PendingMove, Receipt)>, Error> {
    server.read(|db| {
        let mut q = db.prepare(
            "SELECT command_uuid, pending_move_json, result_json FROM command_receipt
             WHERE pending_move_json IS NOT NULL
             ORDER BY command_uuid",
        )?;
        let mut moves = Vec::new();
        for row in q.query_map([], |r| {
            Ok((
                r.get::<_, [u8; 16]>("command_uuid")?,
                r.get::<_, String>("pending_move_json")?,
                r.get::<_, String>("result_json")?,
            ))
        })? {
            let (command_uuid, value, result_json) = row?;
            let command = Id::from_bytes(command_uuid);
            // One row that does not read never holds up the moves that do.
            match (
                serde_json::from_str::<PendingMove>(&value),
                serde_json::from_str::<Receipt>(&result_json),
            ) {
                (Ok(pending), Ok(receipt)) => moves.push((pending, receipt)),
                (Err(error), _) | (_, Err(error)) => {
                    tracing::warn!(%command, %error, "skipping a move journal that does not read");
                }
            }
        }
        Ok(moves)
    })
}

pub fn forget_move(server: &ServerStore, pending: PendingMove) -> Result<(), Error> {
    server.transact(move |tx, _, _| {
        let Some(raw) = tx
            .query_row(
                "SELECT pending_move_json FROM command_receipt
                 WHERE command_uuid = ?1 AND method = 'playback.move'
                   AND pending_move_json IS NOT NULL",
                [pending.movement.command_id.as_bytes()],
                sql_row::scalar::<String>,
            )
            .optional()?
        else {
            return Ok(());
        };
        let stored: PendingMove = serde_json::from_str(&raw)?;
        if stored.handoff_id == pending.handoff_id {
            tx.execute(
                "UPDATE command_receipt SET pending_move_json = NULL, retained = 0
                 WHERE command_uuid = ?1 AND method = 'playback.move'",
                [pending.movement.command_id.as_bytes()],
            )?;
        }
        Ok(())
    })
}

#[cfg(test)]
pub(crate) fn handoff_pause(server: &ServerStore, id: Id) -> Result<Option<i64>, Error> {
    server.read(|db| {
        Ok(db
            .query_row(
                "SELECT handoff_mono_ms FROM observation_outbox WHERE observation_uuid = ?1",
                [id.as_bytes()],
                sql_row::scalar::<Option<i64>>,
            )
            .optional()?
            .flatten())
    })
}

pub(crate) fn forget_take(server: &ServerStore, player: Id, take: Command) -> Result<(), Error> {
    server.transact(move |tx, _, _| {
        tx.execute(
            "UPDATE command_receipt SET retained = 0, result_json = 'null'
             WHERE command_uuid = ?1 AND method = 'link.handoff.take'
               AND player_uuid = ?2 AND retained = 1",
            (take.id.as_bytes(), player.as_bytes()),
        )?;
        Ok(())
    })
}

/// The player went on by itself: a deferred release of what was taken
/// from it must leave that playback alone.
pub(crate) fn forget_player_takes(server: &ServerStore, player: Id) -> Result<(), Error> {
    server.transact(move |tx, _, _| forget_takes(tx, player))
}

/// Only the current take retains its queue snapshot. Older take receipts
/// still identify retries after that queue has changed or been released.
pub(crate) fn taken(
    server: &ServerStore,
    player: Id,
    command: Command,
) -> Result<Option<HandoffResult>, Error> {
    let saved: Option<String> = server.read(|db| {
        Ok(db
            .query_row(
                "SELECT result_json FROM command_receipt
                 WHERE command_uuid = ?1 AND method = 'link.handoff.take'
                   AND player_uuid = ?2 AND retained = 1",
                (command.id.as_bytes(), player.as_bytes()),
                sql_row::scalar,
            )
            .optional()?)
    })?;
    // A take receipt that does not read is treated as missing, so it never
    // wedges the release, reconcile or retry of a confirmed move.
    Ok(saved.and_then(|json| match serde_json::from_str(&json) {
        Ok(result) => Some(result),
        Err(error) => {
            tracing::warn!(
                command = %command.id,
                %error,
                "ignoring a take receipt that does not read"
            );
            None
        }
    }))
}

fn forget_takes(tx: &rusqlite::Transaction<'_>, player: Id) -> Result<(), Error> {
    tx.execute(
        "UPDATE command_receipt SET retained = 0, result_json = 'null'
         WHERE method = 'link.handoff.take' AND player_uuid = ?1 AND retained = 1",
        [player.as_bytes()],
    )?;
    Ok(())
}

pub(super) fn record_player_receipt(
    tx: &rusqlite::Transaction<'_>,
    player: Id,
    command: &Command,
    method: &str,
    result: &str,
    now: i64,
) -> Result<(), Error> {
    // Resuming and pausing again can leave the same queue and position.
    // A deferred release must still leave that playback alone.
    let takes = method == "link.handoff.take";
    let loads = method == "link.handoff.load";
    if takes
        || loads
        || (method.starts_with("playback.") && !matches!(method, "playback.pause" | "playback.set"))
        || method.starts_with("queue.")
    {
        forget_takes(tx, player)?;
    }
    if loads {
        tx.execute(
            "UPDATE command_receipt SET retained = 0
             WHERE method = 'link.handoff.load' AND player_uuid = ?1 AND retained = 1",
            [player.as_bytes()],
        )?;
    }
    let scope = if takes || loads {
        ReceiptScope::Retained(player)
    } else {
        ReceiptScope::Standard
    };
    record_receipt_scoped(tx, command, method, result, now, scope)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::store::record_command;
    use crate::testing::{CountingEntropy, FixedClock};
    use ritornel_store::Fingerprint;
    use ritornel_store::jobs::RECEIPT_LIFE_MS;

    const T0: i64 = 1_763_000_000_000;

    fn id(byte: u8) -> Id {
        Id::from_bytes([byte; 16])
    }

    fn command(byte: u8, tag: &str) -> Command {
        Command {
            id: id(byte),
            fingerprint: Fingerprint::of(tag, tag.as_bytes()),
        }
    }

    fn store(clock: &Arc<FixedClock>) -> ServerStore {
        ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default())).unwrap()
    }

    #[test]
    fn handoff_recovery_keeps_its_evidence_past_the_retry_window() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = store(&clock);
        let movement = ritornel_contract::PlaybackMoveParams {
            command_id: id(1).into(),
            from_player_id: id(20).into(),
            to_player_id: id(21).into(),
            entry_id: id(22).into(),
        };
        let pending = PendingMove {
            movement,
            handoff_id: id(10).into(),
            created_at_ms: T0,
        };
        begin_move(&store, command(1, "move")).unwrap();
        expect_load(&store, pending).unwrap();
        for (byte, method) in [
            (2, "link.handoff.load"),
            (3, "link.handoff.load"),
            (4, "link.handoff.take"),
            (6, "link.renew"),
        ] {
            record_command(
                &store,
                id(0x0d),
                command(byte, method),
                method,
                "null".to_owned(),
                None,
            )
            .unwrap();
        }
        record_command(
            &store,
            id(0x0e),
            command(7, "link.handoff.load"),
            "link.handoff.load",
            "null".to_owned(),
            None,
        )
        .unwrap();
        clock.set(T0 + RECEIPT_LIFE_MS + 1);
        let kept = |byte, method| {
            store
                .stored_result(command(byte, method))
                .unwrap()
                .is_some()
        };
        store.prune_receipts().unwrap();
        assert!(kept(1, "move"));
        assert!(!kept(2, "link.handoff.load"));
        assert!(kept(3, "link.handoff.load"));
        assert!(kept(4, "link.handoff.take"));
        assert!(kept(7, "link.handoff.load"));

        forget_move(&store, pending).unwrap();
        record_command(
            &store,
            id(0x0d),
            command(5, "queue.clear"),
            "queue.clear",
            "null".to_owned(),
            None,
        )
        .unwrap();
        store.prune_receipts().unwrap();
        assert!(!kept(1, "move"));
        assert!(!kept(4, "link.handoff.take"));
        assert!(kept(6, "link.renew"));
    }

    #[test]
    fn forget_move_rejects_malformed_json() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = store(&clock);
        let movement = ritornel_contract::PlaybackMoveParams {
            command_id: id(1).into(),
            from_player_id: id(20).into(),
            to_player_id: id(21).into(),
            entry_id: id(22).into(),
        };
        let pending = PendingMove {
            movement,
            handoff_id: id(10).into(),
            created_at_ms: T0,
        };
        begin_move(&store, command(1, "move")).unwrap();
        store
            .transact(|tx, _, _| {
                tx.execute(
                    "UPDATE command_receipt SET pending_move_json = ?2, retained = 1
                     WHERE command_uuid = ?1",
                    (id(1).as_bytes(), r#"{"movement":7}"#),
                )?;
                Ok(())
            })
            .unwrap();
        assert!(forget_move(&store, pending).is_err());
        let kept: Option<String> = store
            .read(|db| {
                Ok(db
                    .query_row(
                        "SELECT pending_move_json FROM command_receipt WHERE command_uuid = ?1",
                        [id(1).as_bytes()],
                        sql_row::scalar,
                    )
                    .optional()?
                    .flatten())
            })
            .unwrap();
        assert_eq!(kept.as_deref(), Some(r#"{"movement":7}"#));
    }

    #[test]
    fn pending_move_journal_round_trips() {
        let fixture = serde_json::json!({
            "movement": {
                "commandId": "command_01010101010101010101010101010101",
                "fromPlayerId": "player_14141414141414141414141414141414",
                "toPlayerId": "player_15151515151515151515151515151515",
                "entryId": "queueentry_16161616161616161616161616161616"
            },
            "handoffId": "handoff_0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
            "createdAtMs": 1763000000000_i64
        });
        let store = store(&Arc::new(FixedClock::at(T0)));
        let pending: PendingMove = serde_json::from_value(fixture.clone()).unwrap();
        begin_move(&store, command(1, "move")).unwrap();
        expect_load(&store, pending).unwrap();
        let raw: String = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT pending_move_json FROM command_receipt WHERE command_uuid = ?1",
                    [id(1).as_bytes()],
                    sql_row::scalar,
                )?)
            })
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&raw).unwrap(),
            fixture
        );
        let saved: Vec<PendingMove> = pending_moves(&store)
            .unwrap()
            .into_iter()
            .map(|(pending, _)| pending)
            .collect();
        assert_eq!(
            serde_json::to_value(saved).unwrap(),
            serde_json::json!([fixture])
        );
    }

    #[test]
    fn pending_moves_skips_unreadable_journal_row() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = store(&clock);
        let pending = PendingMove {
            movement: PlaybackMoveParams {
                command_id: id(1).into(),
                from_player_id: id(20).into(),
                to_player_id: id(21).into(),
                entry_id: id(22).into(),
            },
            handoff_id: id(10).into(),
            created_at_ms: T0,
        };
        begin_move(&store, command(1, "move")).unwrap();
        expect_load(&store, pending).unwrap();
        begin_move(&store, command(2, "move-bad")).unwrap();
        store
            .transact(|tx, _, _| {
                tx.execute(
                    "UPDATE command_receipt SET pending_move_json = ?2, retained = 1
                     WHERE command_uuid = ?1",
                    (id(2).as_bytes(), r#"{"movement":7}"#),
                )?;
                Ok(())
            })
            .unwrap();
        let moves = pending_moves(&store).unwrap();
        assert_eq!(moves.len(), 1, "the row that does not read is skipped");
        assert_eq!(Id::from(moves[0].0.movement.command_id), id(1));
        assert_eq!(moves[0].0, pending);
    }

    #[test]
    fn taken_treats_unreadable_take_receipt_as_missing() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = store(&clock);
        let take = command(4, "link.handoff.take");
        store
            .transact(move |tx, now, _| {
                record_receipt_scoped(
                    tx,
                    &take,
                    "link.handoff.take",
                    "{not-valid-json",
                    now,
                    ReceiptScope::Retained(id(20)),
                )
            })
            .unwrap();
        assert!(taken(&store, id(20), take).unwrap().is_none());
    }
}
