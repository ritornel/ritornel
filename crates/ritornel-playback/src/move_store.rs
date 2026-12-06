//! Durable move intent and the source releases still owed by the hub.

use ritornel_contract::{Id, PlaybackMoveParams, QueueEntryId, Receipt};
use ritornel_store::Command;
use ritornel_store::jobs::{receipt, record_receipt};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use crate::{Error, ServerStore};

/// A load that may have reached the destination and whose source still needs release.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct PendingMove {
    #[serde(with = "kept")]
    pub movement: PlaybackMoveParams,
    pub attempt: Id,
    /// When the load attempt was journaled, as Unix milliseconds. Zero for
    /// journals recorded before this field existed, in which case
    /// [`pending_moves`] falls back to `command_receipt.created_at_ms`.
    #[serde(default)]
    pub created_at_ms: i64,
}

/// A move as it is kept: bare IDs under the names it has always had, so a
/// move journaled before an upgrade is still owed, and each player step's
/// fingerprint, taken over these bytes, still matches its receipt.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeptMovement {
    idempotency_key: Id,
    from: Id,
    to: Id,
    entry_id: Id,
}

impl From<PlaybackMoveParams> for KeptMovement {
    fn from(m: PlaybackMoveParams) -> Self {
        Self {
            idempotency_key: m.command_id.into(),
            from: m.from.into(),
            to: m.to.into(),
            entry_id: m.entry_id.into(),
        }
    }
}

impl From<KeptMovement> for PlaybackMoveParams {
    fn from(m: KeptMovement) -> Self {
        Self {
            command_id: m.idempotency_key.into(),
            from: m.from.into(),
            to: m.to.into(),
            entry_id: m.entry_id.into(),
        }
    }
}

mod kept {
    use super::{KeptMovement, PlaybackMoveParams};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        m: &PlaybackMoveParams,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        KeptMovement::from(*m).serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<PlaybackMoveParams, D::Error> {
        KeptMovement::deserialize(d).map(Into::into)
    }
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
pub fn expect_load(server: &ServerStore, mut pending: PendingMove) -> Result<(), Error> {
    server.transact(move |tx, now, _| {
        if pending.created_at_ms == 0 {
            pending.created_at_ms = now;
        }
        tx.execute(
            "INSERT INTO server_setting(key,value_json) VALUES (?1,?2)",
            (
                format!("move.{}", Id::from(pending.movement.command_id)),
                serde_json::to_string(&pending)?,
            ),
        )?;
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

/// What a move's receipt says. The request is not checked against it: a
/// receipt kept before an upgrade fingerprinted it in the words of its
/// time, and names its command bare.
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
                |r| r.get(0),
            )
            .optional()?)
    })?;
    Ok(saved.and_then(|json| {
        let mut value: serde_json::Value = serde_json::from_str(&json).ok()?;
        let named = serde_json::to_value(movement.command_id).ok()?;
        value.as_object_mut()?.insert("commandId".to_owned(), named);
        serde_json::from_value(value).ok()
    }))
}

pub fn pending_moves(server: &ServerStore) -> Result<Vec<PendingMove>, Error> {
    server.read(|db| {
        let mut q = db.prepare(
            "SELECT key, value_json FROM server_setting WHERE key GLOB 'move.*' ORDER BY key",
        )?;
        let mut moves = Vec::new();
        for row in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (key, value) = row?;
            // One row that does not read never holds up the moves that do.
            let mut pending: PendingMove = match serde_json::from_str(&value) {
                Ok(pending) => pending,
                Err(error) => {
                    tracing::warn!(%key, %error, "skipping a move journal that does not read");
                    continue;
                }
            };
            if pending.created_at_ms == 0
                && let Some(created) = db
                    .query_row(
                        "SELECT created_at_ms FROM command_receipt
                         WHERE command_uuid = ?1 AND method = 'playback.move'",
                        [pending.movement.command_id.as_bytes()],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
            {
                pending.created_at_ms = created;
            }
            moves.push(pending);
        }
        Ok(moves)
    })
}

pub fn forget_move(server: &ServerStore, pending: PendingMove) -> Result<(), Error> {
    let key = format!("move.{}", Id::from(pending.movement.command_id));
    server.transact(move |tx, _, _| {
        let Some(raw) = tx
            .query_row(
                "SELECT value_json FROM server_setting WHERE key = ?1",
                [&key],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(());
        };
        let stored: PendingMove = serde_json::from_str(&raw)?;
        if stored.attempt == pending.attempt {
            tx.execute("DELETE FROM server_setting WHERE key = ?1", [&key])?;
        }
        Ok(())
    })
}

