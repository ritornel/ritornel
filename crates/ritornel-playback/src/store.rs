//! The players' rows in `server.db`: each player's queue and session, each
//! listen while it is open and until the hub has it, and the outbox row
//! that carries it there. A player that has never been used has none: its
//! session is written with the first change to it. See "Queue and session" and "Recording a listen"
//! in docs/internals/playback.md, and "Jobs and outbox" in
//! docs/internals/server.md.

use ritornel_contract::Platform;
use ritornel_domain::history::{ContextKind, CopyKind, EndReason, StartReason};
use ritornel_store::Command;
use ritornel_store::history_record::{CaptureHardwareKind, CapturePlayedVia, ListenRecord};
use ritornel_store::jobs::receipt;
use ritornel_store::sql_row;
use rusqlite::{Connection, OptionalExtension, Row, Transaction};

use crate::outbox::MAX_BACKOFF_MS;
use crate::queue::{QueueWrite, Repeat};
use crate::{Error, Id, ServerStore};

/// Delivery state of a listen waiting in `server.db`'s outbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxStatus {
    /// Waiting for its first delivery attempt.
    Pending,
    /// Backed off after a transient failure and will be retried automatically.
    Retrying,
    /// Parked after a hub rejection or an unreadable staged record.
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
    /// Integer row ID in `observation_outbox` (present even when `observation_uuid`
    /// is malformed on disk).
    pub row_id: i64,
    /// Decoded listen UUID, or `None` if `observation_uuid` is malformed on disk.
    pub listen_id: Option<Id>,
    pub status: OutboxStatus,
    pub attempts: i64,
    pub created_at_ms: i64,
    pub next_attempt_at_ms: Option<i64>,
    pub last_error: Option<String>,
    pub record: Result<ListenRecord, String>,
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
    pub(crate) context_uuid: Option<Id>,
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
    pub(crate) hardware_kind: Option<CaptureHardwareKind>,
    /// How that hardware plays it, where the player says.
    pub(crate) via: Option<CapturePlayedVia>,
    /// The output it played through, as the player names it.
    pub(crate) output_name: Option<String>,
    /// The operating system of the device that played it, when known.
    pub(crate) platform: Option<Platform>,
    pub(crate) source_item: Id,
    pub(crate) source_revision: i64,
    pub(crate) started_at_ms: i64,
    pub(crate) zone_name: Option<String>,
    pub(crate) started_mono_ms: i64,
    pub(crate) boot: Id,
    pub(crate) start_reason: StartReason,
    pub(crate) continues: Option<Id>,
    pub(crate) start_position_ms: i64,
    pub(crate) track_duration_ms: i64,
    pub(crate) context_kind: ContextKind,
    pub(crate) context_uuid: Option<Id>,
    pub(crate) shuffle: bool,
    /// The library it is marked as heard from once the player has left it
    /// (`observation_outbox.target_library_uuid`), and `None` while still bound
    /// to whichever library is active.
    pub(crate) library: Option<Id>,
}

/// What a listen has heard so far: what each checkpoint saves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Heard {
    pub(crate) played_ms: i64,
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
    /// Monotonic pause instant when shutdown raced a delayed handoff release.
    pub(crate) handoff_mono_ms: Option<i64>,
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
    /// Whether the player's listener was cleared while this listen was open.
    pub(crate) resume_cleared: bool,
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
/// is and where the player is after it: what [`write_queue`]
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
    /// `None` when `observation_uuid` is malformed on disk so the delivery loop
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

/// The word in column `col`, parsed.
fn parsed<T>(row: &Row<'_>, col: usize, parse: fn(&str) -> Option<T>) -> rusqlite::Result<T> {
    let word: String = row.get(col)?;
    parse(&word).ok_or_else(|| unknown_word(row, col, &word))
}

/// The word in column `col`, parsed, where there is one.
fn opt_parsed<T>(
    row: &Row<'_>,
    col: usize,
    parse: fn(&str) -> Option<T>,
) -> rusqlite::Result<Option<T>> {
    let Some(word) = row.get::<_, Option<String>>(col)? else {
        return Ok(None);
    };
    parse(&word)
        .map(Some)
        .ok_or_else(|| unknown_word(row, col, &word))
}

fn unknown_word(row: &Row<'_>, col: usize, word: &str) -> rusqlite::Error {
    let column = row.as_ref().column_name(col).unwrap_or("?");
    ritornel_store::sql_row::unknown_word(col, column, word)
}

const ENTRY_COLUMNS: &str = "id, public_uuid, track_uuid, context_kind, context_uuid,
    added_by_session_id, failed_reason, position, shuffle_position";

fn entry(row: &Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        row: row.get(0)?,
        entry_id: id(row, 1)?,
        appearance: id(row, 2)?,
        position: row.get(7)?,
        shuffle_position: row.get(8)?,
        context_kind: parsed(row, 3, ContextKind::parse)?,
        context_uuid: optional_id(row, 4)?,
        added_by: row.get(5)?,
        failed_reason: row.get(6)?,
    })
}

