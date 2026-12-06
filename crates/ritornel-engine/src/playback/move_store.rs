//! Durable move intent and the source releases still owed by the hub.

use crate::{
    Command, Error, ServerStore,
    jobs::{receipt, record_receipt},
};
use ritornel_contract::{Id, PlaybackMoveParams, Receipt};
use serde::{Deserialize, Serialize};

/// A load that may have reached the destination and whose source still needs release.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(from = "KeptMove", into = "KeptMove")]
pub struct PendingMove {
    pub movement: PlaybackMoveParams,
    pub attempt: Id,
    /// When the load attempt was journaled, as Unix milliseconds. Zero for
    /// journals recorded before this field existed, in which case
    /// [`ServerStore::pending_moves`] falls back to `command_receipt.created_at_ms`.
    pub created_at_ms: i64,
}

/// A [`PendingMove`] as `server_setting` keeps it: bare IDs under the names
/// it has always had, so a move journaled before an upgrade is still owed.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct KeptMove {
    movement: KeptMovement,
    attempt: Id,
    #[serde(default)]
    created_at_ms: i64,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct KeptMovement {
    idempotency_key: Id,
    from: Id,
    to: Id,
    entry_id: Id,
}

impl From<KeptMove> for PendingMove {
    fn from(kept: KeptMove) -> Self {
        let KeptMovement {
            idempotency_key,
            from,
            to,
            entry_id,
        } = kept.movement;
        Self {
            movement: PlaybackMoveParams {
                command_id: idempotency_key.into(),
                from: from.into(),
                to: to.into(),
                entry_id: entry_id.into(),
            },
            attempt: kept.attempt,
            created_at_ms: kept.created_at_ms,
        }
    }
}

impl From<PendingMove> for KeptMove {
    fn from(pending: PendingMove) -> Self {
        let PlaybackMoveParams {
            command_id,
            from,
            to,
            entry_id,
        } = pending.movement;
        Self {
            movement: KeptMovement {
                idempotency_key: command_id.into(),
                from: from.into(),
                to: to.into(),
                entry_id: entry_id.into(),
            },
            attempt: pending.attempt,
            created_at_ms: pending.created_at_ms,
        }
    }
}

impl ServerStore {
    /// Reserve the caller's key before touching either player.
    pub fn begin_move(&self, command: Command) -> Result<Receipt, Error> {
        self.transact(move |tx, now, _| {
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
    pub fn expect_load(&self, mut pending: PendingMove) -> Result<(), Error> {
        self.transact(move |tx, now, _| {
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

    pub fn accepted_load(&self, movement: PlaybackMoveParams) -> Result<Receipt, Error> {
        let result = Receipt::done(movement.command_id, None);
        self.transact(move |tx, _, _| {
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

    pub fn pending_moves(&self) -> Result<Vec<PendingMove>, Error> {
        use rusqlite::OptionalExtension;
        self.read(|db| {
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

    pub fn forget_move(&self, pending: PendingMove) -> Result<(), Error> {
        let key = format!("move.{}", Id::from(pending.movement.command_id));
        self.transact(move |tx, _, _| {
            tx.execute(
                "DELETE FROM server_setting WHERE key=?1 AND json_extract(value_json,'$.attempt')=?2",
                (&key, pending.attempt.to_string()),
            )?;
            Ok(())
        })
    }

    // A delayed release and a shutdown can race. Keep both instants so the
    // local restart and the moved listen can each use the relevant one.
    pub(super) fn save_handoff_pause(&self, id: Id, mono: i64) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            tx.execute(
                "INSERT OR REPLACE INTO server_setting(key,value_json) VALUES(?1,?2)",
                (format!("handoff.shutdown.{id}"), mono.to_string()),
            )?;
            Ok(())
        })
    }

    pub(super) fn handoff_pause(&self, id: Id) -> Result<Option<i64>, Error> {
        use rusqlite::OptionalExtension;
        self.read(|db| {
            Ok(db
                .query_row(
                    "SELECT CAST(value_json AS INTEGER) FROM server_setting WHERE key=?1",
                    [format!("handoff.shutdown.{id}")],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub(super) fn forget_take(&self, player: Id, take: Command) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            tx.execute(
                "DELETE FROM server_setting WHERE key=?1",
                [take_key(player, take.id)],
            )?;
            Ok(())
        })
    }

    /// The player went on by itself: a deferred release of what was taken
    /// from it must leave that playback alone.
    pub(super) fn forget_takes(&self, player: Id) -> Result<(), Error> {
        self.transact(move |tx, _, _| forget_takes(tx, player))
    }

    /// Only the current take retains its queue snapshot. Older take receipts
    /// still identify retries after that queue has changed or been released.
    pub(super) fn taken(
        &self,
        player: Id,
        command: Command,
    ) -> Result<Option<ritornel_contract::HandoffResult>, Error> {
        use rusqlite::OptionalExtension;
        self.read(|db| {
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
