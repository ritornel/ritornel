//! The players' rows in `server.db`: each player's queue and session, each
//! listen while it is open and until the hub has it, and the outbox row
//! that carries it there. A player that has never been used has none: its
//! session is written with the first change to it. See "Queue and session" and "Recording a listen"
//! in docs/internals/playback.md, and "Jobs and outbox" in
//! docs/internals/server.md.

use ritornel_contract::{HardwareKind, PlayedVia};
use ritornel_domain::history::{ContextKind, CopyKind, EndReason, StartReason};
use rusqlite::{Connection, OptionalExtension, Row, Transaction};

use crate::jobs::receipt;
use crate::link_store::{LISTEN_LIBRARY, mark_listen};
use crate::playback::queue::{QueueWrite, Repeat};
use crate::{Command, Error, Id, ServerStore};
use std::sync::PoisonError;

/// Sentinel `next_attempt_at_ms` marking an outbox row as quarantined after a
/// permanent rejection from the hub. Quarantined rows are skipped by automatic
/// delivery passes until retried or discarded, while remaining visible in
/// record health and outbox inspection.
pub const QUARANTINED_AT_MS: i64 = i64::MAX;

/// Delivery state of a listen waiting in `server.db`'s outbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxStatus {
    /// Waiting for its first delivery attempt.
    Pending,
    /// Backed off after a transient failure and will be retried automatically.
    Retrying,
    /// Permanently rejected by the hub and paused until exported, retried, or discarded.
    Quarantined,
}

impl OutboxStatus {
    /// Wire and display label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Retrying => "retrying",
            Self::Quarantined => "quarantined",
        }
    }
}

/// One listen waiting in `server.db`'s outbox, with its reconstructed staged
/// record or why reconstruction failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxListen {
    /// Integer row ID in `observation_outbox` (present even when `listen_uuid`
    /// is malformed on disk).
    pub row_id: i64,
    /// Decoded listen UUID, or `None` if `listen_uuid` is malformed on disk.
    pub listen_id: Option<Id>,
    pub status: OutboxStatus,
    pub attempts: i64,
    pub created_at_ms: i64,
    pub next_attempt_at_ms: Option<i64>,
    pub last_error: Option<String>,
    pub record: Result<crate::ListenRecord, String>,
}

/// Which outbox listens a local maintenance command acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxSelection {
    /// Only these listen IDs.
    Ids(Vec<Id>),
    /// Every quarantined listen.
    Quarantined,
    /// Every listen currently in the outbox.
    All,
}

/// Outbox row counts broken down by delivery readiness.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutboxDepths {
    /// Non-quarantined outbox rows waiting for delivery (including backed-off rows).
    pub pending: u64,
    /// Non-quarantined outbox rows whose `next_attempt_at_ms` is due now.
    pub ready: u64,
    /// Outbox rows quarantined after permanent rejection.
    pub quarantined: u64,
}

/// One entry of the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The row's key.
    pub(crate) row: i64,
    /// The contract's `entryId`.
    pub(crate) entry_id: Id,
    /// The track appearance it plays.
    pub(crate) appearance: Id,
    /// Its place in queue order.
    pub(crate) position: i64,
    /// Its place in the stored play order, while shuffle is on.
    pub(crate) shuffle_position: Option<i64>,
    /// Why it was queued.
    pub(crate) context_kind: ContextKind,
    /// What it was queued from.
    pub(crate) context_ref: Option<Id>,
    /// The session that queued it, by its row in `session`.
    pub(crate) added_by: Option<i64>,
    /// Why it could not be played, once it could not.
    pub(crate) failed_reason: Option<String>,
}

/// One player's session.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Session {
    pub(crate) queue_revision: i64,
    pub(crate) state_revision: i64,
    /// The entry the player is on, by its row.
    pub(crate) current: Option<i64>,
    /// Where in it, as saved with the last checkpoint.
    pub(crate) position_ms: i64,
    /// The listen a resume of this entry would continue.
    pub(crate) resume_listen: Option<Id>,
    /// The listener set on the player.
    pub(crate) listener: Option<Id>,
    /// Whether the queue plays in its stored shuffled order.
    pub(crate) shuffle: bool,
    /// Repeat.
    pub(crate) repeat: Repeat,
    /// The player's own volume, 0 to 1.
    pub(crate) volume: f64,
    /// Whether it is muted.
    pub(crate) muted: bool,
}

impl Default for Session {
    /// The session of a player that has none stored.
    fn default() -> Self {
        Self {
            queue_revision: 0,
            state_revision: 0,
            current: None,
            position_ms: 0,
            resume_listen: None,
            listener: None,
            shuffle: false,
            repeat: Repeat::Off,
            volume: 1.0,
            muted: false,
        }
    }
}

/// Everything a staged listen holds that does not change while it is
/// open: written once, when the first frame is heard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Started {
    pub(crate) listen_id: Id,
    /// The queue entry it is heard from, by its `entryId`. `None` only for
    /// a listen staged, and closed, before the entry was kept.
    pub(crate) entry: Option<Id>,
    pub(crate) listener: Id,
    pub(crate) actor_session: Option<i64>,
    pub(crate) played_on_server: Id,
    pub(crate) player: Id,
    pub(crate) appearance: Id,
    pub(crate) asset: Id,
    pub(crate) copy_kind: CopyKind,
    /// The hardware the sound comes out of, where the player says.
    pub(crate) device_kind: Option<HardwareKind>,
    /// How that hardware plays it, where the player says.
    pub(crate) via: Option<PlayedVia>,
    pub(crate) source_item: Id,
    pub(crate) source_revision: i64,
    pub(crate) started_at_ms: i64,
    pub(crate) zone: Option<String>,
    pub(crate) started_mono_ms: i64,
    pub(crate) boot: Id,
    pub(crate) start_reason: StartReason,
    pub(crate) continues: Option<Id>,
    pub(crate) start_position_ms: i64,
    pub(crate) track_duration_ms: i64,
    pub(crate) context_kind: ContextKind,
    pub(crate) context_ref: Option<Id>,
    pub(crate) shuffle: bool,
    /// The library it is marked as heard from, once the player has left it
    /// (`link_store::LISTEN_LIBRARY`), and not yet when it was staged.
    pub(crate) library: Option<Id>,
}

/// What a listen has heard so far: what each checkpoint saves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Heard {
    pub(crate) ms_played: i64,
    /// The merged ranges, as JSON: `[[from, to], ...]`.
    pub(crate) ranges_json: String,
    /// Whether neighbours among them were joined to keep under the cap.
    /// Once they were, they stay approximate.
    pub(crate) ranges_approximate: bool,
    pub(crate) max_position_ms: i64,
    pub(crate) seek_count: i64,
    pub(crate) pause_count: i64,
}

/// How a listen ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ended {
    pub(crate) end_position_ms: i64,
    pub(crate) end_reason: EndReason,
    pub(crate) ended_at_ms: i64,
    /// The monotonic clock then. `None` only for a listen staged before
    /// the clock was kept.
    pub(crate) ended_mono_ms: Option<i64>,
}

/// A listen as a save writes it: open, or closed and on its way to the
/// hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Saved {
    pub(crate) started: Started,
    pub(crate) heard: Heard,
    /// Where its track is now: where it ended, if a crash closes it.
    pub(crate) position_ms: i64,
    pub(crate) ended: Option<Ended>,
}

/// A listen as it is staged, whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Staged {
    pub(crate) started: Started,
    pub(crate) heard: Heard,
    /// `None` while it is open.
    pub(crate) ended: Option<Ended>,
    pub(crate) checkpoint_at_ms: i64,
    /// Where the track was at the last checkpoint.
    pub(crate) checkpoint_position_ms: i64,
    /// The monotonic clock then. `None` only for a listen staged before
    /// the clock was kept.
    pub(crate) checkpoint_mono_ms: Option<i64>,
}

/// What became of a command that changes the queue or the player's
/// settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Wrote {
    /// It was written, with the answer stored. The queue's change is
    /// handed back, for memory to apply.
    Done {
        /// The queue's revision after it.
        revision: i64,
        /// What the command answers.
        answer: String,
        /// What changed in the queue.
        queue: QueueWrite,
    },
    /// The command was carried out before: its stored answer, and nothing
    /// was changed.
    Replayed(String),
}