fn session(connection: &Connection, player: Id) -> Result<Session, Error> {
    Ok(connection
        .query_row(
            "SELECT queue_revision, state_revision, current_entry_id, position_ms,
                    resume_observation_uuid, listener_uuid, shuffle, repeat, volume, muted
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
                    repeat: parsed(row, 7, Repeat::parse)?,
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

const STAGED_COLUMNS: &str = "observation_uuid, listener_uuid, actor_session_id,
    played_on_server_uuid, track_uuid, audio_asset_uuid, source_item_uuid, source_revision_number,
    started_at_ms, zone_name, started_mono_ms, boot_uuid, start_reason, continues_observation_uuid,
    start_position_ms, track_duration_ms, played_ms, heard_ranges_json, max_position_ms, seek_count,
    pause_count,
    context_kind, context_uuid, shuffle, end_position_ms, end_reason, ended_at_ms,
    checkpoint_at_ms, queue_entry_uuid, ended_mono_ms, checkpoint_position_ms, checkpoint_mono_ms,
    heard_ranges_approximate, player_uuid, copy_kind, hardware_kind, via, output_name, platform,
    target_library_uuid, handoff_mono_ms, resume_cleared";

fn staged(row: &Row<'_>) -> rusqlite::Result<Staged> {
    let ended = match opt_parsed(row, 25, EndReason::parse)? {
        Some(end_reason) => Some(Ended {
            end_position_ms: row.get(24)?,
            end_reason,
            ended_at_ms: row.get(26)?,
            ended_mono_ms: row.get(29)?,
            handoff_mono_ms: row.get("handoff_mono_ms")?,
        }),
        None => None,
    };
    let library = row
        .get::<_, Option<[u8; 16]>>("target_library_uuid")?
        .map(Id::from_bytes);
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
            copy_kind: parsed(row, 34, CopyKind::parse)?,
            hardware_kind: opt_parsed(row, 35, CaptureHardwareKind::parse)?,
            via: opt_parsed(row, 36, CapturePlayedVia::parse)?,
            output_name: row.get(37)?,
            platform: opt_parsed(row, 38, |word| Some(Platform::from(word)))?,
            source_item: id(row, 6)?,
            source_revision: row.get(7)?,
            started_at_ms: row.get(8)?,
            zone_name: row.get(9)?,
            started_mono_ms: row.get(10)?,
            boot: id(row, 11)?,
            start_reason: parsed(row, 12, StartReason::parse)?,
            continues: optional_id(row, 13)?,
            start_position_ms: row.get(14)?,
            track_duration_ms: row.get(15)?,
            context_kind: parsed(row, 21, ContextKind::parse)?,
            context_uuid: optional_id(row, 22)?,
            shuffle: row.get(23)?,
            library,
        },
        heard: Heard {
            played_ms: row.get(16)?,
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
        resume_cleared: row.get("resume_cleared")?,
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
         SET current_entry_id = ?1, position_ms = ?2, resume_observation_uuid = ?3,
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
               (id, public_uuid, track_uuid, position, shuffle_position, context_kind,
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
                entry.context_uuid.map(|id| id.as_bytes().to_vec()).into(),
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
         SET played_ms = ?2, heard_ranges_json = ?3, max_position_ms = ?4, seek_count = ?5,
             pause_count = ?6, end_position_ms = ?7, end_reason = ?8, ended_at_ms = ?9,
             ended_mono_ms = ?10, checkpoint_at_ms = ?11, checkpoint_position_ms = ?7,
             checkpoint_mono_ms = coalesce(?10, checkpoint_mono_ms),
             heard_ranges_approximate = max(heard_ranges_approximate, ?12),
             next_attempt_at_ms = ?11, queued_at_ms = ?11
         WHERE observation_uuid = ?1 AND ended_at_ms IS NULL",
        rusqlite::params![
            listen_id.as_bytes(),
            heard.played_ms,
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
    transaction
        .prepare_cached(
            "INSERT INTO observation_outbox
               (observation_uuid, listener_uuid, actor_session_id, played_on_server_uuid,
                track_uuid, audio_asset_uuid, copy_kind, source_item_uuid, source_revision_number,
                started_at_ms, zone_name, started_mono_ms, boot_uuid, start_reason,
                continues_observation_uuid, start_position_ms, track_duration_ms, context_kind,
                context_uuid, shuffle, queue_entry_uuid, played_ms, heard_ranges_json,
                heard_ranges_approximate, max_position_ms, seek_count, pause_count,
                checkpoint_at_ms, checkpoint_position_ms, checkpoint_mono_ms, end_position_ms,
                end_reason, ended_at_ms, ended_mono_ms, player_uuid, hardware_kind, via,
                output_name, platform, next_attempt_at_ms, queued_at_ms, handoff_mono_ms,
                target_library_uuid)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                     ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32,
                     ?33, ?34, ?35, ?36, ?37, ?38, ?39, ?40, ?41, ?42, ?43)
             ON CONFLICT (observation_uuid) DO UPDATE SET
               played_ms = excluded.played_ms, heard_ranges_json = excluded.heard_ranges_json,
               heard_ranges_approximate =
                 max(heard_ranges_approximate, excluded.heard_ranges_approximate),
               max_position_ms = excluded.max_position_ms, seek_count = excluded.seek_count,
               pause_count = excluded.pause_count, checkpoint_at_ms = excluded.checkpoint_at_ms,
               checkpoint_position_ms = excluded.checkpoint_position_ms,
               checkpoint_mono_ms = excluded.checkpoint_mono_ms,
               end_position_ms = excluded.end_position_ms, end_reason = excluded.end_reason,
               ended_at_ms = excluded.ended_at_ms, ended_mono_ms = excluded.ended_mono_ms,
               handoff_mono_ms = coalesce(excluded.handoff_mono_ms,
                                          observation_outbox.handoff_mono_ms),
               target_library_uuid = coalesce(observation_outbox.target_library_uuid,
                                              excluded.target_library_uuid),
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
            started.zone_name,
            started.started_mono_ms,
            started.boot.as_bytes(),
            started.start_reason.as_str(),
            started.continues.as_ref().map(Id::as_bytes),
            started.start_position_ms,
            started.track_duration_ms,
            started.context_kind.as_str(),
            started.context_uuid.as_ref().map(Id::as_bytes),
            started.shuffle,
            started.entry.as_ref().map(Id::as_bytes),
            heard.played_ms,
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
            started.hardware_kind.map(CaptureHardwareKind::as_str),
            started.via.map(CapturePlayedVia::as_str),
            started.output_name.as_deref(),
            started.platform.map(Platform::as_str),
            queued,
            queued,
            ended.and_then(|ended| ended.handoff_mono_ms),
            started.library.as_ref().map(Id::as_bytes),
        ])?;
    Ok(())
}

/// The player's committed queue revision (0 when no session row exists).
pub fn playback_queue_revision(server: &ServerStore, player: Id) -> Result<i64, Error> {
    playback_session(server, player).map(|session| session.queue_revision)
}

/// The players besides `own` that have been used, and so have a session.
pub fn other_players(server: &ServerStore, own: Id) -> Result<Vec<Id>, Error> {
    server.read(|connection| {
        let mut statement = connection.prepare(
            "SELECT player_uuid FROM playback_session WHERE player_uuid <> ?1
             ORDER BY player_uuid",
        )?;
        let rows = statement.query_map([own.as_bytes()], |row| Ok(Id::from_bytes(row.get(0)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
}

/// The listener recorded on the player, if any.
pub fn playback_listener(server: &ServerStore, player: Id) -> Result<Option<Id>, Error> {
    Ok(playback_session(server, player)?.listener)
}

/// Sets the listener on the player.
pub fn set_listener(server: &ServerStore, player: Id, listener: Id) -> Result<(), Error> {
    server.transact(move |transaction, now_ms, _| {
        ensure_session(transaction, player, now_ms)?;
        transaction.execute(
            "UPDATE playback_session SET listener_uuid = ?1 WHERE player_uuid = ?2",
            (listener.as_bytes(), player.as_bytes()),
        )?;
        Ok(())
    })
}

/// Closes every listen a run that is gone left open.
pub fn close_crashed_listens(server: &ServerStore) -> Result<Vec<Id>, Error> {
    close_crashed(server, None)
}

/// How many listens are waiting to be delivered.
pub fn undelivered_listens(server: &ServerStore) -> Result<i64, Error> {
    server.read(|connection| {
        Ok(connection.query_row(
            "SELECT count(*) FROM observation_outbox WHERE next_attempt_at_ms IS NOT NULL",
            [],
            |row| row.get(0),
        )?)
    })
}

/// Outbox depths at `now_ms` across all queued listens.
pub fn outbox_depths(server: &ServerStore, now_ms: i64) -> Result<OutboxDepths, Error> {
    let latest_due_ms = now_ms.saturating_add(MAX_BACKOFF_MS);
    server.read(move |connection| {
        let (pending, ready, quarantined): (i64, i64, i64) = connection.query_row(
            "SELECT
                 coalesce(sum(CASE WHEN quarantined_at_ms IS NULL THEN 1 ELSE 0 END), 0) AS pending,
                 coalesce(
                     sum(CASE WHEN (next_attempt_at_ms <= ?1 OR next_attempt_at_ms > ?2)
                         AND quarantined_at_ms IS NULL THEN 1 ELSE 0 END),
                     0
                 ) AS ready,
                 coalesce(
                     sum(CASE WHEN quarantined_at_ms IS NOT NULL THEN 1 ELSE 0 END),
                     0
                 ) AS quarantined
             FROM observation_outbox
             WHERE next_attempt_at_ms IS NOT NULL",
            (now_ms, latest_due_ms),
            |row| {
                Ok((
                    row.get("pending")?,
                    row.get("ready")?,
                    row.get("quarantined")?,
                ))
            },
        )?;
        Ok(OutboxDepths {
            pending: u64::try_from(pending).unwrap_or(0),
            ready: u64::try_from(ready).unwrap_or(0),
            quarantined: u64::try_from(quarantined).unwrap_or(0),
        })
    })
}

/// Moves every backed-off (non-quarantined) delivery due at `now_ms`.
pub fn reschedule_transient_deliveries(server: &ServerStore, now_ms: i64) -> Result<usize, Error> {
    server.transact(move |transaction, _, _| {
        let updated = transaction.execute(
            "UPDATE observation_outbox SET next_attempt_at_ms = ?1
             WHERE next_attempt_at_ms IS NOT NULL
               AND quarantined_at_ms IS NULL
               AND next_attempt_at_ms > ?1",
            [now_ms],
        )?;
        Ok(updated)
    })
}

/// Lists waiting listens in `server.db`'s outbox, oldest first.
/// The player's session, or where one starts if it has none stored.
pub(crate) fn playback_session(server: &ServerStore, player: Id) -> Result<Session, Error> {
    server.read(|connection| session(connection, player))
}

/// Every entry of the player's queue, in queue order.
pub(crate) fn queue(server: &ServerStore, player: Id) -> Result<Vec<Entry>, Error> {
    server.read(|connection| {
        let mut statement = connection.prepare(&format!(
            "SELECT {ENTRY_COLUMNS} FROM queue_entry WHERE player_uuid = ?1
             ORDER BY position, id"
        ))?;
        let rows = statement.query_map([player.as_bytes()], entry)?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
}

/// Records the receipt of a command that changed nothing in this file
/// but the session's revision, with the session's place.
pub(crate) fn record_command(
    server: &ServerStore,
    player: Id,
    command: Command,
    method: &'static str,
    result: String,
    place: Option<(Option<i64>, i64, Option<Id>)>,
) -> Result<(), Error> {
    server.transact(move |transaction, now_ms, _| {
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
pub(crate) fn session_row(server: &ServerStore, session: Id) -> Result<Option<i64>, Error> {
    server.read(|connection| {
        Ok(connection
            .query_row(
                "SELECT id FROM session WHERE public_uuid = ?1",
                [session.as_bytes()],
                |row| row.get(0),
            )
            .optional()?)
    })
}

/// Writes a change to a player's queue and its settings.
pub(crate) fn write_queue(
    server: &ServerStore,
    player: Id,
    change: Change,
    answer: impl FnOnce(i64) -> String + Send + 'static,
) -> Result<Wrote, Error> {
    server.transact(move |transaction, now_ms, _| {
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
        let mut remove =
            transaction.prepare("DELETE FROM queue_entry WHERE id = ?1 AND player_uuid = ?2")?;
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
pub(crate) fn save_player_place(
    server: &ServerStore,
    player: Id,
    place: (Option<i64>, i64, Option<Id>),
) -> Result<(), Error> {
    server.transact(move |transaction, now_ms, _| save_place(transaction, player, place, now_ms))
}

fn mark_cleared(tx: &Transaction<'_>, player: Id) -> Result<(), Error> {
    tx.execute(
        "UPDATE observation_outbox SET resume_cleared = 1
         WHERE player_uuid = ?1 AND ended_at_ms IS NULL",
        [player.as_bytes()],
    )?;
    Ok(())
}

/// The player plays for no listener now, and starts `current` again from
/// its beginning.
pub(crate) fn leave_listener(
    server: &ServerStore,
    player: Id,
    current: Option<i64>,
) -> Result<(), Error> {
    server.transact(move |transaction, now_ms, _| {
        transaction.execute(
            "UPDATE playback_session SET listener_uuid = NULL WHERE player_uuid = ?1",
            [player.as_bytes()],
        )?;
        mark_cleared(transaction, player)?;
        save_place(transaction, player, (current, 0, None), now_ms)
    })
}

/// Clears `listener_uuid` and resets resume state while keeping `current_entry_id`.
pub fn clear_listener(server: &ServerStore, player: Id) -> Result<(), Error> {
    server.transact(move |tx, now_ms, _| {
        tx.execute(
            "UPDATE playback_session SET listener_uuid = NULL, position_ms = 0,
             resume_observation_uuid = NULL, state_revision = state_revision + 1, updated_at_ms = ?2
             WHERE player_uuid = ?1",
            (player.as_bytes(), now_ms),
        )?;
        mark_cleared(tx, player)
    })
}

/// Records why an entry could not be played.
pub(crate) fn mark_failed(
    server: &ServerStore,
    player: Id,
    entry: i64,
    reason: String,
) -> Result<(), Error> {
    server.transact(move |transaction, _, _| {
        transaction.execute(
            "UPDATE queue_entry SET failed_reason = ?2 WHERE id = ?1 AND player_uuid = ?3",
            (entry, &reason, player.as_bytes()),
        )?;
        Ok(())
    })
}

/// Clears a previously recorded failure on an entry once it opens cleanly.
pub(crate) fn clear_failed(server: &ServerStore, player: Id, entry: i64) -> Result<(), Error> {
    server.transact(move |transaction, _, _| {
        transaction.execute(
            "UPDATE queue_entry SET failed_reason = NULL
             WHERE id = ?1 AND player_uuid = ?2 AND failed_reason IS NOT NULL",
            (entry, player.as_bytes()),
        )?;
        Ok(())
    })
}

/// Saves listens as they are now, oldest first, each closed one queued
/// for delivery, with the player's place.
pub(crate) fn save_listens(
    server: &ServerStore,
    player: Id,
    listens: Vec<Saved>,
    place: (Option<i64>, i64, Option<Id>),
    mono_ms: i64,
) -> Result<(), Error> {
    server.transact(move |transaction, now_ms, _| {
        for listen in &listens {
            upsert(transaction, listen, mono_ms, now_ms)?;
        }
        save_place(transaction, player, place, now_ms)
    })
}

/// As [`close_crashed_listens`], for one player about to be restored, while
/// others may be playing.
pub(crate) fn close_crashed_listens_of(server: &ServerStore, player: Id) -> Result<Vec<Id>, Error> {
    close_crashed(server, Some(player))
}

/// The closed listens still staged here that a resume or queued follow-up
/// listen would continue.
pub(crate) fn staged_resumes(server: &ServerStore) -> Result<Vec<Id>, Error> {
    server.read(|connection| {
        let mut statement = connection.prepare(
            "SELECT observation_uuid FROM observation_outbox
             WHERE ended_at_ms IS NOT NULL
               AND (
                 observation_uuid IN (SELECT resume_observation_uuid FROM playback_session)
                 OR observation_uuid IN (SELECT continues_observation_uuid FROM observation_outbox)
               )
             ORDER BY id",
        )?;
        Ok(statement
            .query_map([], |row| id(row, 0))?
            .collect::<Result<_, _>>()?)
    })
}

fn forget_resume_in(
    transaction: &rusqlite::Transaction<'_>,
    listen_id: Id,
    now_ms: i64,
) -> Result<(), Error> {
    transaction.execute(
        "UPDATE playback_session SET resume_observation_uuid = NULL, updated_at_ms = ?2
         WHERE resume_observation_uuid = ?1",
        (listen_id.as_bytes(), now_ms),
    )?;
    transaction.execute(
        "UPDATE observation_outbox SET continues_observation_uuid = NULL
         WHERE continues_observation_uuid = ?1",
        [listen_id.as_bytes()],
    )?;
    Ok(())
}

/// Clears any staged resume pointer and any staged continuation naming
/// `listen_id` in `server.db`.
pub(crate) fn forget_resume(server: &ServerStore, listen_id: Id) -> Result<(), Error> {
    server.transact(move |transaction, now_ms, _| forget_resume_in(transaction, listen_id, now_ms))
}

/// Clears any staged resume pointer or staged continuation naming a listen
/// already quarantined in `observation_outbox`, and returns those IDs.
pub(crate) fn forget_quarantined_resumes(server: &ServerStore) -> Result<Vec<Id>, Error> {
    server.transact(|transaction, now_ms, _| {
        let mut statement = transaction.prepare(
            "SELECT observation_uuid FROM observation_outbox
             WHERE quarantined_at_ms IS NOT NULL
               AND (
                 observation_uuid IN (SELECT resume_observation_uuid FROM playback_session)
                 OR observation_uuid IN (SELECT continues_observation_uuid FROM observation_outbox)
               )
             ORDER BY id",
        )?;
        let ids: Vec<Id> = statement
            .query_map([], |row| decode_id_lossy(row, 0))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .collect();
        drop(statement);
        for &listen_id in &ids {
            forget_resume_in(transaction, listen_id, now_ms)?;
        }
        Ok(ids)
    })
}

#[cfg(test)]
pub(crate) fn staged_listen(server: &ServerStore, listen_id: Id) -> Result<Option<Staged>, Error> {
    server.read(|connection| staged_in(connection, listen_id))
}

/// The staged listen `listen_id`, or [`Error::Corrupt`] where its row cannot
/// be read.
pub(crate) fn staged_in(connection: &Connection, listen_id: Id) -> Result<Option<Staged>, Error> {
    match connection
        .query_row(
            &format!("SELECT {STAGED_COLUMNS} FROM observation_outbox WHERE observation_uuid = ?1"),
            [listen_id.as_bytes()],
            staged,
        )
        .optional()
    {
        Ok(found) => Ok(found),
        Err(
            rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::Utf8Error(..),
        ) => Err(Error::Corrupt(
            "corrupt staged listen in observation_outbox",
        )),
        Err(other) => Err(Error::from(other)),
    }
}

pub(crate) fn due_deliveries(
    server: &ServerStore,
    library: Id,
    now_ms: i64,
    limit: u32,
) -> Result<(Vec<Delivery>, Option<i64>), Error> {
    // No backoff waits longer than `MAX_BACKOFF_MS`: a delivery due further
    // out than that was put off while the clock ran ahead, and is due.
    let latest_due_ms = now_ms.saturating_add(MAX_BACKOFF_MS);
    server.read(|connection| {
        // Hold back a successor while the listen it continues is still staged
        // in `observation_outbox`, so a backed-off or unresolved predecessor
        // cannot be overtaken by a follow-up that would attach to a colliding
        // capture on the hub before the predecessor is rejected.
        let mut statement = connection.prepare(
            "SELECT id, observation_uuid, attempts FROM observation_outbox o
             WHERE o.next_attempt_at_ms IS NOT NULL
               AND o.quarantined_at_ms IS NULL
               AND (o.next_attempt_at_ms <= ?1 OR o.next_attempt_at_ms > ?4)
               AND (o.target_library_uuid IS NULL OR o.target_library_uuid = ?2)
               AND (
                 o.continues_observation_uuid IS NULL
                 OR NOT EXISTS (
                   SELECT 1 FROM observation_outbox p
                   WHERE p.observation_uuid = o.continues_observation_uuid
                     AND p.id != o.id
                 )
               )
             ORDER BY o.id LIMIT ?3",
        )?;
        let due = statement
            .query_map((now_ms, library.as_bytes(), limit, latest_due_ms), |row| {
                Ok(Delivery {
                    row: row.get("id")?,
                    listen_id: decode_id_lossy(row, 1)?,
                    attempts: row.get("attempts")?,
                })
            })?
            .collect::<Result<_, _>>()?;
        let next: Option<i64> = connection.query_row(
            "SELECT min(o.next_attempt_at_ms) FROM observation_outbox o
             WHERE o.next_attempt_at_ms IS NOT NULL
               AND o.quarantined_at_ms IS NULL
               AND o.next_attempt_at_ms > ?1 AND o.next_attempt_at_ms <= ?3
               AND (o.target_library_uuid IS NULL OR o.target_library_uuid = ?2)
               AND (
                 o.continues_observation_uuid IS NULL
                 OR NOT EXISTS (
                   SELECT 1 FROM observation_outbox p
                   WHERE p.observation_uuid = o.continues_observation_uuid
                     AND p.id != o.id
                 )
               )",
            (now_ms, library.as_bytes(), latest_due_ms),
            sql_row::scalar,
        )?;
        Ok((due, next))
    })
}

/// The hub has the listen: its closed outbox row goes, in one transaction.
/// When `conflict` is set (the hub already held a different record under this
/// ID), any staged resume pointer or queued continuation naming `listen_id` is
/// cleared in the same transaction.
pub(crate) fn delivered(server: &ServerStore, listen_id: Id, conflict: bool) -> Result<(), Error> {
    server.transact(move |transaction, now_ms, _| {
        transaction.execute(
            "DELETE FROM observation_outbox
             WHERE observation_uuid = ?1 AND ended_at_ms IS NOT NULL",
            [listen_id.as_bytes()],
        )?;
        if conflict {
            forget_resume_in(transaction, listen_id, now_ms)?;
        }
        Ok(())
    })
}

/// A delivery failed transiently: it is tried again at `next_at_ms`.
pub(crate) fn delivery_failed(
    server: &ServerStore,
    row: i64,
    error: String,
    next_at_ms: i64,
) -> Result<(), Error> {
    server.transact(move |transaction, _, _| {
        transaction.execute(
            "UPDATE observation_outbox
             SET attempts = attempts + 1, last_error = ?2, next_attempt_at_ms = ?3
             WHERE id = ?1 AND next_attempt_at_ms IS NOT NULL",
            (row, &error, next_at_ms),
        )?;
        Ok(())
    })
}

/// A delivery was permanently rejected by the hub or could not be read here.
/// Any staged resume pointer or queued continuation naming `listen_id` is
/// cleared in the same transaction so a later listen cannot continue it.
pub(crate) fn delivery_quarantined(
    server: &ServerStore,
    row: i64,
    listen_id: Option<Id>,
    error: String,
    now_ms: i64,
) -> Result<(), Error> {
    server.transact(move |transaction, _, _| {
        transaction.execute(
            "UPDATE observation_outbox
             SET attempts = attempts + 1, last_error = ?2, quarantined_at_ms = ?3
             WHERE id = ?1 AND next_attempt_at_ms IS NOT NULL",
            (row, &error, now_ms),
        )?;
        if let Some(listen_id) = listen_id {
            forget_resume_in(transaction, listen_id, now_ms)?;
        }
        Ok(())
    })
}

pub(crate) fn staged_record(
    connection: &Connection,
    staged: &Staged,
) -> Result<ListenRecord, Error> {
    let actor = match staged.started.actor_session {
        Some(row) => connection
            .query_row(
                "SELECT public_uuid FROM session WHERE id = ?1",
                [row],
                sql_row::scalar::<[u8; 16]>,
            )
            .optional()?
            .map(Id::from_bytes),
        None => None,
    };
    super::outbox::record(staged, actor)
}

fn close_crashed(server: &ServerStore, player: Option<Id>) -> Result<Vec<Id>, Error> {
    server.transact(move |transaction, now_ms, _| {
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
                handoff_mono_ms: None,
            };
            close(
                transaction,
                listen.started.listen_id,
                &listen.heard,
                &ended,
                now_ms,
            )?;
            closed.push(listen.started.listen_id);
            if listen.resume_cleared {
                continue;
            }
            // The place can have been saved past the listen's checkpoint,
            // with a command's receipt: a resume from there would leave what
            // was heard in between out of the history. It goes back to
            // where the listen ended, and never forward, so a stop or a seek
            // back whose own listen was not saved stands.
            transaction.execute(
                "UPDATE playback_session
                 SET resume_observation_uuid = ?1, position_ms = min(position_ms, ?2),
                     updated_at_ms = ?3
                 WHERE player_uuid = ?4
                   AND (listener_uuid = ?6 OR listener_uuid IS NULL)
                   AND current_entry_id = (SELECT id FROM queue_entry
                                           WHERE player_uuid = ?4 AND public_uuid = ?5)",
                (
                    listen.started.listen_id.as_bytes(),
                    listen.checkpoint_position_ms,
                    now_ms,
                    listen.started.player.as_bytes(),
                    listen.started.entry.as_ref().map(Id::as_bytes),
                    listen.started.listener.as_bytes(),
                ),
            )?;
        }
        Ok(closed)
    })
}

/// Every listen currently in `observation_outbox` awaiting delivery (or only
/// quarantined ones when `quarantined_only` is set).
pub fn outbox_listens(
    server: &ServerStore,
    quarantined_only: bool,
) -> Result<Vec<OutboxListen>, Error> {
    struct RawOutboxRow {
        row_id: i64,
        listen_id: Option<Id>,
        attempts: i64,
        created_at_ms: i64,
        next_attempt_at_ms: i64,
        quarantined_at_ms: Option<i64>,
        last_error: Option<String>,
    }
    let map_row = |row: &Row<'_>| -> rusqlite::Result<RawOutboxRow> {
        Ok(RawOutboxRow {
            row_id: row.get("id")?,
            listen_id: decode_id_lossy(row, 1)?,
            attempts: row.get("attempts")?,
            created_at_ms: row.get("queued_at_ms")?,
            next_attempt_at_ms: row.get("next_attempt_at_ms")?,
            quarantined_at_ms: row.get("quarantined_at_ms")?,
            last_error: row.get("last_error")?,
        })
    };
    server.read(move |connection| {
        let rows: Vec<RawOutboxRow> = connection
            .prepare(
                "SELECT id, observation_uuid, attempts, queued_at_ms, next_attempt_at_ms,
                        quarantined_at_ms, last_error
                 FROM observation_outbox
                 WHERE next_attempt_at_ms IS NOT NULL
                   AND (?1 = 0 OR quarantined_at_ms IS NOT NULL)
                 ORDER BY id",
            )?
            .query_map([quarantined_only], map_row)?
            .collect::<Result<_, _>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let quarantined = row.quarantined_at_ms.is_some();
            let status = if quarantined {
                OutboxStatus::Quarantined
            } else if row.attempts > 0 {
                OutboxStatus::Retrying
            } else {
                OutboxStatus::Pending
            };
            let record = match row.listen_id {
                None => Err("corrupt observation_uuid in observation_outbox".to_owned()),
                Some(_) => connection
                    .query_row(
                        &format!("SELECT {STAGED_COLUMNS} FROM observation_outbox WHERE id = ?1"),
                        [row.row_id],
                        staged,
                    )
                    .optional()
                    .map_err(|err| err.to_string())
                    .and_then(|found| match found {
                        Some(ref s) => staged_record(connection, s).map_err(|err| err.to_string()),
                        None => Err("staged listen row is missing".to_owned()),
                    }),
            };
            out.push(OutboxListen {
                row_id: row.row_id,
                listen_id: row.listen_id,
                status,
                attempts: row.attempts,
                created_at_ms: row.created_at_ms,
                next_attempt_at_ms: (!quarantined).then_some(row.next_attempt_at_ms),
                last_error: row.last_error,
                record,
            });
        }
        Ok(out)
    })
}

/// Removes the selected closed listens from `observation_outbox` and clears
/// any staged resume pointer or queued continuation naming them.
pub fn discard_outbox_listens(
    server: &ServerStore,
    selection: OutboxSelection,
) -> Result<Vec<Option<Id>>, Error> {
    server.transact(move |transaction, now_ms, _| {
        let targets = select_outbox_rows(transaction, &selection)?;
        let mut discarded = Vec::with_capacity(targets.len());
        for (row_id, listen_id, _) in targets {
            let deleted = transaction.execute(
                "DELETE FROM observation_outbox
                 WHERE id = ?1 AND ended_at_ms IS NOT NULL",
                [row_id],
            )?;
            if deleted > 0 {
                if let Some(listen_id) = listen_id {
                    forget_resume_in(transaction, listen_id, now_ms)?;
                }
                discarded.push(listen_id);
            }
        }
        Ok(discarded)
    })
}

/// Resets selected listens in `observation_outbox` for immediate retry.
/// Retrying a previously quarantined row also clears any legacy resume pointer
/// or queued continuation naming it.
pub fn retry_outbox_listens(
    server: &ServerStore,
    selection: OutboxSelection,
) -> Result<Vec<Option<Id>>, Error> {
    server.transact(move |transaction, now_ms, _| {
        let targets = select_outbox_rows(transaction, &selection)?;
        let mut retried = Vec::with_capacity(targets.len());
        for (row_id, listen_id, was_quarantined) in targets {
            transaction.execute(
                "UPDATE observation_outbox
                 SET attempts = 0, next_attempt_at_ms = ?2, quarantined_at_ms = NULL
                 WHERE id = ?1 AND next_attempt_at_ms IS NOT NULL",
                (row_id, now_ms),
            )?;
            if was_quarantined && let Some(listen_id) = listen_id {
                forget_resume_in(transaction, listen_id, now_ms)?;
            }
            retried.push(listen_id);
        }
        Ok(retried)
    })
}

fn select_outbox_rows(
    transaction: &Transaction<'_>,
    selection: &OutboxSelection,
) -> Result<Vec<(i64, Option<Id>, bool)>, Error> {
    match selection {
        OutboxSelection::Ids(ids) => {
            let mut found = Vec::new();
            let mut check = transaction.prepare(
                "SELECT id, quarantined_at_ms IS NOT NULL AS quarantined FROM observation_outbox
                 WHERE observation_uuid = ?1 AND next_attempt_at_ms IS NOT NULL",
            )?;
            for listen_id in ids {
                if let Some((row_id, quarantined)) = check
                    .query_row([listen_id.as_bytes()], |row| {
                        Ok((row.get::<_, i64>("id")?, row.get::<_, bool>("quarantined")?))
                    })
                    .optional()?
                    && !found.iter().any(|(existing, _, _)| *existing == row_id)
                {
                    found.push((row_id, Some(*listen_id), quarantined));
                }
            }
            Ok(found)
        }
        OutboxSelection::Quarantined | OutboxSelection::All => Ok(transaction
            .prepare(
                "SELECT id, observation_uuid, quarantined_at_ms IS NOT NULL AS quarantined
                 FROM observation_outbox
                 WHERE next_attempt_at_ms IS NOT NULL
                   AND (?1 = 0 OR quarantined_at_ms IS NOT NULL)
                 ORDER BY id",
            )?
            .query_map([matches!(selection, OutboxSelection::Quarantined)], |row| {
                Ok((
                    row.get("id")?,
                    decode_id_lossy(row, 1)?,
                    row.get("quarantined")?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::queue::{Queue, Random};
    use crate::testing::FixedClock;
    use ritornel_store::OsEntropy;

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
            context_uuid: None,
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
        match write_queue(store, PLAYER, change, |revision| revision.to_string()).unwrap() {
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
                hardware_kind: None,
                via: None,
                output_name: None,
                platform: None,
                appearance: Id::from_bytes([0xa0; 16]),
                asset: Id::from_bytes([0xa5; 16]),
                source_item: Id::from_bytes([0x51; 16]),
                source_revision: 1,
                started_at_ms: T0,
                zone_name: None,
                started_mono_ms: 1_000,
                boot: Id::from_bytes([0xba; 16]),
                start_reason: StartReason::UserPick,
                continues: None,
                start_position_ms: 0,
                track_duration_ms: 200_000,
                context_kind: ContextKind::Artist,
                context_uuid: None,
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
        save_listens(&store, PLAYER, vec![opened(0xd1)], place, 1_000).unwrap();
        // A second is refused while the first is open.
        assert!(save_listens(&store, PLAYER, vec![opened(0xd2)], place, 1_000).is_err());
        // Once the first is closed, as the next run closes it, it can open.
        assert_eq!(
            close_crashed_listens(&store).unwrap(),
            [Id::from_bytes([0xd1; 16])]
        );
        save_listens(&store, PLAYER, vec![opened(0xd2)], place, 2_000).unwrap();
        assert_eq!(undelivered_listens(&store).unwrap(), 1);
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
        save_player_place(&store, PLAYER, (Some(queue[1].row), 10_000, None)).unwrap();
        let (skipped, open) = (Id::from_bytes([0xd3; 16]), Id::from_bytes([0xd4; 16]));
        let entry = queue[1].entry_id;
        store
            .transact(move |transaction, _, _| {
                let stage = "INSERT INTO observation_outbox (
                       observation_uuid, queue_entry_uuid, listener_uuid, played_on_server_uuid,
                       player_uuid, track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                       source_revision_number, started_at_ms, zone_name, started_mono_ms,
                       boot_uuid, start_reason, start_position_ms, track_duration_ms, played_ms,
                       heard_ranges_json, max_position_ms, context_kind, shuffle,
                       checkpoint_position_ms, checkpoint_at_ms, checkpoint_mono_ms,
                       end_position_ms, end_reason, ended_at_ms, ended_mono_ms,
                       next_attempt_at_ms, queued_at_ms)
                     VALUES (?1, ?2, zeroblob(16), zeroblob(16),
                       x'5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e',
                       x'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0',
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

        let read = |listen| staged_listen(&store, listen).unwrap().unwrap();
        let before = read(skipped);
        assert_eq!(before.started.entry, None);
        assert_eq!(
            before.ended,
            Some(Ended {
                end_position_ms: 100_000,
                end_reason: EndReason::Next,
                ended_at_ms: T0 + 100_000,
                ended_mono_ms: None,
                handoff_mono_ms: None,
            })
        );
        assert_eq!(
            (
                before.heard.played_ms,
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
        assert_eq!(undelivered_listens(&store).unwrap(), 1);

        // The next run closes it where and when its last checkpoint was,
        // with no clock reading to give, and a resume of the session's
        // entry continues it.
        assert_eq!(close_crashed_listens(&store).unwrap(), [open]);
        let closed = read(open);
        assert_eq!(
            closed.ended,
            Some(Ended {
                end_position_ms: 10_000,
                end_reason: EndReason::Crash,
                ended_at_ms: T0 + 110_000,
                ended_mono_ms: None,
                handoff_mono_ms: None,
            })
        );
        assert_eq!(closed.heard, left.heard);
        assert_eq!(
            playback_session(&store, PLAYER).unwrap().resume_listen,
            Some(open)
        );
        assert_eq!(undelivered_listens(&store).unwrap(), 2);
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
            hardware_kind: None,
            via: None,
            output_name: None,
            platform: None,
            appearance: Id::from_bytes([0xa0; 16]),
            asset: Id::from_bytes([0xa5; 16]),
            source_item: Id::from_bytes([0x51; 16]),
            source_revision: 1,
            started_at_ms: T0,
            zone_name: None,
            started_mono_ms: 1_000,
            boot: Id::from_bytes([0xba; 16]),
            start_reason: StartReason::UserPick,
            continues: None,
            start_position_ms: 0,
            track_duration_ms: 200_000,
            context_kind: ContextKind::Album,
            context_uuid: None,
            shuffle: false,
            library: None,
        };
        // Saved as it opened, and again five seconds in: the second save
        // says what the first did, and more.
        for (ms, ranges) in [(0, "[]"), (5_000, "[[0,5000]]")] {
            let saved = Saved {
                started: started.clone(),
                heard: Heard {
                    played_ms: ms,
                    ranges_json: ranges.to_owned(),
                    max_position_ms: ms,
                    ..Heard::default()
                },
                position_ms: ms,
                ended: None,
            };
            let place = (Some(queue[0].row), ms, None);
            save_listens(&store, PLAYER, vec![saved], place, 1_000 + ms).unwrap();
        }
        // The session moved on to the second entry, and saved a place there,
        // before the run died with the first entry's listen open.
        save_player_place(&store, PLAYER, (Some(queue[1].row), 42_000, None)).unwrap();
        assert_eq!(close_crashed_listens(&store).unwrap(), [started.listen_id]);
        let closed = staged_listen(&store, started.listen_id).unwrap().unwrap();
        assert_eq!(closed.heard.played_ms, 5_000);
        assert_eq!(closed.ended.unwrap().end_position_ms, 5_000);
        let session = playback_session(&store, PLAYER).unwrap();
        assert_eq!((session.resume_listen, session.position_ms), (None, 42_000));
    }

    #[test]
    fn unknown_stored_word_names_column_and_word() {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(T0)),
            Arc::new(crate::testing::CountingEntropy::default()),
        )
        .unwrap();
        save_player_place(&store, PLAYER, (None, 0, None)).unwrap();
        store
            .transact(|tx, _, _| {
                tx.execute_batch(
                    "PRAGMA ignore_check_constraints = ON;
                     UPDATE playback_session SET repeat = 'later';
                     PRAGMA ignore_check_constraints = OFF;",
                )?;
                Ok(())
            })
            .unwrap();
        let refused = playback_session(&store, PLAYER).unwrap_err().to_string();
        assert!(refused.contains("repeat holds `later`"), "{refused}");
    }

    #[test]
    fn outbox_depths_distinguishes_ready_backed_off_and_quarantined_rows() {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(T0)),
            Arc::new(crate::testing::CountingEntropy::default()),
        )
        .unwrap();
        assert_eq!(outbox_depths(&store, T0).unwrap(), OutboxDepths::default());

        store
            .transact(|tx, _, _| {
                for (tag, next_at, quarantined_at) in [
                    (0x01u8, T0 - 1_000, None),  // due (pending + ready)
                    (0x02u8, T0, None),          // due now (pending + ready)
                    (0x03u8, T0 + 60_000, None), // backed off (pending only)
                    (0x04u8, T0, Some(T0)),      // quarantined
                ] {
                    tx.execute(
                        "INSERT INTO observation_outbox (
                           observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                           track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                           source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                           start_reason, start_position_ms, track_duration_ms, context_kind,
                           shuffle, checkpoint_position_ms, checkpoint_at_ms,
                           end_position_ms, end_reason, ended_at_ms,
                           next_attempt_at_ms, queued_at_ms, quarantined_at_ms)
                         VALUES (?1, zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16),
                           zeroblob(16), 'master', zeroblob(16), 1, ?3, 0, zeroblob(16),
                           'user_pick', 0, 1000, 'manual', 0, 0, ?3, 0, 'finished', ?3,
                           ?2, ?3, ?4)",
                        (
                            Id::from_bytes([tag; 16]).as_bytes(),
                            next_at,
                            T0,
                            quarantined_at,
                        ),
                    )?;
                }
                Ok(())
            })
            .unwrap();

        assert_eq!(
            outbox_depths(&store, T0).unwrap(),
            OutboxDepths {
                pending: 3,
                ready: 2,
                quarantined: 1,
            }
        );
    }

    #[test]
    fn observation_outbox_round_trips_all_schema_capture_kinds_and_vias() {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(T0)),
            Arc::new(crate::testing::CountingEntropy::default()),
        )
        .unwrap();
        let (queue, _) = replace(&store, 0xc7, 1, ContextKind::Album, None);
        let place = (Some(queue[0].row), 5_000, None);

        let save_route = |listen_id: Id,
                          kind: CaptureHardwareKind,
                          via: CapturePlayedVia,
                          output_name: &str,
                          platform: Platform| {
            let saved = Saved {
                started: Started {
                    listen_id,
                    entry: Some(queue[0].entry_id),
                    listener: Id::from_bytes([0x11; 16]),
                    actor_session: None,
                    played_on_server: PLAYER,
                    player: PLAYER,
                    copy_kind: CopyKind::Master,
                    hardware_kind: Some(kind),
                    via: Some(via),
                    output_name: Some(output_name.to_owned()),
                    platform: Some(platform),
                    appearance: Id::from_bytes([0xa0; 16]),
                    asset: Id::from_bytes([0xa5; 16]),
                    source_item: Id::from_bytes([0x51; 16]),
                    source_revision: 1,
                    started_at_ms: T0,
                    zone_name: None,
                    started_mono_ms: 1_000,
                    boot: Id::from_bytes([0xba; 16]),
                    start_reason: StartReason::UserPick,
                    continues: None,
                    start_position_ms: 0,
                    track_duration_ms: 200_000,
                    context_kind: ContextKind::Album,
                    context_uuid: None,
                    shuffle: false,
                    library: None,
                },
                heard: Heard {
                    played_ms: 5_000,
                    ranges_json: "[[0,5000]]".to_owned(),
                    max_position_ms: 5_000,
                    ..Heard::default()
                },
                position_ms: 5_000,
                ended: Some(Ended {
                    end_position_ms: 5_000,
                    end_reason: EndReason::Finished,
                    ended_at_ms: T0 + 5_000,
                    ended_mono_ms: Some(6_000),
                    handoff_mono_ms: None,
                }),
            };
            save_listens(&store, PLAYER, vec![saved], place, 6_000).unwrap();
        };

        for (i, kind) in CaptureHardwareKind::ALL.iter().copied().enumerate() {
            let via = CapturePlayedVia::ALL[i % CapturePlayedVia::ALL.len()];
            let listen_id = Id::from_bytes([0xa0 + i as u8; 16]);
            save_route(listen_id, kind, via, "USB DAC", Platform::Mac);
            let staged_row = staged_listen(&store, listen_id).unwrap().unwrap();
            assert_eq!(staged_row.started.hardware_kind, Some(kind));
            assert_eq!(staged_row.started.via, Some(via));
        }

        for (i, via) in CapturePlayedVia::ALL.iter().copied().enumerate() {
            let listen_id = Id::from_bytes([0xb0 + i as u8; 16]);
            save_route(
                listen_id,
                CaptureHardwareKind::Headphones,
                via,
                "Headphones",
                Platform::Ios,
            );
        }

        let listed = outbox_listens(&store, false).unwrap();
        assert_eq!(
            listed.len(),
            CaptureHardwareKind::ALL.len() + CapturePlayedVia::ALL.len()
        );
        for (i, kind) in CaptureHardwareKind::ALL.iter().copied().enumerate() {
            let expected_via = CapturePlayedVia::ALL[i % CapturePlayedVia::ALL.len()];
            let rec = listed[i].record.as_ref().unwrap();
            assert_eq!(rec.hardware_kind, Some(kind));
            assert_eq!(rec.via, Some(expected_via));
            let json = serde_json::to_string(rec).unwrap();
            let round_tripped: ListenRecord = serde_json::from_str(&json).unwrap();
            assert_eq!(round_tripped.hardware_kind, Some(kind));
            assert_eq!(round_tripped.via, Some(expected_via));
        }
        let offset = CaptureHardwareKind::ALL.len();
        for (i, via) in CapturePlayedVia::ALL.iter().copied().enumerate() {
            let rec = listed[offset + i].record.as_ref().unwrap();
            assert_eq!(rec.hardware_kind, Some(CaptureHardwareKind::Headphones));
            assert_eq!(rec.via, Some(via));
            let json = serde_json::to_string(rec).unwrap();
            let round_tripped: ListenRecord = serde_json::from_str(&json).unwrap();
            assert_eq!(
                round_tripped.hardware_kind,
                Some(CaptureHardwareKind::Headphones)
            );
            assert_eq!(round_tripped.via, Some(via));
        }
    }

    fn stage_open_listen(
        store: &ServerStore,
        entry: &Entry,
        listen_id: Id,
        listener: Id,
        checkpoint_ms: i64,
    ) {
        let saved = Saved {
            started: Started {
                listen_id,
                entry: Some(entry.entry_id),
                listener,
                actor_session: None,
                played_on_server: PLAYER,
                player: PLAYER,
                appearance: Id::from_bytes([0xa0; 16]),
                asset: Id::from_bytes([0xa5; 16]),
                copy_kind: CopyKind::Master,
                hardware_kind: None,
                via: None,
                output_name: None,
                platform: None,
                source_item: Id::from_bytes([0x51; 16]),
                source_revision: 1,
                started_at_ms: T0,
                zone_name: None,
                started_mono_ms: 1_000,
                boot: Id::from_bytes([0xba; 16]),
                start_reason: StartReason::UserPick,
                continues: None,
                start_position_ms: 0,
                track_duration_ms: 200_000,
                context_kind: ContextKind::Album,
                context_uuid: None,
                shuffle: false,
                library: None,
            },
            heard: Heard {
                played_ms: checkpoint_ms,
                ranges_json: format!("[[0,{checkpoint_ms}]]"),
                max_position_ms: checkpoint_ms,
                ..Heard::default()
            },
            position_ms: checkpoint_ms,
            ended: None,
        };
        save_listens(
            store,
            PLAYER,
            vec![saved],
            (Some(entry.row), checkpoint_ms, None),
            1_000 + checkpoint_ms,
        )
        .unwrap();
    }

    #[test]
    fn close_crashed_recovers_legacy_zero_position_without_listener() {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(T0)),
            Arc::new(crate::testing::CountingEntropy::default()),
        )
        .unwrap();
        let (queue, _) = replace(&store, 0xc7, 2, ContextKind::Album, None);
        save_player_place(&store, PLAYER, (Some(queue[1].row), 0, None)).unwrap();
        let legacy_open = Id::from_bytes([0xe1; 16]);
        stage_open_listen(
            &store,
            &queue[1],
            legacy_open,
            Id::from_bytes([0x11; 16]),
            0,
        );
        assert_eq!(close_crashed_listens(&store).unwrap(), [legacy_open]);
        let session = playback_session(&store, PLAYER).unwrap();
        assert_eq!(
            (session.listener, session.resume_listen),
            (None, Some(legacy_open))
        );
    }

    #[test]
    fn close_crashed_reassigned_listener_skips_cleared_but_recovers_reused_rowid() {
        let store = ServerStore::open_in_memory(
            Arc::new(FixedClock::at(T0)),
            Arc::new(crate::testing::CountingEntropy::default()),
        )
        .unwrap();
        let (queue, _) = replace(&store, 0xc8, 2, ContextKind::Album, None);
        let listener_a = Id::from_bytes([0x33; 16]);
        let cleared_open = Id::from_bytes([0xe3; 16]);
        set_listener(&store, PLAYER, listener_a).unwrap();
        stage_open_listen(&store, &queue[1], cleared_open, listener_a, 7_000);
        clear_listener(&store, PLAYER).unwrap();
        set_listener(&store, PLAYER, listener_a).unwrap();

        assert_eq!(close_crashed_listens(&store).unwrap(), [cleared_open]);
        let after_reassign = playback_session(&store, PLAYER).unwrap();
        assert_eq!(
            (
                after_reassign.listener,
                after_reassign.position_ms,
                after_reassign.resume_listen
            ),
            (Some(listener_a), 0, None)
        );

        delivered(&store, cleared_open, false).unwrap();
        let cleared_row_left: i64 = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM observation_outbox WHERE observation_uuid = ?1",
                    [cleared_open.as_bytes()],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(cleared_row_left, 0);

        let reused_row_listen = Id::from_bytes([0xe4; 16]);
        stage_open_listen(&store, &queue[1], reused_row_listen, listener_a, 9_000);
        let row_id: i64 = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT id FROM observation_outbox WHERE observation_uuid = ?1",
                    [reused_row_listen.as_bytes()],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(row_id, 1);

        assert_eq!(close_crashed_listens(&store).unwrap(), [reused_row_listen]);
        let recovered = playback_session(&store, PLAYER).unwrap();
        assert_eq!(
            (
                recovered.listener,
                recovered.position_ms,
                recovered.resume_listen
            ),
            (Some(listener_a), 9_000, Some(reused_row_listen))
        );
    }
}