// A delayed release and a shutdown can race. Keep both instants so the
// local restart and the moved listen can each use the relevant one.
pub(crate) fn save_handoff_pause(server: &ServerStore, id: Id, mono: i64) -> Result<(), Error> {
    server.transact(move |tx, _, _| {
        tx.execute(
            "INSERT OR REPLACE INTO server_setting(key,value_json) VALUES(?1,?2)",
            (format!("handoff.shutdown.{id}"), mono.to_string()),
        )?;
        Ok(())
    })
}

#[cfg(test)]
pub(crate) fn handoff_pause(server: &ServerStore, id: Id) -> Result<Option<i64>, Error> {
    server.read(|db| {
        Ok(db
            .query_row(
                "SELECT CAST(value_json AS INTEGER) FROM server_setting WHERE key=?1",
                [format!("handoff.shutdown.{id}")],
                |row| row.get(0),
            )
            .optional()?)
    })
}

pub(crate) fn forget_take(server: &ServerStore, player: Id, take: Command) -> Result<(), Error> {
    server.transact(move |tx, _, _| {
        tx.execute(
            "DELETE FROM server_setting WHERE key=?1",
            [take_key(player, take.id)],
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
) -> Result<Option<ritornel_contract::HandoffResult>, Error> {
    server.read(|db| {
        let saved: Option<String> = db
            .query_row(
                "SELECT value_json FROM server_setting WHERE key=?1",
                [take_key(player, command.id)],
                |row| row.get(0),
            )
            .optional()?;
        saved
            .map(|s| serde_json::from_str(&s).map_err(Error::from))
            .transpose()
    })
}

/// Where the queue stood when `take` took it from `player`: its current
/// entry and its revision. A snapshot kept before an upgrade names the
/// entry bare.
pub(crate) fn taken_at(
    server: &ServerStore,
    player: Id,
    take: Id,
) -> Result<Option<(Id, u64)>, Error> {
    let saved: Option<String> = server.read(|db| {
        Ok(db
            .query_row(
                "SELECT value_json FROM server_setting WHERE key=?1",
                [take_key(player, take)],
                |row| row.get(0),
            )
            .optional()?)
    })?;
    Ok(saved.and_then(|json| {
        let value: serde_json::Value = serde_json::from_str(&json).ok()?;
        let snapshot = value.get("snapshot")?;
        let entry = snapshot.get("entryId")?.as_str()?;
        let entry = (entry.parse::<QueueEntryId>().map(Id::from))
            .or_else(|_| entry.parse::<Id>())
            .ok()?;
        Some((entry, snapshot.get("queueRevision")?.as_u64()?))
    }))
}

/// Where the snapshot of the queue `take` took from `player` is kept.
fn take_key(player: Id, take: Id) -> String {
    format!("handoff.take.{player}.{take}")
}

/// Where the last move loaded into `player` is named, which keeps its
/// receipt from expiring.
fn load_key(player: Id) -> String {
    format!("handoff.load.{player}")
}

fn forget_takes(tx: &rusqlite::Transaction<'_>, player: Id) -> Result<(), Error> {
    tx.execute(
        "DELETE FROM server_setting WHERE key GLOB 'handoff.take.' || ?1 || '.*'",
        [player.to_string()],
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
    if takes
        || (method.starts_with("playback.") && !matches!(method, "playback.pause" | "playback.set"))
        || method.starts_with("queue.")
        || method == "link.handoff.load"
    {
        forget_takes(tx, player)?;
    }
    if method == "link.handoff.load" {
        tx.execute(
            "INSERT OR REPLACE INTO server_setting(key,value_json) VALUES(?1,?2)",
            (load_key(player), serde_json::to_string(&command.id)?),
        )?;
    }
    if takes {
        tx.execute(
            "INSERT INTO server_setting(key,value_json) VALUES(?1,?2)",
            (take_key(player, command.id), result),
        )?;
    }
    record_receipt(
        tx,
        command,
        method,
        if takes { "null" } else { result },
        now,
    )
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
            from: id(20).into(),
            to: id(21).into(),
            entry_id: id(22).into(),
        };
        let pending = PendingMove {
            movement,
            attempt: id(10),
            created_at_ms: 0,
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
    fn move_journaled_before_upgrade_is_still_owed() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = store(&clock);
        let movement = format!(
            r#"{{"idempotencyKey":"{}","from":"{}","to":"{}","entryId":"{}"}}"#,
            id(1),
            id(20),
            id(21),
            id(22)
        );
        let journal = format!(
            r#"{{"movement":{movement},"attempt":"{}","created_at_ms":{T0}}}"#,
            id(10)
        );
        let receipt = format!(r#"{{"commandId":"{}","status":"done"}}"#, id(1));
        let moved = Command {
            id: id(1),
            fingerprint: Fingerprint::of("playback.move", movement.as_bytes()),
        };
        let rows = [
            (format!("move.{}", id(1)), journal.clone()),
            (format!("move.{}", id(2)), "{\"movement\":7}".to_owned()),
        ];
        store
            .transact(move |tx, now, _| {
                record_receipt(tx, &moved, "playback.move", &receipt, now)?;
                for (key, value) in rows {
                    tx.execute(
                        "INSERT INTO server_setting(key, value_json) VALUES (?1, ?2)",
                        (key, value),
                    )?;
                }
                Ok(())
            })
            .unwrap();
        let moves = pending_moves(&store).unwrap();
        assert_eq!(moves.len(), 1, "the row that does not read is skipped");
        let pending = moves[0];
        assert_eq!(Id::from(pending.movement.command_id), id(1));
        assert_eq!(Id::from(pending.movement.to), id(21));
        assert_eq!((pending.attempt, pending.created_at_ms), (id(10), T0));
        assert_eq!(serde_json::to_string(&pending).unwrap(), journal);
        let receipt = move_receipt(&store, pending.movement).unwrap().unwrap();
        assert_eq!(receipt.command_id, pending.movement.command_id);
        assert_eq!(receipt.status, ritornel_contract::ReceiptStatus::Done);
        forget_move(&store, pending).unwrap();
        assert!(pending_moves(&store).unwrap().is_empty());
    }

    #[test]
    fn forget_move_rejects_malformed_json() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = store(&clock);
        let movement = ritornel_contract::PlaybackMoveParams {
            command_id: id(1).into(),
            from: id(20).into(),
            to: id(21).into(),
            entry_id: id(22).into(),
        };
        let pending = PendingMove {
            movement,
            attempt: id(10),
            created_at_ms: T0,
        };
        let key = format!("move.{}", id(1));
        store
            .transact({
                let key = key.clone();
                move |tx, _, _| {
                    tx.execute(
                        "INSERT INTO server_setting(key, value_json) VALUES (?1, ?2)",
                        (&key, "{not-valid-json"),
                    )?;
                    Ok(())
                }
            })
            .unwrap();
        assert!(forget_move(&store, pending).is_err());
        let kept: Option<String> = store
            .read(|db| {
                use rusqlite::OptionalExtension;
                Ok(db
                    .query_row(
                        "SELECT value_json FROM server_setting WHERE key = ?1",
                        [&key],
                        |row| row.get(0),
                    )
                    .optional()?)
            })
            .unwrap();
        assert_eq!(kept.as_deref(), Some("{not-valid-json"));
    }

    #[test]
    fn take_kept_before_upgrade_reads_where_it_stood() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = store(&clock);
        let entry = ritornel_contract::QueueEntryId::from(id(22));
        let rows = [
            (
                2,
                format!(
                    r#"{{"step":"taken","snapshot":{{"entryId":"{}","queueRevision":3}}}}"#,
                    id(22)
                ),
            ),
            (
                3,
                format!(
                    r#"{{"step":"taken","snapshot":{{"entryId":"{entry}","queueRevision":4}}}}"#
                ),
            ),
        ];
        store
            .transact(move |tx, _, _| {
                for (take, value) in rows {
                    tx.execute(
                        "INSERT INTO server_setting(key, value_json) VALUES (?1, ?2)",
                        (format!("handoff.take.{}.{}", id(1), id(take)), value),
                    )?;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(taken_at(&store, id(1), id(2)).unwrap(), Some((id(22), 3)));
        assert_eq!(taken_at(&store, id(1), id(3)).unwrap(), Some((id(22), 4)));
        assert_eq!(taken_at(&store, id(1), id(4)).unwrap(), None);
    }
}