/// A change to the queue and the player's settings, with the command it
/// is and where the player is after it: what [`ServerStore::write_queue`]
/// writes in one transaction.
#[derive(Debug)]
pub(crate) struct Change {
    /// The command and its method, or `None` for the player's own change,
    /// such as a new order when the queue starts again.
    pub(crate) command: Option<(Command, &'static str)>,
    /// The queue revision the edit was decided on, if it names one.
    pub(crate) expected: Option<i64>,
    /// What changes in the queue.
    pub(crate) queue: QueueWrite,
    /// Whether the queue's revision moves: its entries or their order
    /// changed.
    pub(crate) bump: bool,
    /// Repeat, where it changes.
    pub(crate) repeat: Option<Repeat>,
    pub(crate) listener: Option<Id>,
    /// The volume and whether it is muted, where they change.
    pub(crate) volume: Option<(f64, bool)>,
    /// The entry, by row, and the position the player is at after it, and
    /// the listen a resume would continue.
    pub(crate) place: (Option<i64>, i64, Option<Id>),
}

/// One delivery waiting in the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Delivery {
    pub(crate) row: i64,
    /// `None` when `listen_uuid` is malformed on disk so the delivery loop
    /// can quarantine the row by integer `row` ID without blocking later rows.
    pub(crate) listen_id: Option<Id>,
    pub(crate) attempts: i64,
}

fn id(row: &Row<'_>, column: usize) -> rusqlite::Result<Id> {
    Ok(Id::from_bytes(row.get(column)?))
}

fn optional_id(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<Id>> {
    Ok(row.get::<_, Option<[u8; 16]>>(column)?.map(Id::from_bytes))
}

fn decode_id_lossy(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<Id>> {
    Ok(row
        .get_ref(column)?
        .as_blob()
        .ok()
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
        .map(Id::from_bytes))
}

fn parsed<T>(text: String, parse: impl FnOnce(&str) -> Option<T>) -> rusqlite::Result<T> {
    parse(&text).ok_or(rusqlite::Error::InvalidQuery)
}

const ENTRY_COLUMNS: &str = "id, public_uuid, appearance_uuid, context_kind, context_uuid,
    added_by_session_id, failed_reason, position, shuffle_position";

fn entry(row: &Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        row: row.get(0)?,
        entry_id: id(row, 1)?,
        appearance: id(row, 2)?,
        position: row.get(7)?,
        shuffle_position: row.get(8)?,
        context_kind: parsed(row.get(3)?, ContextKind::parse)?,
        context_ref: optional_id(row, 4)?,
        added_by: row.get(5)?,
        failed_reason: row.get(6)?,
    })
}

fn session(connection: &Connection, player: Id) -> Result<Session, Error> {
    Ok(connection
        .query_row(
            "SELECT queue_revision, state_revision, current_entry_id, position_ms,
                    resume_listen_uuid, listener_uuid, shuffle, repeat, volume, muted
             FROM playback_session WHERE player_uuid = ?1",
            [player.as_bytes()],
            |row| {
                Ok(Session {
                    queue_revision: row.get(0)?,
                    state_revision: row.get(1)?,
                    current: row.get(2)?,
                    position_ms: row.get(3)?,
                    resume_listen: optional_id(row, 4)?,
                    listener: optional_id(row, 5)?,
                    shuffle: row.get(6)?,
                    repeat: parsed(row.get(7)?, Repeat::parse)?,
                    volume: row.get(8)?,
                    muted: row.get(9)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

/// Makes the player's session, if it has none stored yet.
fn ensure_session(transaction: &Transaction<'_>, player: Id, now_ms: i64) -> Result<(), Error> {
    transaction.execute(
        "INSERT INTO playback_session (player_uuid, updated_at_ms) VALUES (?1, ?2)
         ON CONFLICT (player_uuid) DO NOTHING",
        (player.as_bytes(), now_ms),
    )?;
    Ok(())
}

const STAGED_COLUMNS: &str = "listen_uuid, listener_uuid, actor_session_id, played_on_server_uuid,
    appearance_uuid, asset_uuid, source_item_uuid, source_revision_no, started_at_ms, zone_name,
    started_mono_ms, boot_uuid, start_reason, continues_listen_uuid, start_position_ms,
    track_duration_ms, ms_played, heard_ranges_json, max_position_ms, seek_count, pause_count,
    context_kind, context_uuid, shuffle, end_position_ms, end_reason, ended_at_ms,
    checkpoint_at_ms, queue_entry_uuid, ended_mono_ms, checkpoint_position_ms, checkpoint_mono_ms,
    heard_ranges_approximate, player_uuid, copy_kind, hardware_kind, via";

fn staged(row: &Row<'_>) -> rusqlite::Result<Staged> {
    let end_reason: Option<String> = row.get(25)?;
    let ended = match end_reason {
        Some(reason) => Some(Ended {
            end_position_ms: row.get(24)?,
            end_reason: parsed(reason, EndReason::parse)?,
            ended_at_ms: row.get(26)?,
            ended_mono_ms: row.get(29)?,
        }),
        None => None,
    };
    Ok(Staged {
        started: Started {
            listen_id: id(row, 0)?,
            entry: optional_id(row, 28)?,
            listener: id(row, 1)?,
            actor_session: row.get(2)?,
            played_on_server: id(row, 3)?,
            player: id(row, 33)?,
            appearance: id(row, 4)?,
            asset: id(row, 5)?,
            copy_kind: parsed(row.get(34)?, CopyKind::parse)?,
            device_kind: row
                .get::<_, Option<String>>(35)?
                .map(|word| HardwareKind::of(&word)),
            via: row
                .get::<_, Option<String>>(36)?
                .map(|word| PlayedVia::of(&word)),
            source_item: id(row, 6)?,
            source_revision: row.get(7)?,
            started_at_ms: row.get(8)?,
            zone: row.get(9)?,
            started_mono_ms: row.get(10)?,
            boot: id(row, 11)?,
            start_reason: parsed(row.get(12)?, StartReason::parse)?,
            continues: optional_id(row, 13)?,
            start_position_ms: row.get(14)?,
            track_duration_ms: row.get(15)?,
            context_kind: parsed(row.get(21)?, ContextKind::parse)?,
            context_ref: optional_id(row, 22)?,
            shuffle: row.get(23)?,
            library: None,
        },
        heard: Heard {
            ms_played: row.get(16)?,
            ranges_json: row.get(17)?,
            ranges_approximate: row.get(32)?,
            max_position_ms: row.get(18)?,
            seek_count: row.get(19)?,
            pause_count: row.get(20)?,
        },
        ended,
        checkpoint_at_ms: row.get(27)?,
        checkpoint_position_ms: row.get(30)?,
        checkpoint_mono_ms: row.get(31)?,
    })
}

/// Saves where the player is: the entry and the position, and the listen
/// a resume would continue.
fn save_place(
    transaction: &Transaction<'_>,
    player: Id,
    (current, position_ms, resume_listen): (Option<i64>, i64, Option<Id>),
    now_ms: i64,
) -> Result<(), Error> {
    ensure_session(transaction, player, now_ms)?;
    transaction.execute(
        "UPDATE playback_session
         SET current_entry_id = ?1, position_ms = ?2, resume_listen_uuid = ?3,
             state_revision = state_revision + 1, updated_at_ms = ?4
         WHERE player_uuid = ?5",
        (
            current,
            position_ms,
            resume_listen.as_ref().map(Id::as_bytes),
            now_ms,
            player.as_bytes(),
        ),
    )?;
    Ok(())
}

/// How many entries one statement inserts: a long queue goes in far faster
/// this way than a row at a time.
const INSERT_ROWS: usize = 100;

/// Inserts entries into the player's queue, with their rows and positions.
fn insert_entries(
    transaction: &Transaction<'_>,
    player: Id,
    entries: &[Entry],
    now_ms: i64,
) -> Result<(), Error> {
    for batch in entries.chunks(INSERT_ROWS) {
        let rows = vec!["(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"; batch.len()].join(", ");
        let mut insert = transaction.prepare_cached(&format!(
            "INSERT INTO queue_entry
               (id, public_uuid, appearance_uuid, position, shuffle_position, context_kind,
                context_uuid, added_by_session_id, added_at_ms, player_uuid)
             VALUES {rows}"
        ))?;
        let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(batch.len() * 10);
        for entry in batch {
            values.extend([
                entry.row.into(),
                entry.entry_id.as_bytes().to_vec().into(),
                entry.appearance.as_bytes().to_vec().into(),
                entry.position.into(),
                entry.shuffle_position.into(),
                entry.context_kind.as_str().to_owned().into(),
                entry.context_ref.map(|id| id.as_bytes().to_vec()).into(),
                entry.added_by.into(),
                now_ms.into(),
                player.as_bytes().to_vec().into(),
            ]);
        }
        insert.execute(rusqlite::params_from_iter(values))?;
    }
    Ok(())
}

/// Closes a listen, and queues its delivery, in the transaction given.
fn close(
    transaction: &Transaction<'_>,
    listen_id: Id,
    heard: &Heard,
    ended: &Ended,
    now_ms: i64,
) -> Result<(), Error> {
    let closed = transaction.execute(
        "UPDATE observation_outbox
         SET ms_played = ?2, heard_ranges_json = ?3, max_position_ms = ?4, seek_count = ?5,
             pause_count = ?6, end_position_ms = ?7, end_reason = ?8, ended_at_ms = ?9,
             ended_mono_ms = ?10, checkpoint_at_ms = ?11, checkpoint_position_ms = ?7,
             checkpoint_mono_ms = coalesce(?10, checkpoint_mono_ms),
             heard_ranges_approximate = max(heard_ranges_approximate, ?12),
             next_attempt_at_ms = ?11, queued_at_ms = ?11
         WHERE listen_uuid = ?1 AND ended_at_ms IS NULL",
        rusqlite::params![
            listen_id.as_bytes(),
            heard.ms_played,
            &heard.ranges_json,
            heard.max_position_ms,
            heard.seek_count,
            heard.pause_count,
            ended.end_position_ms,
            ended.end_reason.as_str(),
            ended.ended_at_ms,
            ended.ended_mono_ms,
            now_ms,
            heard.ranges_approximate,
        ],
    )?;
    if closed == 0 {
        return Err(Error::Corrupt("a listen to close that is not open"));
    }
    Ok(())
}

/// Writes a listen as it is now, whether its row is there yet or not. A
/// row once closed is never written again.
fn upsert(
    transaction: &Transaction<'_>,
    listen: &Saved,
    mono_ms: i64,
    now_ms: i64,
) -> Result<(), Error> {
    let (started, heard, ended) = (&listen.started, &listen.heard, listen.ended.as_ref());
    let queued = ended.map(|_| now_ms);
    let written = transaction
        .prepare_cached(
            "INSERT INTO observation_outbox
               (listen_uuid, listener_uuid, actor_session_id, played_on_server_uuid, appearance_uuid,
                asset_uuid, copy_kind, source_item_uuid, source_revision_no, started_at_ms,
                zone_name, started_mono_ms, boot_uuid, start_reason, continues_listen_uuid,
                start_position_ms, track_duration_ms, context_kind, context_uuid, shuffle,
                queue_entry_uuid, ms_played, heard_ranges_json, heard_ranges_approximate,
                max_position_ms, seek_count, pause_count, checkpoint_at_ms,
                checkpoint_position_ms, checkpoint_mono_ms, end_position_ms, end_reason,
                ended_at_ms, ended_mono_ms, player_uuid, hardware_kind, via,
                next_attempt_at_ms, queued_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                     ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32,
                     ?33, ?34, ?35, ?36, ?37, ?38, ?39)
             ON CONFLICT (listen_uuid) DO UPDATE SET
               ms_played = excluded.ms_played, heard_ranges_json = excluded.heard_ranges_json,
               heard_ranges_approximate =
                 max(heard_ranges_approximate, excluded.heard_ranges_approximate),
               max_position_ms = excluded.max_position_ms, seek_count = excluded.seek_count,
               pause_count = excluded.pause_count, checkpoint_at_ms = excluded.checkpoint_at_ms,
               checkpoint_position_ms = excluded.checkpoint_position_ms,
               checkpoint_mono_ms = excluded.checkpoint_mono_ms,
               end_position_ms = excluded.end_position_ms, end_reason = excluded.end_reason,
               ended_at_ms = excluded.ended_at_ms, ended_mono_ms = excluded.ended_mono_ms,
               next_attempt_at_ms = excluded.next_attempt_at_ms,
               queued_at_ms = excluded.queued_at_ms
             WHERE observation_outbox.ended_at_ms IS NULL",
        )?
        .execute(rusqlite::params![
            started.listen_id.as_bytes(),
            started.listener.as_bytes(),
            started.actor_session,
            started.played_on_server.as_bytes(),
            started.appearance.as_bytes(),
            started.asset.as_bytes(),
            started.copy_kind.as_str(),
            started.source_item.as_bytes(),
            started.source_revision,
            started.started_at_ms,
            started.zone,
            started.started_mono_ms,
            started.boot.as_bytes(),
            started.start_reason.as_str(),
            started.continues.as_ref().map(Id::as_bytes),
            started.start_position_ms,
            started.track_duration_ms,
            started.context_kind.as_str(),
            started.context_ref.as_ref().map(Id::as_bytes),
            started.shuffle,
            started.entry.as_ref().map(Id::as_bytes),
            heard.ms_played,
            &heard.ranges_json,
            heard.ranges_approximate,
            heard.max_position_ms,
            heard.seek_count,
            heard.pause_count,
            now_ms,
            listen.position_ms,
            ended
                .and_then(|ended| ended.ended_mono_ms)
                .unwrap_or(mono_ms),
            ended.map(|ended| ended.end_position_ms),
            ended.map(|ended| ended.end_reason.as_str()),
            ended.map(|ended| ended.ended_at_ms),
            ended.and_then(|ended| ended.ended_mono_ms),
            started.player.as_bytes(),
            started.device_kind.map(HardwareKind::as_str),
            started.via.map(PlayedVia::as_str),
            queued,
            queued,
        ])?;
    if written == 0 {
        return Ok(());
    }
    if let Some(library) = started.library {
        mark_listen(transaction, started.listen_id, library)?;
    }
    Ok(())
}

impl ServerStore {
    /// The player's session, or where one starts if it has none stored.
    pub(crate) fn playback_session(&self, player: Id) -> Result<Session, Error> {
        self.read(|connection| session(connection, player))
    }

    /// The player's committed queue revision (0 when no session row exists).
    pub fn playback_queue_revision(&self, player: Id) -> Result<i64, Error> {
        self.playback_session(player)
            .map(|session| session.queue_revision)
    }

    /// The players besides `own` that have been used, and so have a session.
    pub fn other_players(&self, own: Id) -> Result<Vec<Id>, Error> {
        self.read(|connection| {
            let mut statement = connection.prepare(
                "SELECT player_uuid FROM playback_session WHERE player_uuid <> ?1
                 ORDER BY player_uuid",
            )?;
            let rows =
                statement.query_map([own.as_bytes()], |row| Ok(Id::from_bytes(row.get(0)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    /// Every entry of the player's queue, in queue order.
    pub(crate) fn queue(&self, player: Id) -> Result<Vec<Entry>, Error> {
        self.read(|connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {ENTRY_COLUMNS} FROM queue_entry WHERE player_uuid = ?1
                 ORDER BY position, id"
            ))?;
            let rows = statement.query_map([player.as_bytes()], entry)?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    /// Takes `count` rows for queue entries about to be written, and returns
    /// the first. Every player's entries are in one table and each keeps its
    /// own queue in memory, so the rows are given out here, and each once in
    /// a run.
    pub(crate) fn reserve_entry_rows(&self, count: usize) -> Result<i64, Error> {
        let mut next = self
            .next_entry_row
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let stored: i64 =
            self.read(|connection| {
                Ok(connection.query_row(
                    "SELECT coalesce(max(id), 0) FROM queue_entry",
                    [],
                    |row| row.get(0),
                )?)
            })?;
        let first = (*next).max(stored.saturating_add(1));
        *next = first.saturating_add(i64::try_from(count).unwrap_or(i64::MAX));
        Ok(first)
    }

    /// Records the receipt of a command that changed nothing in this file
    /// but the session's revision, with the session's place.
    pub(crate) fn record_command(
        &self,
        player: Id,
        command: Command,
        method: &'static str,
        result: String,
        place: Option<(Option<i64>, i64, Option<Id>)>,
    ) -> Result<(), Error> {
        self.transact(move |transaction, now_ms, _| {
            if receipt(transaction, &command)?.is_some() {
                return Ok(());
            }
            if let Some(place) = place {
                save_place(transaction, player, place, now_ms)?;
            }
            super::move_store::record_player_receipt(
                transaction,
                player,
                &command,
                method,
                &result,
                now_ms,
            )
        })
    }

    /// The row of a session, by its public ID.
    pub(crate) fn session_row(&self, session: Id) -> Result<Option<i64>, Error> {
        self.read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT id FROM session WHERE public_uuid = ?1",
                    [session.as_bytes()],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Writes a change to a player's queue and its settings, with the
    /// place the player is at after it and the command's receipt, in one
    /// transaction. An edit decided on a queue revision that is not the
    /// queue's now changes nothing and fails with [`Error::StaleQueue`].
    /// `answer` is given the queue's revision after it and returns what the
    /// command answers.
    pub(crate) fn write_queue(
        &self,
        player: Id,
        change: Change,
        answer: impl FnOnce(i64) -> String + Send + 'static,
    ) -> Result<Wrote, Error> {
        self.transact(move |transaction, now_ms, _| {
            if let Some((command, _)) = &change.command
                && let Some(stored) = receipt(transaction, command)?
            {
                return Ok(Wrote::Replayed(stored));
            }
            let current = session(transaction, player)?.queue_revision;
            if change.expected.is_some_and(|expected| expected != current) {
                return Err(Error::StaleQueue { current });
            }
            ensure_session(transaction, player, now_ms)?;
            let write = &change.queue;
            if write.clear || !write.remove.is_empty() {
                // The session's entry may be among those that go; its
                // place is saved again below.
                transaction.execute(
                    "UPDATE playback_session SET current_entry_id = NULL WHERE player_uuid = ?1",
                    [player.as_bytes()],
                )?;
            }
            if write.clear {
                transaction.execute(
                    "DELETE FROM queue_entry WHERE player_uuid = ?1",
                    [player.as_bytes()],
                )?;
            }
            let mut remove = transaction
                .prepare("DELETE FROM queue_entry WHERE id = ?1 AND player_uuid = ?2")?;
            for row in &write.remove {
                remove.execute((row, player.as_bytes()))?;
            }
            drop(remove);
            if write.shuffle == Some(false) {
                transaction.execute(
                    "UPDATE queue_entry SET shuffle_position = NULL WHERE player_uuid = ?1",
                    [player.as_bytes()],
                )?;
            }
            let mut moved = transaction.prepare(
                "UPDATE queue_entry SET position = ?2, shuffle_position = ?3
                 WHERE id = ?1 AND player_uuid = ?4",
            )?;
            for (row, position, place) in &write.moved {
                moved.execute((row, position, place, player.as_bytes()))?;
            }
            drop(moved);
            insert_entries(transaction, player, &write.insert, now_ms)?;
            if let Some(shuffle) = write.shuffle {
                transaction.execute(
                    "UPDATE playback_session SET shuffle = ?1 WHERE player_uuid = ?2",
                    (shuffle, player.as_bytes()),
                )?;
            }
            if let Some(repeat) = change.repeat {
                transaction.execute(
                    "UPDATE playback_session SET repeat = ?1 WHERE player_uuid = ?2",
                    (repeat.as_str(), player.as_bytes()),
                )?;
            }
            if let Some(listener) = change.listener {
                transaction.execute(
                    "UPDATE playback_session SET listener_uuid = ?1 WHERE player_uuid = ?2",
                    (listener.as_bytes(), player.as_bytes()),
                )?;
            }
            if let Some((volume, muted)) = change.volume {
                transaction.execute(
                    "UPDATE playback_session SET volume = ?1, muted = ?2 WHERE player_uuid = ?3",
                    (volume, muted, player.as_bytes()),
                )?;
            }
            let revision = if change.bump { current + 1 } else { current };
            transaction.execute(
                "UPDATE playback_session SET queue_revision = ?1 WHERE player_uuid = ?2",
                (revision, player.as_bytes()),
            )?;
            save_place(transaction, player, change.place, now_ms)?;
            let answer = answer(revision);
            if let Some((command, method)) = &change.command {
                super::move_store::record_player_receipt(
                    transaction,
                    player,
                    command,
                    method,
                    &answer,
                    now_ms,
                )?;
            }
            Ok(Wrote::Done {
                revision,
                answer,
                queue: change.queue,
            })
        })
    }

    /// Saves the player's place: the entry, the position, and the listen a
    /// resume would continue.
    pub(crate) fn save_place(
        &self,
        player: Id,
        place: (Option<i64>, i64, Option<Id>),
    ) -> Result<(), Error> {
        self.transact(move |transaction, now_ms, _| save_place(transaction, player, place, now_ms))
    }

    /// The listener recorded on the player, if any.
    pub fn playback_listener(&self, player: Id) -> Result<Option<Id>, Error> {
        Ok(self.playback_session(player)?.listener)
    }

    /// Sets the listener on the player.
    pub fn set_listener(&self, player: Id, listener: Id) -> Result<(), Error> {
        self.transact(move |transaction, now_ms, _| {
            ensure_session(transaction, player, now_ms)?;
            transaction.execute(
                "UPDATE playback_session SET listener_uuid = ?1 WHERE player_uuid = ?2",
                (listener.as_bytes(), player.as_bytes()),
            )?;
            Ok(())
        })
    }

    /// The player plays for no listener now, and starts `current` again from
    /// its beginning.
    pub(crate) fn leave_listener(&self, player: Id, current: Option<i64>) -> Result<(), Error> {
        self.transact(move |transaction, now_ms, _| {
            transaction.execute(
                "UPDATE playback_session SET listener_uuid = NULL WHERE player_uuid = ?1",
                [player.as_bytes()],
            )?;
            save_place(transaction, player, (current, 0, None), now_ms)
        })
    }

    /// Records why an entry could not be played.
    pub(crate) fn mark_failed(&self, player: Id, entry: i64, reason: String) -> Result<(), Error> {
        self.transact(move |transaction, _, _| {
            transaction.execute(
                "UPDATE queue_entry SET failed_reason = ?2 WHERE id = ?1 AND player_uuid = ?3",
                (entry, &reason, player.as_bytes()),
            )?;
            Ok(())
        })
    }

    /// Clears a previously recorded failure on an entry once it opens cleanly.
    pub(crate) fn clear_failed(&self, player: Id, entry: i64) -> Result<(), Error> {
        self.transact(move |transaction, _, _| {
            transaction.execute(
                "UPDATE queue_entry SET failed_reason = NULL
                 WHERE id = ?1 AND player_uuid = ?2 AND failed_reason IS NOT NULL",
                (entry, player.as_bytes()),
            )?;
            Ok(())
        })
    }

    /// Saves listens as they are now, oldest first, each closed one queued
    /// for delivery, with the player's place: one transaction, which says
    /// the same however often it is written. `mono_ms` is the monotonic
    /// clock as the open listen was read.
    pub(crate) fn save_listens(
        &self,
        player: Id,
        listens: Vec<Saved>,
        place: (Option<i64>, i64, Option<Id>),
        mono_ms: i64,
    ) -> Result<(), Error> {
        self.transact(move |transaction, now_ms, _| {
            for listen in &listens {
                upsert(transaction, listen, mono_ms, now_ms)?;
            }
            save_place(transaction, player, place, now_ms)
        })
    }

    /// Closes every listen a run that is gone left open, whichever player's
    /// it is, as a crash, where and when its own last checkpoint was and
    /// with what it had heard, and queues each for delivery. One cut off in
    /// the entry its player is on becomes the listen a resume there
    /// continues, from no later than where that listen ended. Returns the
    /// listens closed.
    ///
    /// For a server's start, before any player is restored: it holds the
    /// data directory's lock, so the run that left them is gone, and no
    /// listen is open in this one.
    pub fn close_crashed_listens(&self) -> Result<Vec<Id>, Error> {
        self.close_crashed(None)
    }

    /// As [`close_crashed_listens`](Self::close_crashed_listens), for one
    /// player about to be restored, while others may be playing.
    pub(crate) fn close_crashed_listens_of(&self, player: Id) -> Result<Vec<Id>, Error> {
        self.close_crashed(Some(player))
    }

    fn close_crashed(&self, player: Option<Id>) -> Result<Vec<Id>, Error> {
        self.transact(move |transaction, now_ms, _| {
            let mut statement = transaction.prepare(&format!(
                "SELECT {STAGED_COLUMNS} FROM observation_outbox
                 WHERE ended_at_ms IS NULL AND (?1 IS NULL OR player_uuid = ?1) ORDER BY id"
            ))?;
            let open: Vec<Staged> = statement
                .query_map([player.as_ref().map(Id::as_bytes)], staged)?
                .collect::<Result<_, _>>()?;
            drop(statement);
            let mut closed = Vec::with_capacity(open.len());
            for listen in &open {
                let ended = Ended {
                    end_position_ms: listen.checkpoint_position_ms,
                    end_reason: EndReason::Crash,
                    ended_at_ms: listen.checkpoint_at_ms,
                    ended_mono_ms: listen.checkpoint_mono_ms,
                };
                close(
                    transaction,
                    listen.started.listen_id,
                    &listen.heard,
                    &ended,
                    now_ms,
                )?;
                closed.push(listen.started.listen_id);
                // The place can have been saved past the listen's checkpoint,
                // with a command's receipt: a resume from there would leave what
                // was heard in between out of the history. It goes back to
                // where the listen ended, and never forward, so a stop or a seek
                // back whose own listen was not saved stands.
                transaction.execute(
                    "UPDATE playback_session
                     SET resume_listen_uuid = ?1, position_ms = min(position_ms, ?2),
                         updated_at_ms = ?3
                     WHERE player_uuid = ?4
                       AND current_entry_id = (SELECT id FROM queue_entry
                                               WHERE player_uuid = ?4 AND public_uuid = ?5)",
                    (
                        listen.started.listen_id.as_bytes(),
                        listen.checkpoint_position_ms,
                        now_ms,
                        listen.started.player.as_bytes(),
                        listen.started.entry.as_ref().map(Id::as_bytes),
                    ),
                )?;
            }
            Ok(closed)
        })
    }

    /// The closed listens still staged here that a resume would continue.
    pub(crate) fn staged_resumes(&self) -> Result<Vec<Staged>, Error> {
        self.read(|connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {STAGED_COLUMNS} FROM observation_outbox
                 WHERE ended_at_ms IS NOT NULL
                   AND listen_uuid IN (SELECT resume_listen_uuid FROM playback_session)
                 ORDER BY id"
            ))?;
            Ok(statement.query_map([], staged)?.collect::<Result<_, _>>()?)
        })
    }

    /// No resume continues this listen, whichever player's it is.
    pub(crate) fn forget_resume(&self, listen_id: Id) -> Result<(), Error> {
        self.transact(move |transaction, now_ms, _| {
            transaction.execute(
                "UPDATE playback_session SET resume_listen_uuid = NULL, updated_at_ms = ?2
                 WHERE resume_listen_uuid = ?1",
                (listen_id.as_bytes(), now_ms),
            )?;
            Ok(())
        })
    }

    /// The staged listen with this ID. Permanent row-decoding errors (such as
    /// an unknown enum word or invalid UUID blob) classify as [`Error::Corrupt`]
    /// so the delivery worker can quarantine the malformed row without stalling
    /// later listens, while SQLite I/O or lock errors remain [`Error::Sqlite`].
    pub(crate) fn staged_listen(&self, listen_id: Id) -> Result<Option<Staged>, Error> {
        self.read(|connection| {
            match connection
                .query_row(
                    &format!(
                        "SELECT {STAGED_COLUMNS} FROM observation_outbox WHERE listen_uuid = ?1"
                    ),
                    [listen_id.as_bytes()],
                    staged,
                )
                .optional()
            {
                Ok(found) => Ok(found),
                Err(
                    rusqlite::Error::InvalidQuery
                    | rusqlite::Error::FromSqlConversionFailure(..)
                    | rusqlite::Error::InvalidColumnType(..)
                    | rusqlite::Error::Utf8Error(..),
                ) => Err(Error::Corrupt(
                    "corrupt staged listen in observation_outbox",
                )),
                Err(other) => Err(Error::from(other)),
            }
        })
    }

    /// The deliveries to `library` due by `now_ms`, oldest first, and when
    /// the next one that is not due yet (and not quarantined) will be. A
    /// listen marked as another library's, as unlinking marks those that
    /// wait, is left where it is.
    pub(crate) fn due_deliveries(
        &self,
        library: Id,
        now_ms: i64,
        limit: u32,
    ) -> Result<(Vec<Delivery>, Option<i64>), Error> {
        const FOR_IT: &str = "NOT EXISTS (
            SELECT 1 FROM server_setting
            WHERE key = ?3 || hex(observation_outbox.listen_uuid) AND value_json != json_quote(?4))";
        let library = library.to_string();
        self.read(|connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT id, listen_uuid, attempts FROM observation_outbox
                 WHERE next_attempt_at_ms IS NOT NULL
                   AND next_attempt_at_ms <= ?1 AND next_attempt_at_ms < ?2
                   AND {FOR_IT}
                 ORDER BY id LIMIT ?5"
            ))?;
            let due = statement
                .query_map(
                    (now_ms, QUARANTINED_AT_MS, LISTEN_LIBRARY, &library, limit),
                    |row| {
                        Ok(Delivery {
                            row: row.get(0)?,
                            listen_id: decode_id_lossy(row, 1)?,
                            attempts: row.get(2)?,
                        })
                    },
                )?
                .collect::<Result<_, _>>()?;
            let next: Option<i64> = connection.query_row(
                &format!(
                    "SELECT min(next_attempt_at_ms) FROM observation_outbox
                     WHERE next_attempt_at_ms IS NOT NULL
                       AND next_attempt_at_ms > ?1 AND next_attempt_at_ms < ?2
                       AND {FOR_IT}"
                ),
                (now_ms, QUARANTINED_AT_MS, LISTEN_LIBRARY, &library),
                |row| row.get(0),
            )?;
            Ok((due, next))
        })
    }

    /// How many listens are waiting to be delivered.
    pub fn undelivered_listens(&self) -> Result<i64, Error> {
        self.read(|connection| {
            Ok(connection.query_row(
                "SELECT count(*) FROM observation_outbox WHERE next_attempt_at_ms IS NOT NULL",
                [],
                |row| row.get(0),
            )?)
        })
    }

    /// Outbox depths at `now_ms` across all queued listens (`pending` counts
    /// non-quarantined rows, `ready` counts non-quarantined rows due by
    /// `now_ms`, and `quarantined` counts rows paused at [`QUARANTINED_AT_MS`]).
    pub fn outbox_depths(&self, now_ms: i64) -> Result<OutboxDepths, Error> {
        self.read(move |connection| {
            let (pending, ready, quarantined): (i64, i64, i64) = connection.query_row(
                "SELECT
                     coalesce(sum(CASE WHEN next_attempt_at_ms < ?2 THEN 1 ELSE 0 END), 0),
                     coalesce(sum(CASE WHEN next_attempt_at_ms <= ?1 AND next_attempt_at_ms < ?2 THEN 1 ELSE 0 END), 0),
                     coalesce(sum(CASE WHEN next_attempt_at_ms >= ?2 THEN 1 ELSE 0 END), 0)
                 FROM observation_outbox
                 WHERE next_attempt_at_ms IS NOT NULL",
                (now_ms, QUARANTINED_AT_MS),
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            Ok(OutboxDepths {
                pending: u64::try_from(pending).unwrap_or(0),
                ready: u64::try_from(ready).unwrap_or(0),
                quarantined: u64::try_from(quarantined).unwrap_or(0),
            })
        })
    }

    /// The hub has the listen: its closed outbox row goes, in one transaction.
    pub(crate) fn delivered(&self, listen_id: Id) -> Result<(), Error> {
        self.transact(move |transaction, _, _| {
            transaction.execute(
                "DELETE FROM observation_outbox WHERE listen_uuid = ?1 AND ended_at_ms IS NOT NULL",
                [listen_id.as_bytes()],
            )?;
            forget_settings(transaction, listen_id)?;
            Ok(())
        })
    }

    /// A delivery failed transiently: it is tried again at `next_at_ms`.
    pub(crate) fn delivery_failed(
        &self,
        row: i64,
        error: String,
        next_at_ms: i64,
    ) -> Result<(), Error> {
        let next_at_ms = next_at_ms.min(QUARANTINED_AT_MS - 1);
        self.transact(move |transaction, _, _| {
            transaction.execute(
                "UPDATE observation_outbox
                 SET attempts = attempts + 1, last_error = ?2, next_attempt_at_ms = ?3
                 WHERE id = ?1 AND next_attempt_at_ms IS NOT NULL",
                (row, &error, next_at_ms),
            )?;
            Ok(())
        })
    }

    /// A delivery was permanently rejected by the hub: quarantine it so it is
    /// not retried automatically while remaining inspectable and exportable.
    pub(crate) fn delivery_quarantined(&self, row: i64, error: String) -> Result<(), Error> {
        self.transact(move |transaction, _, _| {
            transaction.execute(
                "UPDATE observation_outbox
                 SET attempts = attempts + 1, last_error = ?2, next_attempt_at_ms = ?3
                 WHERE id = ?1 AND next_attempt_at_ms IS NOT NULL",
                (row, &error, QUARANTINED_AT_MS),
            )?;
            Ok(())
        })
    }

    /// Moves every backed-off (non-quarantined) delivery due at `now_ms`, used
    /// when a satellite's hub begins answering again. Quarantined rows stay
    /// paused.
    pub fn reschedule_transient_deliveries(&self, now_ms: i64) -> Result<usize, Error> {
        self.transact(move |transaction, _, _| {
            let updated = transaction.execute(
                "UPDATE observation_outbox SET next_attempt_at_ms = ?1
                 WHERE next_attempt_at_ms IS NOT NULL
                   AND next_attempt_at_ms > ?1 AND next_attempt_at_ms < ?2",
                (now_ms, QUARANTINED_AT_MS),
            )?;
            Ok(updated)
        })
    }

    /// Lists waiting listens in `server.db`'s outbox, oldest first, with each
    /// staged [`ListenRecord`](crate::ListenRecord) reconstructed for inspection
    /// or JSONL export. Rows with a malformed `listen_uuid` on disk are
    /// surfaced with `listen_id: None` and a `record` error instead of failing
    /// the whole listing.
    pub fn outbox_listens(&self, quarantined_only: bool) -> Result<Vec<OutboxListen>, Error> {
        struct RawOutboxRow {
            row_id: i64,
            listen_id: Option<Id>,
            attempts: i64,
            created_at_ms: i64,
            next_attempt_at_ms: i64,
            last_error: Option<String>,
        }
        let map_row = |row: &Row<'_>| -> rusqlite::Result<RawOutboxRow> {
            Ok(RawOutboxRow {
                row_id: row.get(0)?,
                listen_id: decode_id_lossy(row, 1)?,
                attempts: row.get(2)?,
                created_at_ms: row.get(3)?,
                next_attempt_at_ms: row.get(4)?,
                last_error: row.get(5)?,
            })
        };
        self.read(move |connection| {
            let rows: Vec<RawOutboxRow> = if quarantined_only {
                let mut statement = connection.prepare(
                    "SELECT id, listen_uuid, attempts, queued_at_ms, next_attempt_at_ms, last_error
                     FROM observation_outbox
                     WHERE next_attempt_at_ms IS NOT NULL AND next_attempt_at_ms >= ?1
                     ORDER BY id",
                )?;
                statement
                    .query_map([QUARANTINED_AT_MS], map_row)?
                    .collect::<Result<_, _>>()?
            } else {
                let mut statement = connection.prepare(
                    "SELECT id, listen_uuid, attempts, queued_at_ms, next_attempt_at_ms, last_error
                     FROM observation_outbox
                     WHERE next_attempt_at_ms IS NOT NULL
                     ORDER BY id",
                )?;
                statement
                    .query_map([], map_row)?
                    .collect::<Result<_, _>>()?
            };
            let mut out = Vec::with_capacity(rows.len());
            for RawOutboxRow {
                row_id,
                listen_id,
                attempts,
                created_at_ms,
                next_attempt_at_ms,
                last_error,
            } in rows
            {
                let quarantined = next_attempt_at_ms == QUARANTINED_AT_MS;
                let status = if quarantined {
                    OutboxStatus::Quarantined
                } else if attempts > 0 {
                    OutboxStatus::Retrying
                } else {
                    OutboxStatus::Pending
                };
                let record = match listen_id {
                    None => Err("corrupt listen_uuid in observation_outbox".to_owned()),
                    Some(valid_id) => {
                        let staged_result = connection
                            .query_row(
                                &format!(
                                    "SELECT {STAGED_COLUMNS} FROM observation_outbox WHERE id = ?1"
                                ),
                                [row_id],
                                staged,
                            )
                            .optional();
                        match staged_result {
                            Ok(Some(ref staged)) => {
                                let actor = match staged.started.actor_session {
                                    Some(row) => connection
                                        .query_row(
                                            "SELECT public_uuid FROM session WHERE id = ?1",
                                            [row],
                                            |r| r.get::<_, [u8; 16]>(0),
                                        )
                                        .optional()?
                                        .map(Id::from_bytes),
                                    None => None,
                                };
                                let pause = if staged.ended.as_ref().is_some_and(|end| {
                                    end.end_reason == ritornel_domain::history::EndReason::Shutdown
                                }) {
                                    connection
                                        .query_row(
                                            "SELECT CAST(value_json AS INTEGER) FROM server_setting WHERE key = ?1",
                                            [format!("handoff.shutdown.{valid_id}")],
                                            |r| r.get(0),
                                        )
                                        .optional()?
                                } else {
                                    None
                                };
                                super::outbox::record(staged, actor, pause)
                                    .map_err(|err| err.to_string())
                            }
                            Ok(None) => Err("staged listen row is missing".to_owned()),
                            Err(err) => Err(err.to_string()),
                        }
                    }
                };
                out.push(OutboxListen {
                    row_id,
                    listen_id,
                    status,
                    attempts,
                    created_at_ms,
                    next_attempt_at_ms: (!quarantined).then_some(next_attempt_at_ms),
                    last_error,
                    record,
                });
            }
            Ok(out)
        })
    }

    /// Removes the selected closed listens from `observation_outbox` (never
    /// touching an open listen), keying by integer row ID so malformed-UUID
    /// rows can also be discarded. Returns the decoded listen ID (`None` for a
    /// corrupt UUID) of each row discarded, in outbox order.
    pub fn discard_outbox_listens(
        &self,
        selection: OutboxSelection,
    ) -> Result<Vec<Option<Id>>, Error> {
        self.transact(move |transaction, _, _| {
            let targets = select_outbox_rows(transaction, &selection)?;
            let mut discarded = Vec::with_capacity(targets.len());
            for (row_id, listen_id) in targets {
                let deleted = transaction.execute(
                    "DELETE FROM observation_outbox
                     WHERE id = ?1 AND ended_at_ms IS NOT NULL",
                    [row_id],
                )?;
                if deleted > 0 {
                    if let Some(id) = listen_id {
                        forget_settings(transaction, id)?;
                    }
                    discarded.push(listen_id);
                }
            }
            Ok(discarded)
        })
    }

    /// Resets selected listens in `observation_outbox` so the delivery worker
    /// tries them again immediately with fresh backoff, keying by integer row
    /// ID. Returns the decoded listen ID (`None` for a corrupt UUID) of each
    /// row updated.
    pub fn retry_outbox_listens(
        &self,
        selection: OutboxSelection,
    ) -> Result<Vec<Option<Id>>, Error> {
        self.transact(move |transaction, now_ms, _| {
            let targets = select_outbox_rows(transaction, &selection)?;
            let mut retried = Vec::with_capacity(targets.len());
            for (row_id, listen_id) in targets {
                transaction.execute(
                    "UPDATE observation_outbox SET attempts = 0, next_attempt_at_ms = ?2
                     WHERE id = ?1 AND next_attempt_at_ms IS NOT NULL",
                    (row_id, now_ms),
                )?;
                retried.push(listen_id);
            }
            Ok(retried)
        })
    }

    /// The public ID of a session, by its row.
    pub(crate) fn session_public_id(&self, row: i64) -> Result<Option<Id>, Error> {
        self.read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT public_uuid FROM session WHERE id = ?1",
                    [row],
                    |row| row.get::<_, [u8; 16]>(0),
                )
                .optional()?
                .map(Id::from_bytes))
        })
    }
}

/// Forgets what `server_setting` keeps of a listen that is no longer staged.
fn forget_settings(transaction: &Transaction<'_>, listen_id: Id) -> Result<(), Error> {
    transaction.execute(
        "DELETE FROM server_setting WHERE key IN (?1, ?2 || hex(?3))",
        (
            format!("handoff.shutdown.{listen_id}"),
            LISTEN_LIBRARY,
            listen_id.as_bytes(),
        ),
    )?;
    Ok(())
}

fn select_outbox_rows(
    transaction: &Transaction<'_>,
    selection: &OutboxSelection,
) -> Result<Vec<(i64, Option<Id>)>, Error> {
    match selection {
        OutboxSelection::Ids(ids) => {
            let mut found = Vec::new();
            let mut check = transaction.prepare(
                "SELECT id FROM observation_outbox
                 WHERE listen_uuid = ?1 AND next_attempt_at_ms IS NOT NULL",
            )?;
            for listen_id in ids {
                if let Some(row_id) = check
                    .query_row([listen_id.as_bytes()], |row| row.get::<_, i64>(0))
                    .optional()?
                    && !found.iter().any(|(existing, _)| *existing == row_id)
                {
                    found.push((row_id, Some(*listen_id)));
                }
            }
            Ok(found)
        }
        OutboxSelection::Quarantined => {
            let mut statement = transaction.prepare(
                "SELECT id, listen_uuid FROM observation_outbox
                 WHERE next_attempt_at_ms IS NOT NULL AND next_attempt_at_ms >= ?1
                 ORDER BY id",
            )?;
            let rows = statement
                .query_map([QUARANTINED_AT_MS], |row| {
                    Ok((row.get(0)?, decode_id_lossy(row, 1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }
        OutboxSelection::All => {
            let mut statement = transaction.prepare(
                "SELECT id, listen_uuid FROM observation_outbox
                 WHERE next_attempt_at_ms IS NOT NULL ORDER BY id",
            )?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, decode_id_lossy(row, 1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::OsEntropy;
    use crate::playback::queue::{Queue, Random};
    use crate::testing::FixedClock;

    const T0: i64 = 1_763_000_000_000;

    /// A server's own player.
    const PLAYER: Id = Id::from_bytes([0x5e; 16]);

    /// Puts `count` entries in place of the queue, as `playback.play` does,
    /// queued by the session in row `added_by`, and returns them with the
    /// command's answer.
    fn replace(
        store: &ServerStore,
        key: u8,
        count: u8,
        kind: ContextKind,
        added_by: Option<i64>,
    ) -> (Vec<Entry>, String) {
        let queue = Queue::default();
        let template = Entry {
            row: 0,
            entry_id: Id::from_bytes([0; 16]),
            appearance: Id::from_bytes([0xa0; 16]),
            position: 0,
            shuffle_position: None,
            context_kind: kind,
            context_ref: None,
            added_by,
            failed_reason: None,
        };
        let tracks = (0..count)
            .map(|at| (Id::from_bytes([0xe0 + at; 16]), Id::from_bytes([0xa0; 16])))
            .collect();
        let write = queue
            .replace(
                Queue::fresh(
                    store.reserve_entry_rows(usize::from(count)).unwrap(),
                    tracks,
                    &template,
                ),
                Some(0),
                false,
                &mut Random::new(&OsEntropy),
            )
            .unwrap();
        let first = write.insert.first().map(|entry| entry.row);
        let change = Change {
            listener: None,
            command: Some((
                Command {
                    id: Id::from_bytes([key; 16]),
                    fingerprint: crate::Fingerprint::of("playback.play", b"{}"),
                },
                "playback.play",
            )),
            expected: None,
            queue: write,
            bump: true,
            repeat: None,
            volume: None,
            place: (first, 0, None),
        };
        match store
            .write_queue(PLAYER, change, |revision| revision.to_string())
            .unwrap()
        {
            Wrote::Done { answer, queue, .. } => (queue.insert, answer),
            Wrote::Replayed(_) => panic!("a new command is carried out"),
        }
    }

    #[test]
    fn one_listen_is_open_at_most_and_one_from_an_artists_page_is_taken() {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(T0)),
            Arc::new(crate::testing::CountingEntropy::default()),
        )
        .unwrap();
        let (queue, _) = replace(&store, 0xc5, 1, ContextKind::Artist, None);
        let opened = |listen: u8| Saved {
            started: Started {
                listen_id: Id::from_bytes([listen; 16]),
                entry: Some(queue[0].entry_id),
                listener: Id::from_bytes([0x11; 16]),
                actor_session: None,
                played_on_server: PLAYER,
                player: PLAYER,
                copy_kind: CopyKind::Master,
                device_kind: None,
                via: None,
                appearance: Id::from_bytes([0xa0; 16]),
                asset: Id::from_bytes([0xa5; 16]),
                source_item: Id::from_bytes([0x51; 16]),
                source_revision: 1,
                started_at_ms: T0,
                zone: None,
                started_mono_ms: 1_000,
                boot: Id::from_bytes([0xba; 16]),
                start_reason: StartReason::UserPick,
                continues: None,
                start_position_ms: 0,
                track_duration_ms: 200_000,
                context_kind: ContextKind::Artist,
                context_ref: None,
                shuffle: false,
                library: None,
            },
            heard: Heard {
                ranges_json: "[]".to_owned(),
                ..Heard::default()
            },
            position_ms: 0,
            ended: None,
        };
        let place = (Some(queue[0].row), 0, None);
        store
            .save_listens(PLAYER, vec![opened(0xd1)], place, 1_000)
            .unwrap();
        // A second is refused while the first is open.
        assert!(
            store
                .save_listens(PLAYER, vec![opened(0xd2)], place, 1_000)
                .is_err()
        );
        // Once the first is closed, as the next run closes it, it can open.
        assert_eq!(
            store.close_crashed_listens().unwrap(),
            [Id::from_bytes([0xd1; 16])]
        );
        store
            .save_listens(PLAYER, vec![opened(0xd2)], place, 2_000)
            .unwrap();
        assert_eq!(store.undelivered_listens().unwrap(), 1);
    }

    /// Two listens as a build that kept no monotonic clock at a checkpoint
    /// or an end left them staged, and as a database from then still holds
    /// them: one closed and waiting for the hub, which named no queue
    /// entry, and one a crash left open, whose entry and place were the
    /// session's.
    #[test]
    fn listens_staged_before_the_clocks_were_kept_are_read_and_the_open_one_closed_as_a_crash() {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(T0)),
            Arc::new(crate::testing::CountingEntropy::default()),
        )
        .unwrap();
        let (queue, _) = replace(&store, 0xc6, 2, ContextKind::Album, None);
        store
            .save_place(PLAYER, (Some(queue[1].row), 10_000, None))
            .unwrap();
        let (skipped, open) = (Id::from_bytes([0xd3; 16]), Id::from_bytes([0xd4; 16]));
        let entry = queue[1].entry_id;
        store
            .transact(move |transaction, _, _| {
                let stage = "INSERT INTO observation_outbox (
                       listen_uuid, queue_entry_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                       appearance_uuid, asset_uuid, copy_kind, source_item_uuid,
                       source_revision_no, started_at_ms, zone_name, started_mono_ms,
                       boot_uuid, start_reason, start_position_ms, track_duration_ms, ms_played,
                       heard_ranges_json, max_position_ms, context_kind, shuffle,
                       checkpoint_position_ms, checkpoint_at_ms, checkpoint_mono_ms,
                       end_position_ms, end_reason, ended_at_ms, ended_mono_ms,
                       next_attempt_at_ms, queued_at_ms)
                     VALUES (?1, ?2, zeroblob(16), zeroblob(16), x'5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e', x'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0',
                       zeroblob(16), 'master', zeroblob(16), 1, ?3, 'America/New_York', ?4,
                       x'babababababababababababababababa', 'user_pick', 0, ?5, ?6, ?7, ?6,
                       'album', 0, ?8, ?9, NULL, ?10, ?11, ?12, NULL, ?13, ?13)";
                // Skipped at 1:40: closed, its place its end, no entry.
                transaction.execute(
                    stage,
                    rusqlite::params![
                        skipped.as_bytes(),
                        None::<Vec<u8>>,
                        T0,
                        1_000_000,
                        240_000,
                        100_000,
                        "[[0,100000]]",
                        100_000,
                        T0 + 100_000,
                        Some(100_000),
                        Some("next"),
                        Some(T0 + 100_000),
                        Some(T0 + 100_000),
                    ],
                )?;
                // Open at its 10-second checkpoint when the run died.
                transaction.execute(
                    stage,
                    rusqlite::params![
                        open.as_bytes(),
                        Some(entry.as_bytes()),
                        T0 + 100_000,
                        1_100_000,
                        300_000,
                        10_000,
                        "[[0,10000]]",
                        10_000,
                        T0 + 110_000,
                        None::<i64>,
                        None::<&str>,
                        None::<i64>,
                        None::<i64>,
                    ],
                )?;
                Ok(())
            })
            .unwrap();

        let read = |listen| store.staged_listen(listen).unwrap().unwrap();
        let before = read(skipped);
        assert_eq!(before.started.entry, None);
        assert_eq!(
            before.ended,
            Some(Ended {
                end_position_ms: 100_000,
                end_reason: EndReason::Next,
                ended_at_ms: T0 + 100_000,
                ended_mono_ms: None,
            })
        );
        assert_eq!(
            (
                before.heard.ms_played,
                before.checkpoint_position_ms,
                before.checkpoint_mono_ms
            ),
            (100_000, 100_000, None)
        );
        let left = read(open);
        assert_eq!(
            (left.started.entry, left.ended.clone()),
            (Some(entry), None)
        );
        assert_eq!(
            (left.checkpoint_position_ms, left.checkpoint_mono_ms),
            (10_000, None)
        );
        assert_eq!(store.undelivered_listens().unwrap(), 1);

        // The next run closes it where and when its last checkpoint was,
        // with no clock reading to give, and a resume of the session's
        // entry continues it.
        assert_eq!(store.close_crashed_listens().unwrap(), [open]);
        let closed = read(open);
        assert_eq!(
            closed.ended,
            Some(Ended {
                end_position_ms: 10_000,
                end_reason: EndReason::Crash,
                ended_at_ms: T0 + 110_000,
                ended_mono_ms: None,
            })
        );
        assert_eq!(closed.heard, left.heard);
        assert_eq!(
            store.playback_session(PLAYER).unwrap().resume_listen,
            Some(open)
        );
        assert_eq!(store.undelivered_listens().unwrap(), 2);
        // The closed one is as it was.
        assert_eq!(read(skipped), before);
    }

    #[test]
    fn a_listen_left_open_is_what_a_resume_continues_only_if_its_entry_is_the_sessions() {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(T0)),
            Arc::new(crate::testing::CountingEntropy::default()),
        )
        .unwrap();
        let (queue, _) = replace(&store, 0xc4, 2, ContextKind::Album, None);
        let started = Started {
            listen_id: Id::from_bytes([0xd1; 16]),
            entry: Some(queue[0].entry_id),
            listener: Id::from_bytes([0x11; 16]),
            actor_session: None,
            played_on_server: PLAYER,
            player: PLAYER,
            copy_kind: CopyKind::Master,
            device_kind: None,
            via: None,
            appearance: Id::from_bytes([0xa0; 16]),
            asset: Id::from_bytes([0xa5; 16]),
            source_item: Id::from_bytes([0x51; 16]),
            source_revision: 1,
            started_at_ms: T0,
            zone: None,
            started_mono_ms: 1_000,
            boot: Id::from_bytes([0xba; 16]),
            start_reason: StartReason::UserPick,
            continues: None,
            start_position_ms: 0,
            track_duration_ms: 200_000,
            context_kind: ContextKind::Album,
            context_ref: None,
            shuffle: false,
            library: None,
        };
        // Saved as it opened, and again five seconds in: the second save
        // says what the first did, and more.
        for (ms, ranges) in [(0, "[]"), (5_000, "[[0,5000]]")] {
            let saved = Saved {
                started: started.clone(),
                heard: Heard {
                    ms_played: ms,
                    ranges_json: ranges.to_owned(),
                    max_position_ms: ms,
                    ..Heard::default()
                },
                position_ms: ms,
                ended: None,
            };
            let place = (Some(queue[0].row), ms, None);
            store
                .save_listens(PLAYER, vec![saved], place, 1_000 + ms)
                .unwrap();
        }
        // The session moved on to the second entry, and saved a place there,
        // before the run died with the first entry's listen open.
        store
            .save_place(PLAYER, (Some(queue[1].row), 42_000, None))
            .unwrap();
        assert_eq!(store.close_crashed_listens().unwrap(), [started.listen_id]);
        let closed = store.staged_listen(started.listen_id).unwrap().unwrap();
        assert_eq!(closed.heard.ms_played, 5_000);
        assert_eq!(closed.ended.unwrap().end_position_ms, 5_000);
        let session = store.playback_session(PLAYER).unwrap();
        assert_eq!((session.resume_listen, session.position_ms), (None, 42_000));
    }

    #[test]
    fn outbox_depths_distinguishes_ready_backed_off_and_quarantined_rows() {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(T0)),
            Arc::new(crate::testing::CountingEntropy::default()),
        )
        .unwrap();
        assert_eq!(store.outbox_depths(T0).unwrap(), OutboxDepths::default());

        store
            .transact(|tx, _, _| {
                for (tag, next_at) in [
                    (0x01u8, T0 - 1_000),        // due (pending + ready)
                    (0x02u8, T0),                // due now (pending + ready)
                    (0x03u8, T0 + 60_000),       // backed off (pending only)
                    (0x04u8, QUARANTINED_AT_MS), // quarantined
                ] {
                    tx.execute(
                        "INSERT INTO observation_outbox (
                           listen_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                           appearance_uuid, asset_uuid, copy_kind, source_item_uuid,
                           source_revision_no, started_at_ms, started_mono_ms, boot_uuid,
                           start_reason, start_position_ms, track_duration_ms, context_kind,
                           shuffle, checkpoint_position_ms, checkpoint_at_ms,
                           end_position_ms, end_reason, ended_at_ms,
                           next_attempt_at_ms, queued_at_ms)
                         VALUES (?1, zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16),
                           zeroblob(16), 'master', zeroblob(16), 1, ?3, 0, zeroblob(16),
                           'user_pick', 0, 1000, 'manual', 0, 0, ?3, 0, 'finished', ?3, ?2, ?3)",
                        (Id::from_bytes([tag; 16]).as_bytes(), next_at, T0),
                    )?;
                }
                Ok(())
            })
            .unwrap();

        assert_eq!(
            store.outbox_depths(T0).unwrap(),
            OutboxDepths {
                pending: 3,
                ready: 2,
                quarantined: 1,
            }
        );
    }
}
