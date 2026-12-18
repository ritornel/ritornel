//! The records of what is synced: the targets and how each is known, their
//! epochs, and each run with its frozen actions. A run writes here before it
//! asks a device for anything, and again once the device has answered.

use std::collections::HashMap;

use ritornel_contract::DeviceUnmanagedFile;
use ritornel_contract::{
    DeviceChoice, DeviceFormat, DeviceKind, DeviceLastSync, DeviceLogClock, DeviceLogging,
    DeviceOnConnect, DeviceOnLibraryChange, DeviceOutcome, DevicePurpose, DeviceSettings,
    DeviceSetup, DeviceWhenFull, OpenEnum, SyncActionErrorCode, SyncActionKind as Kind,
    SyncActionReason as Reason, SyncRuleSpec, SyncRunError, SyncRunErrorCode, SyncStepName,
};
use ritornel_device::{
    Expected, Object, ObjectKey, ObjectKeyKind, PlaySource, Signature, Token, VolumeIdentity,
};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::preview::{PlanRow, RowDetail};
use super::recover::Settled;
use super::store::{
    InDoubt, RecordOutcome, SavedQuery, SettledRun, epoch, issued, request, shown, sql_bytes,
    target_row,
};
use crate::library_store::Write;
use crate::transcode::ProjectionKey;
use crate::{Error, Id, LibraryStore, WriteRequest, Written};

/// A word of the contract's, as it is stored.
pub(super) fn word<T: Serialize>(value: &T) -> Result<String, Error> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(word) => Ok(word),
        _ => Err(Error::Corrupt("a stored word is not one")),
    }
}

/// A stored word, read back.
pub(super) fn of_word<T: DeserializeOwned>(word: String) -> Result<T, Error> {
    Ok(serde_json::from_value(serde_json::Value::String(word))?)
}

/// A word of an open list, as it is stored. One this server does not know is
/// refused, never stored.
pub(super) fn known_word<T: OpenEnum>(value: &T) -> Result<&'static str, Error> {
    (value.known_str()).ok_or(Error::Corrupt(
        "a word this server does not know is not stored",
    ))
}

fn unsigned(number: Option<i64>) -> Option<u64> {
    number.and_then(|number| u64::try_from(number).ok())
}

fn id_at(row: &Row<'_>, at: usize) -> rusqlite::Result<Option<Id>> {
    Ok(row.get::<_, Option<[u8; 16]>>(at)?.map(Id::from_bytes))
}

/// How an MTP device is known across sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtpIdentity {
    /// USB serial string.
    pub serial: String,
    /// USB vendor ID.
    pub usb_vid: u16,
    /// USB product ID.
    pub usb_pid: u16,
}

/// How one transport knows a target again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetIdentity {
    /// Its volume, for a player or a removable folder.
    pub volume: VolumeIdentity,
    /// Its MTP USB identity, for an MTP player.
    pub mtp: Option<MtpIdentity>,
    /// The server an always-present folder is on.
    pub host: Option<Id>,
    /// A folder's root, as its marker names it.
    pub root: Option<Token>,
    /// Where a removable folder is on its volume. Empty for the volume's own
    /// root.
    pub relative_path: Option<String>,
}

/// An identity to keep.
pub type NewIdentity = TargetIdentity;

/// What a device said of itself when it was last read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredProbe {
    /// When it was read.
    pub read_at_ms: i64,
    /// Its model.
    pub model: Option<String>,
    /// Its firmware.
    pub firmware: Option<String>,
    /// How it was connected, as a word.
    pub mode: Option<String>,
    /// Whether it logs what it plays.
    pub logging: DeviceLogging,
    /// Its clock, where it showed one.
    pub device_ms: Option<i64>,
    /// Its host's, at the same moment.
    pub host_ms: Option<i64>,
    /// Which clock the device reported its play log uses, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_clock: Option<DeviceLogClock>,
    /// The host's IANA time zone when the probe was read, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_zone: Option<String>,
    /// Anything else to know, each a word.
    pub notes: Vec<String>,
    /// Its filesystem.
    pub filesystem: Option<String>,
    /// How fast its connection was, as a word.
    pub speed: Option<String>,
    /// What a file's length is rounded up to on it.
    pub cluster_bytes: u64,
    /// What was read, verbatim.
    pub raw: Vec<(String, String)>,
}

/// A run, as it is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRunRecord {
    /// The run.
    pub id: Id,
    /// Its job.
    pub job: Id,
    /// How it ended. `None` while it is open.
    pub outcome: Option<DeviceOutcome>,
    /// Why, where it failed, was cut off, or did not start.
    pub error: Option<SyncRunError>,
    /// Whether it began a new epoch.
    pub begin_again: bool,
    /// The last step the run reached.
    pub last_step: Option<SyncStepName>,
    /// How many actions it has.
    pub actions_total: u64,
    /// How many are done.
    pub actions_done: u64,
    /// How many failed.
    pub actions_failed: u64,
    /// The bytes it writes.
    pub bytes_total: u64,
    /// The bytes written.
    pub bytes_done: u64,
    /// When it was opened.
    pub opened_at_ms: i64,
    /// When it ended.
    pub ended_at_ms: Option<i64>,
}

/// One target, whole.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncTarget {
    /// The target.
    pub id: Id,
    /// What sort it is.
    pub kind: DeviceKind,
    /// Its family.
    pub family: String,
    /// Whether its storage can be taken away.
    pub removable: bool,
    /// Its name.
    pub name: String,
    /// Its picture, where one was chosen.
    pub icon_key: Option<String>,
    /// Whether it is Ritornel's yet.
    pub setup: DeviceSetup,
    /// Its settings.
    pub settings: DeviceSettings,
    /// How its files are laid out.
    pub layout: String,
    /// The folder they are under.
    pub music_root: String,
    /// The write speed last measured.
    pub write_bps: Option<u64>,
    /// Its size when last seen.
    pub capacity_bytes: Option<u64>,
    /// What was free on it.
    pub free_bytes: Option<u64>,
    /// What it said of itself.
    pub probe: Option<StoredProbe>,
    /// How it is known.
    pub identities: Vec<TargetIdentity>,
    /// Its open epoch: the number and the root.
    pub epoch: Option<(u64, Token)>,
    /// What it holds, in order.
    pub rules: Vec<SyncRuleSpec>,
    /// Incremented each time `rules` is saved.
    pub rules_revision: u64,
    /// How many tracks Ritornel wrote are on it.
    pub tracks: u64,
    /// How many albums those are of.
    pub albums: u64,
    /// The run under way, or the last.
    pub last_run: Option<SyncRunRecord>,
    /// When it was first seen.
    pub created_at_ms: i64,
}

/// A target to keep from now on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTarget {
    /// What sort it is.
    pub kind: DeviceKind,
    /// Its family.
    pub family: String,
    /// Whether its storage can be taken away.
    pub removable: bool,
    /// Its name.
    pub name: String,
    /// Its format.
    pub format: DeviceFormat,
    /// What a folder is for.
    pub purpose: Option<DevicePurpose>,
    /// The longest side of an embedded picture.
    pub cover_px: Option<u32>,
    /// Non-empty layout word recorded for the target (`"artist_album"` for
    /// path-keyed devices, `"device"` for persistent-key devices).
    pub layout: String,
    /// The folder its files are under. Empty for the storage itself.
    pub music_root: String,
    /// How it is known.
    pub identity: NewIdentity,
}

/// What of a target changes. `None` keeps each as it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TargetChanges {
    /// Its name.
    pub name: Option<String>,
    /// Its picture.
    pub icon_key: Option<Option<String>>,
    /// Whether it is set up, ignored or neither.
    pub setup: Option<DeviceSetup>,
    /// What it holds.
    pub rules: Option<Vec<SyncRuleSpec>>,
    /// When given, `rules` is only replaced if the target's `rules_revision`
    /// matches; otherwise [`Error::StaleSyncRules`] is returned.
    pub expected_rules_revision: Option<u64>,
    /// Its format.
    pub format: Option<DeviceFormat>,
    /// What a folder is for. Only a purpose other than the one kept brings
    /// its format and picture size, where those are not given too.
    pub purpose: Option<DevicePurpose>,
    /// The longest side of an embedded picture.
    pub cover_px: Option<Option<u32>>,
    /// Whether an MP3 also ends in an ID3v1 tag.
    pub id3v1: Option<bool>,
    /// What is kept free.
    pub reserve_bytes: Option<Option<u64>>,
    /// The most an always-present folder may hold.
    pub limit_bytes: Option<Option<u64>>,
    /// What happens when what is wanted does not fit.
    pub when_full: Option<DeviceWhenFull>,
    /// What happens when it is attached.
    pub on_connect: Option<DeviceOnConnect>,
    /// What happens when the library changes.
    pub on_library_change: Option<DeviceOnLibraryChange>,
    /// Whether its plays are read.
    pub read_plays: Option<bool>,
    /// Whether they are sent.
    pub scrobble_plays: Option<bool>,
    /// Which clock its play log is written in.
    pub log_clock: Option<DeviceLogClock>,
    /// After how many days away it is asked for.
    pub remind_after_days: Option<Option<u32>>,
}

/// What a read of a device found, to keep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRecord {
    /// Its size.
    pub capacity_bytes: u64,
    /// What is free on it.
    pub free_bytes: u64,
    /// What it said of itself.
    pub probe: StoredProbe,
    /// Whether this read is all there is of it: a device whose log is read
    /// has that read kept with the log.
    pub whole: bool,
}

/// A run to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenRun {
    /// The run.
    pub run: Id,
    /// Its command, made from its job's ID.
    pub command: Id,
    /// Its job.
    pub job: Id,
    /// The target.
    pub target: Id,
    /// The server the device is on.
    pub host: Id,
    /// The plan that was asked for.
    pub plan_revision: u64,
    /// Whether it begins a new epoch.
    pub begin_again: bool,
    /// Whether a plan that does not fit is cut.
    pub accept_cut: bool,
    /// Whether replaces for tags or a picture alone wait.
    pub skip_retags: bool,
}

/// What a run stands on, and its actions.
#[derive(Debug, Clone, PartialEq)]
pub struct FrozenRun {
    /// The device session.
    pub session: Token,
    /// The inventory every write stands on.
    pub inventory: Token,
    /// When that was taken.
    pub inventory_at_ms: i64,
    /// The library's revision.
    pub library_revision: i64,
    /// What the device said of itself.
    pub probe: StoredProbe,
    /// Its actions, in order.
    pub actions: Vec<FrozenAction>,
}

/// One action as it is frozen.
#[derive(Debug, Clone, PartialEq)]
pub struct FrozenAction {
    /// What it does, and what its row shows.
    pub row: PlanRow,
    /// The appearance's row.
    pub appearance: Option<i64>,
    /// The master's source item and the revision of it, by their rows.
    pub source: Option<(i64, i64)>,
    /// The file it ends, by its row.
    pub object: Option<i64>,
    /// What is written is told by this.
    pub key: Option<ProjectionKey>,
    /// What it may destroy.
    pub expect_old: Option<Signature>,
    /// Whether the run does it. One it does not is left out, for this
    /// reason.
    pub left_out: Option<SyncActionErrorCode>,
}

/// An action to mark issued, by its place in the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// Its place.
    pub ordinal: u64,
    /// What it must leave. `None` for a remove or retag.
    pub expect_new: Option<Expected>,
    /// Pre-existing keys on the device with the same byte length as
    /// `expect_new` for a device-assigned write, which crash recovery must
    /// never claim.
    pub exclude_keys: Vec<ObjectKey>,
    /// Carried `(play_count, rating)` for a `Replace` on a counter-based
    /// player, persisted before `put` so crash recovery preserves the baseline.
    pub carry: Option<(u32, u16)>,
}

/// What became of an action of a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowResult {
    /// Its place in the run.
    pub ordinal: u64,
    /// What became of it: of one that was issued, what the device shows, and
    /// of one that was not, `None`.
    pub settled: Option<Settled>,
    /// The key the device assigned or wrote the object at, when `settled` is
    /// `Settled::Done` for an add or replace.
    pub written_key: Option<ObjectKey>,
    /// Why, where it was not done: the state it ends in, its error code, and
    /// what the system said.
    pub failed: Option<(&'static str, SyncActionErrorCode, Option<String>)>,
}

/// What a track is shown by in a row of a plan or a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncLabel {
    /// Its title.
    pub title: Option<String>,
    /// Its artist.
    pub artist: Option<String>,
    /// Its album's title.
    pub album: Option<String>,
    /// Its album's artist.
    pub album_artist: Option<String>,
    /// Its cover.
    pub art: Option<Id>,
    /// How many tracks its album has.
    pub album_tracks: Option<u64>,
}

/// One track currently on a synced device, aggregated per canonical appearance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncMusicItem {
    /// The canonical appearance's row ID.
    pub appearance_row: i64,
    /// The canonical appearance's public ID.
    pub appearance_id: Id,
    /// The canonical release's public ID, if on an album.
    pub album_id: Option<Id>,
    /// The track's title.
    pub title: Option<String>,
    /// The track's artist.
    pub artist: Option<String>,
    /// The album's title.
    pub album: Option<String>,
    /// The album's artist.
    pub album_artist: Option<String>,
    /// The cover.
    pub art_id: Option<Id>,
    /// The disc number.
    pub disc_number: Option<u32>,
    /// The track number.
    pub track_number: Option<u32>,
    /// How many tracks the album has in the library.
    pub album_tracks: Option<u64>,
    /// Total bytes across live objects for this appearance on the device.
    pub bytes: u64,
    /// Newest write timestamp across live objects for this appearance.
    pub written_at_ms: i64,
}

/// The ID of an action's row in a run: the action is the same in every plan
/// it is in, and the rows of two runs are not.
pub fn run_row_id(run: Id, action: Id) -> Id {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ritornel-sync-run-action");
    hasher.update(run.as_bytes());
    hasher.update(action.as_bytes());
    let digest = hasher.finalize();
    Id::from_bytes(digest.as_bytes().first_chunk().copied().unwrap_or_default())
}

const TARGET: &str =
    "SELECT t.id, t.public_uuid, t.kind, t.family, t.removable, t.name, t.icon_key,
        t.setup, t.format_json, t.folder_purpose, t.cover_px, t.id3v1, t.reserve_bytes,
        t.limit_bytes, t.when_full, t.on_connect, t.on_library_change, t.read_plays,
        t.scrobble_plays, t.remind_after_days, t.layout, t.music_root, t.write_bps,
        t.capacity_bytes, t.free_bytes, t.probe_json, t.created_at_ms, t.log_clock,
        t.rules_revision
     FROM device t WHERE t.setup <> 'forgotten'";

const RUN: &str = "SELECT r.public_uuid, r.job_uuid, r.outcome, r.error_code, r.error_detail,
        r.begin_again, r.actions_total, r.actions_done, r.actions_failed, r.bytes_total,
        r.bytes_done, r.opened_at_ms, r.ended_at_ms, r.last_step
     FROM sync_run r";

type RawRun = (
    SyncRunRecord,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn run(row: &Row<'_>) -> rusqlite::Result<RawRun> {
    let count = |at: usize| Ok::<_, rusqlite::Error>(unsigned(row.get(at)?).unwrap_or(0));
    Ok((
        SyncRunRecord {
            id: Id::from_bytes(row.get(0)?),
            job: Id::from_bytes(row.get(1)?),
            outcome: None,
            error: None,
            begin_again: row.get(5)?,
            last_step: None,
            actions_total: count(6)?,
            actions_done: count(7)?,
            actions_failed: count(8)?,
            bytes_total: count(9)?,
            bytes_done: count(10)?,
            opened_at_ms: row.get(11)?,
            ended_at_ms: row.get(12)?,
        },
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(13)?,
    ))
}

fn with_outcome(
    (mut run, outcome, error_code, error_detail, last_step): RawRun,
) -> Result<SyncRunRecord, Error> {
    run.outcome = outcome.map(of_word).transpose()?;
    run.error = error_code.map(|code| SyncRunError {
        code: SyncRunErrorCode::parse(&code),
        detail: error_detail,
    });
    run.last_step = last_step.as_deref().map(SyncStepName::parse);
    Ok(run)
}

/// A target's row, before what is read beside it.
struct Bare {
    row: i64,
    target: SyncTarget,
    words: Words,
}

/// What of a row is read as the contract has it.
struct Words {
    kind: String,
    setup: String,
    format: String,
    purpose: Option<String>,
    when_full: String,
    on_connect: Option<String>,
    on_library_change: Option<String>,
    log_clock: Option<String>,
    probe: Option<String>,
}

fn bare(row: &Row<'_>) -> rusqlite::Result<Bare> {
    use ritornel_contract::DeviceHiRes;
    let px = |at: usize| -> rusqlite::Result<Option<u32>> {
        Ok(row
            .get::<_, Option<i64>>(at)?
            .and_then(|n| u32::try_from(n).ok()))
    };
    Ok(Bare {
        row: row.get(0)?,
        target: SyncTarget {
            id: Id::from_bytes(row.get(1)?),
            kind: DeviceKind::Folder,
            family: row.get(3)?,
            removable: row.get(4)?,
            name: row.get(5)?,
            icon_key: row.get(6)?,
            setup: DeviceSetup::New,
            settings: DeviceSettings {
                format: DeviceFormat::Lossless {
                    hi_res: DeviceHiRes::AsIs,
                }
                .into(),
                folder_purpose: None,
                cover_px: px(10)?,
                id3v1: row.get(11)?,
                reserve_bytes: unsigned(row.get(12)?),
                limit_bytes: unsigned(row.get(13)?),
                when_full: DeviceWhenFull::Ask,
                on_connect: None,
                on_library_change: None,
                read_plays: row.get(17)?,
                scrobble_plays: row.get(18)?,
                log_clock: None,
                remind_after_days: px(19)?,
            },
            layout: row.get(20)?,
            music_root: row.get(21)?,
            write_bps: unsigned(row.get(22)?),
            capacity_bytes: unsigned(row.get(23)?),
            free_bytes: unsigned(row.get(24)?),
            probe: None,
            identities: Vec::new(),
            epoch: None,
            rules: Vec::new(),
            rules_revision: unsigned(row.get(28)?).unwrap_or(0),
            tracks: 0,
            albums: 0,
            last_run: None,
            created_at_ms: row.get(26)?,
        },
        words: Words {
            kind: row.get(2)?,
            setup: row.get(7)?,
            format: row.get(8)?,
            purpose: row.get(9)?,
            when_full: row.get(14)?,
            on_connect: row.get(15)?,
            on_library_change: row.get(16)?,
            log_clock: row.get(27)?,
            probe: row.get(25)?,
        },
    })
}

impl Bare {
    /// What the target is and where, with its row: its rules, counts and
    /// last run are left empty.
    fn place(self, connection: &Connection) -> Result<(i64, SyncTarget), Error> {
        let Self {
            row,
            mut target,
            words,
        } = self;
        target.kind = of_word(words.kind)?;
        target.setup = of_word(words.setup)?;
        // Read as the closed type: a stored format is one this server wrote.
        target.settings.format = serde_json::from_str::<DeviceFormat>(&words.format)?.into();
        target.settings.folder_purpose = words.purpose.and_then(|word| match of_word(word.clone()) {
            Ok(purpose) => Some(purpose),
            Err(_) => {
                tracing::warn!(target = %target.id, purpose = %word, "ignoring unknown stored folder purpose");
                None
            }
        });
        target.settings.when_full = of_word(words.when_full)?;
        target.settings.on_connect = words.on_connect.map(of_word).transpose()?;
        target.settings.on_library_change = words.on_library_change.map(of_word).transpose()?;
        target.settings.log_clock = words.log_clock.map(of_word).transpose()?;
        target.probe = words
            .probe
            .map(|probe| serde_json::from_str(&probe))
            .transpose()?;
        target.identities = identities(connection, row)?;
        target.epoch = epoch(connection, row)?.map(|(_, number, root)| (number, root));
        Ok((row, target))
    }

    fn whole(self, connection: &Connection) -> Result<SyncTarget, Error> {
        let (row, mut target) = self.place(connection)?;
        target.rules = rules(connection, row)?;
        (target.tracks, target.albums) = connection.query_row(
            "SELECT count(DISTINCT now.id), count(DISTINCT rel.id)
             FROM device_object so
             JOIN device_epoch e ON e.id = so.epoch_id AND e.ended_at_ms IS NULL
             LEFT JOIN entity_successor sta ON sta.entity_id = so.track_id
             JOIN track now ON now.id = coalesce(sta.successor_id, so.track_id)
             LEFT JOIN entity_successor srel ON srel.entity_id = now.release_id
             LEFT JOIN release rel ON rel.id = coalesce(srel.successor_id, now.release_id)
             WHERE so.device_id = ?1 AND so.ended_at_ms IS NULL",
            [row],
            |counts| {
                Ok((
                    unsigned(counts.get(0)?).unwrap_or(0),
                    unsigned(counts.get(1)?).unwrap_or(0),
                ))
            },
        )?;
        target.last_run = connection
            .query_row(
                &format!(
                    "{RUN} WHERE r.device_id = ?1
                     ORDER BY r.ended_at_ms IS NOT NULL, r.opened_at_ms DESC, r.id DESC LIMIT 1"
                ),
                [row],
                run,
            )
            .optional()?
            .map(with_outcome)
            .transpose()?;
        Ok(target)
    }
}

fn identities(connection: &Connection, target: i64) -> Result<Vec<TargetIdentity>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT i.volume_serial, i.volume_bytes, i.partition_id, s.public_uuid, i.root_uuid,
                i.relative_path, i.mtp_serial, i.usb_vendor_id, i.usb_product_id
         FROM device_identity i LEFT JOIN server s ON s.id = i.host_server_id
         WHERE i.device_id = ?1 ORDER BY i.last_seen_at_ms DESC, i.id DESC",
    )?;
    let rows = statement.query_map([target], |row| {
        let mtp_serial: Option<String> = row.get(6)?;
        let usb_vid: Option<i64> = row.get(7)?;
        let usb_pid: Option<i64> = row.get(8)?;
        let mtp = mtp_serial
            .zip(usb_vid.and_then(|v| u16::try_from(v).ok()))
            .zip(usb_pid.and_then(|p| u16::try_from(p).ok()))
            .map(|((serial, usb_vid), usb_pid)| MtpIdentity {
                serial,
                usb_vid,
                usb_pid,
            });
        Ok(TargetIdentity {
            volume: VolumeIdentity {
                serial: row.get(0)?,
                bytes: unsigned(row.get(1)?),
                partition: row.get(2)?,
            },
            mtp,
            host: id_at(row, 3)?,
            root: row.get::<_, Option<[u8; 16]>>(4)?.map(Token),
            relative_path: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn rules(connection: &Connection, target: i64) -> Result<Vec<SyncRuleSpec>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT public_uuid, role, unit, query_json, row_limit FROM sync_rule
         WHERE device_id = ?1 ORDER BY position",
    )?;
    let rows = statement.query_map([target], |row| {
        Ok((
            Id::from_bytes(row.get(0)?),
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<i64>>(4)?,
        ))
    })?;
    let mut found = Vec::new();
    for row in rows {
        let (rule_id, role, unit, query, limit) = row?;
        let saved = serde_json::from_str::<SavedQuery>(&query)?;
        found.push(SyncRuleSpec {
            sync_rule_id: rule_id.into(),
            role: of_word(role)?,
            list: saved.list,
            query: saved.query,
            unit: of_word(unit)?,
            limit: limit.and_then(|limit| u32::try_from(limit).ok()),
        });
    }
    Ok(found)
}

fn put_rules(write: &Write<'_>, target: i64, rules: &[SyncRuleSpec]) -> Result<(), Error> {
    let connection = write.connection();
    connection.execute("DELETE FROM sync_rule WHERE device_id = ?1", [target])?;
    for (position, rule) in rules.iter().enumerate() {
        let taken: bool = connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM sync_rule WHERE public_uuid = ?1)",
            [rule.sync_rule_id.as_bytes()],
            |row| row.get(0),
        )?;
        if taken {
            return Err(Error::Invalid("a rule's ID is another rule's"));
        }
        connection.execute(
            "INSERT INTO sync_rule
               (public_uuid, device_id, role, position, query_json, unit, row_limit, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                rule.sync_rule_id.as_bytes(),
                target,
                word(&rule.role)?,
                i64::try_from(position).unwrap_or(i64::MAX),
                SavedQuery {
                    list: rule.list.clone(),
                    query: rule.query.clone(),
                }
                .json()?,
                word(&rule.unit)?,
                rule.limit,
                write.rev(),
            ],
        )?;
    }
    Ok(())
}

fn put_identity(write: &Write<'_>, target: i64, identity: &NewIdentity) -> Result<(), Error> {
    let host = identity
        .host
        .map(|host| server_row(write.connection(), host))
        .transpose()?;
    let transport = if identity.mtp.is_some() {
        "mtp"
    } else if identity.root.is_some() {
        "folder"
    } else {
        "mass_storage"
    };
    write.connection().execute(
        "INSERT INTO device_identity
           (device_id, transport, volume_serial, volume_bytes, partition_id, host_server_id,
            root_uuid, relative_path, mtp_serial, usb_vendor_id, usb_product_id, first_seen_at_ms,
            last_seen_at_ms, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12, ?13)",
        params![
            target,
            transport,
            identity.volume.serial,
            identity.volume.bytes.map(sql_bytes),
            identity.volume.partition,
            host,
            identity.root.map(|root| root.0),
            identity.relative_path,
            identity.mtp.as_ref().map(|mtp| mtp.serial.as_str()),
            identity.mtp.as_ref().map(|mtp| i64::from(mtp.usb_vid)),
            identity.mtp.as_ref().map(|mtp| i64::from(mtp.usb_pid)),
            write.now_ms(),
            write.rev(),
        ],
    )?;
    Ok(())
}

fn server_row(connection: &Connection, server: Id) -> Result<i64, Error> {
    connection
        .query_row(
            "SELECT id FROM server WHERE public_uuid = ?1",
            [server.as_bytes()],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::NotFound("the server the device is on"))
}

fn run_row(connection: &Connection, run: Id) -> Result<(i64, i64), Error> {
    connection
        .query_row(
            "SELECT id, device_id FROM sync_run WHERE public_uuid = ?1",
            [run.as_bytes()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(Error::NotFound("no such run"))
}

fn open_run_row(connection: &Connection, run: Id) -> Result<(i64, i64), Error> {
    connection
        .query_row(
            "SELECT id, device_id FROM sync_run WHERE public_uuid = ?1 AND ended_at_ms IS NULL",
            [run.as_bytes()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(Error::Invalid("the run has ended"))
}

/// A target that is in use.
fn used_row(connection: &Connection, target: Id) -> Result<i64, Error> {
    connection
        .query_row(
            "SELECT id FROM device WHERE public_uuid = ?1 AND setup <> 'forgotten'",
            [target.as_bytes()],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::NotFound("no such device"))
}

/// Ends a run that is open, and each action nothing was asked of.
fn close_run(
    write: &Write<'_>,
    run: i64,
    outcome: DeviceOutcome,
    error: Option<&SyncRunError>,
    last_step: Option<SyncStepName>,
) -> Result<(), Error> {
    let connection = write.connection();
    let skipped_code = match outcome {
        DeviceOutcome::Stopped => SyncActionErrorCode::Stopped,
        _ => SyncActionErrorCode::CutOff,
    };
    let outcome = word(&outcome)?;
    let error_code = error.map(|err| known_word(&err.code)).transpose()?;
    let error_detail = error.and_then(|err| err.detail.as_deref());
    let step = last_step.as_ref().map(known_word).transpose()?;
    connection.execute(
        "UPDATE sync_action SET state = 'skipped', error_code = ?2, ended_at_ms = ?3, rev = ?4
         WHERE run_id = ?1 AND state = 'planned'",
        params![run, known_word(&skipped_code)?, write.now_ms(), write.rev()],
    )?;
    connection.execute(
        "UPDATE sync_run
         SET outcome = ?2, error_code = ?3, error_detail = ?4,
             last_step = coalesce(?5, last_step),
             ended_at_ms = ?6, rev = ?7
         WHERE id = ?1 AND ended_at_ms IS NULL",
        params![
            run,
            outcome,
            error_code,
            error_detail,
            step,
            write.now_ms(),
            write.rev()
        ],
    )?;
    Ok(())
}

/// Ends the open epoch of a target, and every record in it.
fn end_epoch(write: &Write<'_>, target: i64, reason: &str) -> Result<(), Error> {
    let connection = write.connection();
    connection.execute(
        "UPDATE device_object SET ended_at_ms = max(written_at_ms, ?2), end_reason = ?3, rev = ?4
         WHERE device_id = ?1 AND ended_at_ms IS NULL",
        params![target, write.now_ms(), reason, write.rev()],
    )?;
    connection.execute(
        "UPDATE device_epoch SET ended_at_ms = ?2, rev = ?3
         WHERE device_id = ?1 AND ended_at_ms IS NULL",
        params![target, write.now_ms(), write.rev()],
    )?;
    Ok(())
}

impl LibraryStore {
    /// The ID of every target that is not forgotten, from the first seen,
    /// and nothing else of it: a list of many reads each alone, so that one
    /// this server cannot read holds up no other.
    pub fn sync_target_ids(&self) -> Result<Vec<Id>, Error> {
        self.read_snapshot(|connection| {
            let mut statement = connection.prepare_cached(
                "SELECT public_uuid FROM device WHERE setup <> 'forgotten' ORDER BY id",
            )?;
            let ids = statement
                .query_map([], |row| Ok(Id::from_bytes(row.get("public_uuid")?)))?
                .collect::<Result<_, rusqlite::Error>>()?;
            Ok(ids)
        })
    }

    /// Every target that is not forgotten, from the first seen, as far as
    /// what each is and where: its rules, counts and last run are left
    /// empty, so a rule or run this server cannot read holds up no other.
    pub fn sync_target_places(&self) -> Result<Vec<SyncTarget>, Error> {
        self.read_snapshot(|connection| {
            let mut statement = connection.prepare_cached(&format!("{TARGET} ORDER BY t.id"))?;
            let found: Vec<Bare> = statement
                .query_map([], bare)?
                .collect::<Result<_, rusqlite::Error>>()?;
            found
                .into_iter()
                .map(|one| Ok(one.place(connection)?.1))
                .collect()
        })
    }

    /// The target, unless it is forgotten.
    pub fn sync_target(&self, target: Id) -> Result<Option<SyncTarget>, Error> {
        self.read_snapshot(|connection| {
            connection
                .prepare_cached(&format!("{TARGET} AND t.public_uuid = ?1"))?
                .query_row([target.as_bytes()], bare)
                .optional()?
                .map(|one| one.whole(connection))
                .transpose()
        })
    }

    /// Keeps a target that was not known before, and gives its ID.
    pub fn add_sync_target(&self, asked: WriteRequest, new: NewTarget) -> Result<Written, Error> {
        if new.layout.trim().is_empty() {
            return Err(Error::Invalid("sync target layout cannot be empty"));
        }
        let scoped = asked.scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        self.write(scoped, move |write| {
            let id = write.new_id()?;
            let player = new.kind == DeviceKind::Portable;
            let layout = new.layout.trim();
            write.connection().execute(
                "INSERT INTO device
                   (public_uuid, kind, family, removable, name, setup, listener_id, format_json,
                    folder_purpose, cover_px, id3v1, layout, music_root, when_full, on_connect,
                    on_library_change, read_plays, scrobble_plays, created_at_ms, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'new', (SELECT min(id) FROM listener), ?6, ?7, ?8, 0,
                         ?9, ?10, 'ask', ?11, ?12, ?13, 0, ?14, ?15)",
                params![
                    id.as_bytes(),
                    word(&new.kind)?,
                    new.family,
                    new.removable,
                    new.name,
                    serde_json::to_string(&new.format)?,
                    new.purpose.as_ref().map(word).transpose()?,
                    new.cover_px,
                    layout,
                    new.music_root,
                    new.removable.then_some("nothing"),
                    (!new.removable).then_some("nothing"),
                    player,
                    write.now_ms(),
                    write.rev(),
                ],
            )?;
            put_identity(write, write.connection().last_insert_rowid(), &new.identity)?;
            Ok(id.to_string())
        })
    }

    /// Changes a target's settings. The result is its ID.
    pub fn change_sync_target(
        &self,
        asked: WriteRequest,
        target: Id,
        changes: TargetChanges,
    ) -> Result<Written, Error> {
        let scoped = asked.scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        self.write(scoped, move |write| {
            let connection = write.connection();
            let row = used_row(connection, target)?;
            if let Some(expected) = changes.expected_rules_revision {
                let current: u64 = unsigned(connection.query_row(
                    "SELECT rules_revision FROM device WHERE id = ?1",
                    [row],
                    |found| found.get(0),
                )?)
                .unwrap_or(0);
                if current != expected {
                    return Err(Error::StaleSyncRules { current });
                }
            }
            let rev = write.rev();
            let set = |column: &str, value: &dyn rusqlite::ToSql| -> Result<(), Error> {
                connection.execute(
                    &format!("UPDATE device SET {column} = ?2, rev = ?3 WHERE id = ?1"),
                    params![row, value, rev],
                )?;
                Ok(())
            };
            if let Some(name) = &changes.name {
                set("name", name)?;
            }
            if let Some(icon) = &changes.icon_key {
                set("icon_key", icon)?;
            }
            if let Some(setup) = &changes.setup {
                set("setup", &word(setup)?)?;
            }
            // Compared with the purpose kept, in this write, so that a call
            // decided on an older one never brings defaults over another's.
            let mut format = changes.format;
            let mut cover_px = changes.cover_px;
            if let Some(purpose) = changes.purpose {
                let named = word(&purpose)?;
                let kept: Option<String> = connection.query_row(
                    "SELECT folder_purpose FROM device WHERE id = ?1",
                    [row],
                    ritornel_store::sql_row::scalar,
                )?;
                if kept.as_deref() != Some(named.as_str()) {
                    set("folder_purpose", &named)?;
                    let defaults = super::purpose_defaults(purpose);
                    format.get_or_insert(defaults.format);
                    cover_px.get_or_insert(Some(defaults.cover_px));
                }
            }
            if let Some(format) = &format {
                set("format_json", &serde_json::to_string(format)?)?;
            }
            if let Some(px) = &cover_px {
                set("cover_px", px)?;
            }
            if let Some(id3v1) = &changes.id3v1 {
                set("id3v1", id3v1)?;
            }
            if let Some(reserve) = changes.reserve_bytes {
                set("reserve_bytes", &reserve.map(sql_bytes))?;
            }
            if let Some(limit) = changes.limit_bytes {
                set("limit_bytes", &limit.map(sql_bytes))?;
            }
            if let Some(when_full) = &changes.when_full {
                set("when_full", &word(when_full)?)?;
            }
            if let Some(on_connect) = &changes.on_connect {
                set("on_connect", &word(on_connect)?)?;
            }
            if let Some(on_change) = &changes.on_library_change {
                set("on_library_change", &word(on_change)?)?;
            }
            if let Some(read) = &changes.read_plays {
                set("read_plays", read)?;
            }
            if let Some(scrobble) = &changes.scrobble_plays {
                set("scrobble_plays", scrobble)?;
            }
            if let Some(log_clock) = &changes.log_clock {
                let (prev_clock, endpoint): (Option<String>, Option<i64>) = connection.query_row(
                    "SELECT log_clock, endpoint_id FROM device WHERE id = ?1",
                    [row],
                    |found| Ok((found.get(0)?, found.get(1)?)),
                )?;
                // An endpoint held with no log clock is a `device_counter`
                // one, as the device's triggers keep it: a player read by
                // its counters keeps no log for a clock to date.
                if endpoint.is_some() && prev_clock.is_none() {
                    return Err(Error::Invalid(
                        "a player whose plays are read from its counters keeps no play log",
                    ));
                }
                let next_clock = word(log_clock)?;
                set("log_clock", &next_clock)?;
                if let Some(endpoint) = endpoint
                    && prev_clock.as_deref() != Some(next_clock.as_str())
                {
                    ritornel_history::rederive_endpoint_plays(write, endpoint)?;
                }
            }
            if let Some(days) = &changes.remind_after_days {
                set("remind_after_days", days)?;
            }
            if let Some(rules) = &changes.rules {
                put_rules(write, row, rules)?;
                connection.execute(
                    "UPDATE device SET rules_revision = rules_revision + 1, rev = ?2
                     WHERE id = ?1",
                    [row, rev],
                )?;
            }
            connection.execute("UPDATE device SET rev = ?2 WHERE id = ?1", [row, rev])?;
            Ok(target.to_string())
        })
    }

    /// Gives a folder target the place it is at now, with a root its next
    /// marker names if it had none here. The result is its ID.
    pub fn rebind_sync_folder(
        &self,
        asked: WriteRequest,
        target: Id,
        name: Option<String>,
        identity: NewIdentity,
    ) -> Result<Written, Error> {
        let scoped = asked.scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        self.write(scoped, move |write| {
            let connection = write.connection();
            let row = used_row(connection, target)?;
            let removable: bool = connection.query_row(
                "SELECT removable FROM device WHERE id = ?1",
                [row],
                |found| found.get(0),
            )?;
            let now_removable = identity.relative_path.is_some();
            if removable != now_removable {
                // What happens by itself is another thing on each.
                connection.execute(
                    "UPDATE device
                     SET removable = ?2, limit_bytes = CASE WHEN ?2 THEN NULL ELSE limit_bytes END,
                         on_connect = CASE WHEN ?2 THEN 'nothing' END,
                         on_library_change = CASE WHEN ?2 THEN NULL ELSE 'nothing' END, rev = ?3
                     WHERE id = ?1",
                    params![row, now_removable, write.rev()],
                )?;
            }
            connection.execute(
                "DELETE FROM device_identity WHERE device_id = ?1 AND transport = 'folder'",
                [row],
            )?;
            put_identity(write, row, &identity)?;
            connection.execute(
                "UPDATE device SET name = coalesce(?2, name), rev = ?3 WHERE id = ?1",
                params![row, name, write.rev()],
            )?;
            Ok(target.to_string())
        })
    }

    /// Keeps what a read of a device found.
    ///
    /// The first reported `log_clock` seeds this target's endpoint when it is set up.
    pub fn record_sync_read(&self, target: Id, read: ReadRecord) -> Result<(), Error> {
        self.write(request(), move |write| {
            let prev_log_clock: Option<DeviceLogClock> = write
                .connection()
                .query_row(
                    "SELECT json_extract(probe_json, '$.logClock')
                     FROM device WHERE public_uuid = ?1",
                    [target.as_bytes()],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .map(of_word)
                .transpose()?;
            let mut probe = read.probe;
            if prev_log_clock.is_some() {
                probe.log_clock = prev_log_clock;
            }
            write.connection().execute(
                "UPDATE device
                 SET capacity_bytes = ?2, free_bytes = ?3, probe_json = ?4,
                     last_read_at_ms = CASE WHEN ?5 THEN ?6 ELSE last_read_at_ms END, rev = ?7
                 WHERE public_uuid = ?1",
                params![
                    target.as_bytes(),
                    sql_bytes(read.capacity_bytes),
                    sql_bytes(read.free_bytes),
                    serde_json::to_string(&probe)?,
                    read.whole,
                    probe.read_at_ms,
                    write.rev(),
                ],
            )?;
            write.connection().execute(
                "UPDATE device_identity SET last_seen_at_ms = ?2, rev = ?3
                 WHERE id = (SELECT i.id FROM device_identity i
                             JOIN device t ON t.id = i.device_id
                             WHERE t.public_uuid = ?1 ORDER BY i.last_seen_at_ms DESC, i.id DESC
                             LIMIT 1)",
                params![target.as_bytes(), write.now_ms(), write.rev()],
            )?;
            Ok(String::new())
        })?;
        Ok(())
    }

    /// Computes the hub-resolved signed clock skew (`interpreted_device_ms - host_ms`)
    /// for `target`'s raw probe reading under the caller-supplied `clock`.
    /// Returns `None` when `target` is unknown, when `clock` is `local` and no
    /// time zone is known to interpret `device_ms`, or on integer overflow.
    pub fn device_clock_skew_ms(
        &self,
        target: Id,
        clock: DeviceLogClock,
        device_ms: i64,
        host_ms: i64,
        host_zone: Option<&str>,
    ) -> Result<Option<i64>, Error> {
        let host_zone = host_zone.map(str::to_owned);
        let clock = match clock {
            DeviceLogClock::Local => ritornel_domain::history::LogClock::Local,
            DeviceLogClock::Utc => ritornel_domain::history::LogClock::Utc,
        };
        self.read_snapshot(move |connection| {
            let listener: Option<i64> = connection
                .prepare_cached(
                    "SELECT coalesce(listener_id, (SELECT min(id) FROM listener))
                     FROM device WHERE public_uuid = ?1",
                )?
                .query_row([target.as_bytes()], |row| row.get(0))
                .optional()?;
            let Some(listener) = listener else {
                return Ok(None);
            };
            let periods = ritornel_history::zone_periods(connection)?;
            Ok(ritornel_domain::history::device_clock_skew_ms(
                ritornel_domain::ListenerKey::from_raw(listener),
                clock,
                device_ms,
                host_ms,
                host_zone.as_deref(),
                &periods,
            ))
        })
    }

    /// Keeps the files a read found that Ritornel did not write, in place of
    /// those of the read before. One that found the same writes nothing.
    pub fn record_sync_unmanaged(&self, target: Id, files: &[Object]) -> Result<(), Error> {
        let mut by_key = std::collections::BTreeMap::new();
        for file in files {
            by_key
                .entry(file.key.to_storage())
                .or_insert_with(|| (file.path.clone(), file.bytes, file.modified_ms));
        }
        let next: Vec<(String, String, u64, Option<i64>)> = by_key
            .into_iter()
            .map(|(key, (display_path, bytes, modified_ms))| {
                (key, display_path, bytes, modified_ms)
            })
            .collect();
        let held: Vec<(String, String, u64, Option<i64>)> =
            self.read_snapshot(move |connection| {
                let row = target_row(connection, target)?;
                let mut statement = connection.prepare_cached(
                    "SELECT object_key, display_path, size_bytes, mtime_ms FROM device_unmanaged
                     WHERE device_id = ?1 ORDER BY object_key",
                )?;
                let rows = statement.query_map([row], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        unsigned(row.get(2)?).unwrap_or(0),
                        row.get(3)?,
                    ))
                })?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })?;
        if held == next {
            return Ok(());
        }
        self.write(request(), move |write| {
            let connection = write.connection();
            let row = target_row(connection, target)?;
            connection.execute("DELETE FROM device_unmanaged WHERE device_id = ?1", [row])?;
            let mut insert = connection.prepare_cached(
                "INSERT OR IGNORE INTO device_unmanaged
                   (device_id, object_key, display_path, size_bytes, mtime_ms, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for (object_key, display_path, bytes, modified_ms) in &next {
                insert.execute(params![
                    row,
                    object_key,
                    display_path,
                    sql_bytes(*bytes),
                    modified_ms,
                    write.rev(),
                ])?;
            }
            Ok(String::new())
        })?;
        Ok(())
    }

    /// The files on a target that Ritornel did not write, as its last read
    /// saw them, by display path: at most `limit` from `offset`, and how many
    /// there are.
    pub fn sync_unmanaged(
        &self,
        target: Id,
        offset: u64,
        limit: u64,
    ) -> Result<(u64, Vec<DeviceUnmanagedFile>), Error> {
        self.read_snapshot(move |connection| {
            let row = target_row(connection, target)?;
            let total: i64 = connection.query_row(
                "SELECT count(*) FROM device_unmanaged WHERE device_id = ?1",
                [row],
                |found| found.get(0),
            )?;
            let mut statement = connection.prepare_cached(
                "SELECT display_path, size_bytes, mtime_ms FROM device_unmanaged
                 WHERE device_id = ?1 ORDER BY display_path, object_key LIMIT ?2 OFFSET ?3",
            )?;
            let files = statement.query_map((row, sql_bytes(limit), sql_bytes(offset)), |row| {
                Ok(DeviceUnmanagedFile {
                    path: row.get(0)?,
                    bytes: unsigned(row.get(1)?).unwrap_or(0),
                    modified_at_ms: row.get(2)?,
                })
            })?;
            Ok((
                unsigned(Some(total)).unwrap_or(0),
                files.collect::<Result<_, _>>()?,
            ))
        })
    }

    /// Unmanaged objects stored from the target's last read, with their real
    /// device [`ObjectKey`]s for offline planning.
    pub fn sync_unmanaged_objects(
        &self,
        target: Id,
        key_kind: ObjectKeyKind,
    ) -> Result<Vec<Object>, Error> {
        self.read_snapshot(move |connection| {
            let row = target_row(connection, target)?;
            let mut statement = connection.prepare_cached(
                "SELECT object_key, display_path, size_bytes, mtime_ms FROM device_unmanaged
                 WHERE device_id = ?1 ORDER BY display_path, object_key",
            )?;
            let rows = statement.query_map([row], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    unsigned(row.get(2)?).unwrap_or(0),
                    row.get::<_, Option<i64>>(3)?,
                ))
            })?;
            let mut objects = Vec::new();
            for row in rows {
                let (key_text, path, bytes, modified_ms) = row?;
                if let Some(key) = ObjectKey::from_storage(key_kind, &key_text) {
                    objects.push(Object {
                        key,
                        path,
                        bytes,
                        modified_ms,
                    });
                }
            }
            Ok(objects)
        })
    }

    /// What every track named is shown by, by its appearance's row.
    pub fn sync_labels(&self, appearances: &[i64]) -> Result<HashMap<i64, SyncLabel>, Error> {
        self.read_snapshot(|connection| {
            let mut all = shown(connection)?;
            let mut on_album: HashMap<Id, u64> = HashMap::new();
            for album in all.values().filter_map(|one| one.album) {
                *on_album.entry(album).or_default() += 1;
            }
            Ok(appearances
                .iter()
                .filter_map(|appearance| {
                    let one = all.remove(appearance)?;
                    Some((
                        *appearance,
                        SyncLabel {
                            title: one.title,
                            artist: one.artist,
                            album: one.album_title,
                            album_artist: one.album_artist,
                            art: one.art.map(|(art, _)| art),
                            album_tracks: one.album.and_then(|album| on_album.get(&album).copied()),
                        },
                    ))
                })
                .collect())
        })
    }

    /// Opens a run. A second one open for its target is refused, and one
    /// opened by the same command is the same.
    pub fn open_sync_run(&self, open: OpenRun) -> Result<(), Error> {
        self.write(request(), move |write| {
            let connection = write.connection();
            let row = used_row(connection, open.target)?;
            let there: Option<Option<i64>> = connection
                .query_row(
                    "SELECT ended_at_ms FROM sync_run WHERE command_uuid = ?1",
                    [open.command.as_bytes()],
                    |found| found.get(0),
                )
                .optional()?;
            match there {
                Some(None) => return Ok(String::new()),
                Some(Some(_)) => return Err(Error::Invalid("the run has ended")),
                None => {}
            }
            let busy: bool = connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM sync_run
                                WHERE device_id = ?1 AND ended_at_ms IS NULL)",
                [row],
                |found| found.get(0),
            )?;
            if busy {
                return Err(Error::Invalid("a run of the device is open"));
            }
            connection.execute(
                "INSERT INTO sync_run
                   (public_uuid, device_id, command_uuid, job_uuid, host_server_id, plan_revision,
                    library_revision, begin_again, accept_cut, skip_retags, last_step,
                    opened_at_ms, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?12, ?7, ?8, ?9, 'read', ?10, ?11)",
                params![
                    open.run.as_bytes(),
                    row,
                    open.command.as_bytes(),
                    open.job.as_bytes(),
                    server_row(connection, open.host)?,
                    sql_bytes(open.plan_revision),
                    open.begin_again,
                    open.accept_cut,
                    open.skip_retags,
                    write.now_ms(),
                    write.rev(),
                    // What it stood on is written as its actions are frozen.
                    write.rev(),
                ],
            )?;
            Ok(String::new())
        })?;
        Ok(())
    }

    /// Whether `target` currently has an open sync run in `library.db`.
    pub fn has_open_sync_run(&self, target: Id) -> Result<bool, Error> {
        self.read(move |connection| {
            Ok(connection.query_row(
                "SELECT EXISTS (
                   SELECT 1 FROM sync_run r
                   JOIN device t ON t.id = r.device_id
                   WHERE t.public_uuid = ?1 AND r.ended_at_ms IS NULL
                 )",
                [target.as_bytes()],
                |row| row.get(0),
            )?)
        })
    }

    /// Writes down what a run stands on and every action it has, before any
    /// is asked of the device.
    pub fn freeze_sync_run(&self, run: Id, frozen: FrozenRun) -> Result<(), Error> {
        self.write(request(), move |write| {
            let connection = write.connection();
            let (row, target) = open_run_row(connection, run)?;
            let begin_again: bool = connection.query_row(
                "SELECT begin_again FROM sync_run WHERE id = ?1",
                [row],
                |found| found.get(0),
            )?;
            // One that begins again has no epoch until it starts one.
            let epoch = match epoch(connection, target)? {
                Some((epoch, _, _)) if !begin_again => Some(epoch),
                _ => None,
            };
            let done = |action: &&FrozenAction| action.left_out.is_none();
            let writes =
                |action: &&FrozenAction| matches!(action.row.kind, Kind::Add | Kind::Replace);
            let total = frozen.actions.iter().filter(done).count();
            let bytes: u64 = frozen
                .actions
                .iter()
                .filter(done)
                .filter(writes)
                .map(|action| action.row.bytes)
                .sum();
            connection.execute(
                "UPDATE sync_run
                 SET device_run_nonce = ?2, epoch_id = ?3, inventory_uuid = ?4,
                   inventory_at_ms = ?5,
                     library_revision = ?6, probe_json = ?7, actions_total = ?8,
                     bytes_total = ?9, last_step = 'plan', rev = ?10
                 WHERE id = ?1",
                params![
                    row,
                    frozen.session.0,
                    epoch,
                    frozen.inventory.0,
                    frozen.inventory_at_ms,
                    frozen.library_revision,
                    serde_json::to_string(&frozen.probe)?,
                    sql_bytes(total as u64),
                    sql_bytes(bytes),
                    write.rev(),
                ],
            )?;
            let mut insert = connection.prepare_cached(
                "INSERT INTO sync_action
                   (public_uuid, run_id, device_id, ordinal, kind, reason, rule_uuid,
                    track_id, source_item_id, source_revision_id, object_id, object_key,
                    projection_key, expect_old_bytes, expect_old_sampled, bytes, choice, state,
                    error_code, detail_json, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                         ?17, ?18, ?19, ?20, ?21)",
            )?;
            for (ordinal, action) in frozen.actions.iter().enumerate() {
                let shown = &action.row;
                let choice = shown.detail.conflict.as_ref().and_then(|one| one.choice);
                let left_out = action.left_out.as_ref().map(known_word).transpose()?;
                insert.execute(params![
                    run_row_id(run, shown.id).as_bytes(),
                    row,
                    target,
                    sql_bytes(ordinal as u64),
                    word(&shown.kind)?,
                    known_word(&shown.reason)?,
                    shown.rule.as_ref().map(Id::as_bytes),
                    action.appearance,
                    action.source.map(|(item, _)| item),
                    action.source.map(|(_, revision)| revision),
                    action.object,
                    shown.path,
                    action.key.as_ref().map(ProjectionKey::as_bytes),
                    action.expect_old.map(|old| sql_bytes(old.bytes)),
                    action.expect_old.map(|old| old.sampled.0),
                    sql_bytes(shown.bytes),
                    choice.as_ref().map(word).transpose()?,
                    match (shown.kind, &action.left_out) {
                        // It is signed again before the next plan.
                        (Kind::Conflict, _) => "conflict",
                        (_, Some(_)) => "skipped",
                        _ => "planned",
                    },
                    left_out,
                    serde_json::to_string(&shown.detail)?,
                    write.rev(),
                ])?;
            }
            Ok(String::new())
        })?;
        Ok(())
    }

    /// Ends the open epoch of a run's target, with every record in it, and
    /// begins another, whose root is `root` and whose number is at least
    /// `number`. The number it has is the result. A folder's root is this
    /// one from now on.
    pub fn begin_sync_epoch(&self, run: Id, number: u64, root: Token) -> Result<u64, Error> {
        let written = self.write(request(), move |write| {
            let connection = write.connection();
            let (row, target) = open_run_row(connection, run)?;
            end_epoch(write, target, "epoch_ended")?;
            let last: i64 = connection.query_row(
                "SELECT coalesce(max(number), 0) FROM device_epoch WHERE device_id = ?1",
                [target],
                |found| found.get(0),
            )?;
            let number = sql_bytes(number).max(last.saturating_add(1));
            connection.execute(
                "INSERT INTO device_epoch (device_id, number, root_uuid, started_at_ms, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![target, number, root.0, write.now_ms(), write.rev()],
            )?;
            connection.execute(
                "UPDATE sync_run SET epoch_id = ?2, last_step = 'begin_again', rev = ?3 WHERE id = ?1",
                params![row, connection.last_insert_rowid(), write.rev()],
            )?;
            connection.execute(
                "UPDATE device_identity SET root_uuid = ?2, rev = ?3
                 WHERE device_id = ?1 AND transport = 'folder'",
                params![target, root.0, write.rev()],
            )?;
            Ok(number.to_string())
        })?;
        Ok(written.result_json.parse().unwrap_or(0))
    }

    /// Whether `root` was ever an epoch's: a root is of one epoch alone.
    pub fn sync_root_used(&self, root: Token) -> Result<bool, Error> {
        self.read(move |connection| {
            Ok(connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM device_epoch WHERE root_uuid = ?1)",
                [root.0],
                |row| row.get(0),
            )?)
        })
    }

    /// Says that a run's target is set up: its marker is on its device.
    pub fn sync_set_up(&self, run: Id) -> Result<(), Error> {
        self.write(request(), move |write| {
            let connection = write.connection();
            let (_, target) = open_run_row(connection, run)?;
            connection.execute(
                "UPDATE device SET setup = 'ready', rev = ?2 WHERE id = ?1",
                [target, write.rev()],
            )?;
            Ok(String::new())
        })?;
        Ok(())
    }

    /// Records what became of the last window of a run, and marks the next
    /// one issued, in one transaction. The device is asked only once this
    /// has returned.
    pub fn sync_window(
        &self,
        run: Id,
        key_kind: ObjectKeyKind,
        play_source: PlaySource,
        results: Vec<WindowResult>,
        issue: Vec<Issue>,
    ) -> Result<(), Error> {
        if results.is_empty() && issue.is_empty() {
            return Ok(());
        }
        self.write(request(), move |write| {
            let connection = write.connection();
            let (row, target) = open_run_row(connection, run)?;
            let mut asked: HashMap<i64, InDoubt> = issued(connection, target, Some(row))?
                .into_iter()
                .map(|action| (action.ordinal, action))
                .collect();
            let mut sum = SettledRun::default();
            for result in &results {
                let ordinal = sql_bytes(result.ordinal);
                if let Some(settled) = result.settled {
                    let action = asked
                        .remove(&ordinal)
                        .ok_or(Error::Corrupt("an action was settled that was not issued"))?;
                    action.record(
                        write,
                        RecordOutcome {
                            settled,
                            written_key: result.written_key.as_ref(),
                            metadata_unverified: false,
                            key_kind,
                            play_source,
                        },
                        &mut sum,
                    )?;
                }
                if let Some((state, code, detail)) = &result.failed {
                    connection.execute(
                        "UPDATE sync_action
                         SET state = ?3, error_code = ?4, error_detail = coalesce(?5, error_detail),
                             ended_at_ms = ?6, rev = ?7
                         WHERE run_id = ?1 AND ordinal = ?2 AND state <> 'done'",
                        params![
                            row,
                            ordinal,
                            state,
                            known_word(code)?,
                            detail,
                            write.now_ms(),
                            write.rev()
                        ],
                    )?;
                }
            }
            for action in &issue {
                let ordinal = sql_bytes(action.ordinal);
                let detail_json = if action.exclude_keys.is_empty() {
                    None
                } else {
                    let current: String = connection
                        .query_row(
                            "SELECT detail_json FROM sync_action
                             WHERE run_id = ?1 AND ordinal = ?2 AND state = 'planned'",
                            params![row, ordinal],
                            |r| r.get(0),
                        )
                        .optional()?
                        .ok_or(Error::Corrupt("an action was issued twice"))?;
                    let mut detail: RowDetail = serde_json::from_str(&current)?;
                    detail.exclude_keys = action
                        .exclude_keys
                        .iter()
                        .map(ObjectKey::to_storage)
                        .collect();
                    Some(serde_json::to_string(&detail)?)
                };
                let changed = connection.execute(
                    "UPDATE sync_action
                     SET state = 'issued', issued_at_ms = ?3, expect_new_bytes = ?4,
                         expect_new_hash = ?5, expect_new_sampled = ?6,
                         carry_play_count = ?7, carry_raw_device_rating = ?8,
                         detail_json = coalesce(?9, detail_json), rev = ?10
                     WHERE run_id = ?1 AND ordinal = ?2 AND state = 'planned'",
                    params![
                        row,
                        ordinal,
                        write.now_ms(),
                        action.expect_new.map(|new| sql_bytes(new.signature.bytes)),
                        action.expect_new.map(|new| new.digest.0),
                        action.expect_new.map(|new| new.signature.sampled.0),
                        action.carry.map(|(count, _)| i64::from(count)),
                        action.carry.map(|(_, rating)| i64::from(rating)),
                        detail_json,
                        write.rev(),
                    ],
                )?;
                if changed != 1 {
                    return Err(Error::Corrupt("an action was issued twice"));
                }
            }
            connection.execute(
                "UPDATE sync_run SET last_step = 'copy', rev = ?2 WHERE id = ?1",
                params![row, write.rev()],
            )?;
            super::store::recompute_actions_failed(connection, row, write.rev())?;
            Ok(String::new())
        })?;
        Ok(())
    }

    /// Records the marker a run is about to write as it finishes.
    pub fn expect_sync_marker(&self, run: Id, marker: &str) -> Result<(), Error> {
        let marker = marker.to_owned();
        self.write(request(), move |write| {
            let (row, _) = open_run_row(write.connection(), run)?;
            write.connection().execute(
                "UPDATE sync_run SET expected_marker = ?2, last_step = 'finish', rev = ?3
                 WHERE id = ?1",
                params![row, marker, write.rev()],
            )?;
            Ok(String::new())
        })?;
        Ok(())
    }

    /// Ends a run, with the write speed it measured where it did. One that
    /// came to its end takes the place of the runs before it, whose rows go:
    /// what was in doubt of them was settled before it was planned. A file
    /// that one of them found changed is in doubt until it is another's: its
    /// row stays while its record does, unless this run says the same of it.
    pub fn close_sync_run(
        &self,
        run: Id,
        outcome: DeviceOutcome,
        error: Option<SyncRunError>,
        last_step: Option<SyncStepName>,
        write_bps: Option<u64>,
    ) -> Result<(), Error> {
        self.write(request(), move |write| {
            let connection = write.connection();
            let (row, target) = open_run_row(connection, run)?;
            close_run(write, row, outcome, error.as_ref(), last_step)?;
            if let Some(bps) = write_bps.filter(|bps| *bps > 0) {
                connection.execute(
                    "UPDATE device SET write_bps = ?2, rev = ?3 WHERE id = ?1",
                    params![target, sql_bytes(bps), write.rev()],
                )?;
            }
            if matches!(
                outcome,
                DeviceOutcome::Complete | DeviceOutcome::FailedInPart
            ) {
                // A replace cut off once its old file was gone holds the only
                // copy of the values it carried, so one with an error code this
                // server does not know is kept as well.
                let known_codes = serde_json::to_string(SyncActionErrorCode::WORDS)?;
                connection.execute(
                    "DELETE FROM sync_action AS earlier
                     WHERE device_id = ?1 AND run_id <> ?2 AND state <> 'issued'
                       AND NOT (state = 'conflict'
                                AND EXISTS (SELECT 1 FROM device_object so
                                            WHERE so.id = earlier.object_id
                                              AND so.ended_at_ms IS NULL)
                                AND NOT EXISTS (SELECT 1 FROM sync_action own
                                                WHERE own.run_id = ?2 AND own.state = 'conflict'
                                                  AND own.object_id = earlier.object_id))
                       AND NOT (earlier.carry_play_count IS NOT NULL
                                AND earlier.state = 'failed'
                                AND ((earlier.kind = 'replace'
                                      AND (earlier.error_code = 'cut_off'
                                           OR earlier.error_code NOT IN
                                              (SELECT value FROM json_each(?3)))
                                      AND EXISTS (SELECT 1 FROM device_object so
                                                  WHERE so.id = earlier.object_id
                                                    AND so.end_reason = 'missing'))
                                     OR earlier.kind = 'add')
                                AND EXISTS (SELECT 1 FROM sync_run sr
                                            JOIN device_epoch se
                                              ON se.id = sr.epoch_id AND se.ended_at_ms IS NULL
                                            WHERE sr.id = earlier.run_id)
                                AND NOT EXISTS (
                                    SELECT 1 FROM sync_action later
                                    JOIN sync_run sr_later ON sr_later.id = later.run_id
                                    JOIN sync_run sr_earlier ON sr_earlier.id = earlier.run_id
                                    LEFT JOIN entity_successor s_later
                                      ON s_later.entity_id = later.track_id
                                    LEFT JOIN entity_successor s_earlier
                                      ON s_earlier.entity_id = earlier.track_id
                                    WHERE later.device_id = ?1
                                      AND later.id > earlier.id
                                      AND sr_later.epoch_id = sr_earlier.epoch_id
                                      AND later.track_id IS NOT NULL
                                      AND earlier.track_id IS NOT NULL
                                      AND coalesce(s_later.successor_id, later.track_id)
                                        = coalesce(s_earlier.successor_id, earlier.track_id)
                                      AND later.kind IN ('add', 'replace', 'remove')
                                      AND (later.state = 'done'
                                           OR (earlier.kind = 'add'
                                               AND later.kind = 'add'
                                               AND later.state = 'failed'
                                               AND later.issued_at_ms IS NOT NULL))))
                       AND NOT (earlier.carry_play_count IS NOT NULL
                                AND earlier.state = 'done'
                                AND ((earlier.kind = 'replace'
                                      AND EXISTS (SELECT 1 FROM device_object so
                                                  WHERE so.id = earlier.object_id
                                                    AND so.ended_at_ms IS NULL))
                                     OR (earlier.kind IN ('replace', 'add')
                                         AND earlier.object_key IS NOT NULL
                                         AND EXISTS (
                                             SELECT 1 FROM sync_run sr
                                             JOIN device_epoch se
                                               ON se.id = sr.epoch_id AND se.ended_at_ms IS NULL
                                             JOIN device_object so_new
                                               ON so_new.device_id = earlier.device_id
                                              AND so_new.epoch_id = sr.epoch_id
                                              AND so_new.object_key = earlier.object_key
                                              AND so_new.ended_at_ms IS NULL
                                             WHERE sr.id = earlier.run_id
                                               AND NOT EXISTS (
                                                   SELECT 1 FROM device_counter_snapshot dcs
                                                   WHERE dcs.device_object_id = so_new.id))
                                         AND NOT EXISTS (
                                             SELECT 1 FROM sync_action later
                                             JOIN sync_run sr_later ON sr_later.id = later.run_id
                                             JOIN sync_run sr_earlier
                                               ON sr_earlier.id = earlier.run_id
                                             WHERE later.device_id = ?1
                                               AND later.id > earlier.id
                                               AND sr_later.epoch_id = sr_earlier.epoch_id
                                               AND later.object_key = earlier.object_key
                                               AND later.kind IN ('add', 'replace', 'remove')
                                               AND later.state = 'done'))))",
                    params![target, row, known_codes],
                )?;
            }
            Ok(String::new())
        })?;
        Ok(())
    }

    /// Ends every run that is open: each was of a session some earlier run
    /// of the server held, which is gone. `stopped` says whether its job was
    /// asked to stop. Returns the `(target_id, run_id)` pairs of every closed
    /// run so the caller can also ensure any cached preview in `server.db` is
    /// marked spent. What a run left in doubt waits for the next read of its
    /// device.
    pub fn close_open_sync_runs(
        &self,
        stopped: impl Fn(Id) -> bool,
    ) -> Result<Vec<(Id, Id)>, Error> {
        let open: Vec<(i64, Id, Id, Id)> = self.read(|connection| {
            let mut statement = connection.prepare(
                "SELECT r.id, r.job_uuid, t.public_uuid, r.public_uuid
                 FROM sync_run r
                 JOIN device t ON t.id = r.device_id
                 WHERE r.ended_at_ms IS NULL",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get(0)?,
                    Id::from_bytes(row.get(1)?),
                    Id::from_bytes(row.get(2)?),
                    Id::from_bytes(row.get(3)?),
                ))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })?;
        if open.is_empty() {
            return Ok(Vec::new());
        }
        let ended: Vec<(i64, DeviceOutcome, Id, Id)> = open
            .into_iter()
            .map(|(row, job, target, run)| {
                let outcome = if stopped(job) {
                    DeviceOutcome::Stopped
                } else {
                    DeviceOutcome::CutOff
                };
                (row, outcome, target, run)
            })
            .collect();
        let closed: Vec<(Id, Id)> = ended
            .iter()
            .map(|(_, _, target, run)| (*target, *run))
            .collect();
        self.write(request(), move |write| {
            for (row, outcome, _, _) in &ended {
                let err = (*outcome == DeviceOutcome::CutOff).then_some(SyncRunError {
                    code: SyncRunErrorCode::CutOff,
                    detail: None,
                });
                close_run(write, *row, *outcome, err.as_ref(), None)?;
            }
            Ok(String::new())
        })?;
        Ok(closed)
    }

    /// A run of a target.
    pub fn sync_run(&self, target: Id, run_id: Id) -> Result<Option<SyncRunRecord>, Error> {
        self.read(move |connection| {
            connection
                .query_row(
                    &format!(
                        "{RUN} JOIN device t ON t.id = r.device_id
                         WHERE t.public_uuid = ?1 AND r.public_uuid = ?2"
                    ),
                    (target.as_bytes(), run_id.as_bytes()),
                    run,
                )
                .optional()?
                .map(with_outcome)
                .transpose()
        })
    }

    /// How the last run of a target that actually started did, and when.
    /// Preflight refusals (`not_started`) do not overwrite `last_sync`.
    pub fn last_sync(&self, target: Id) -> Result<Option<DeviceLastSync>, Error> {
        self.read(move |connection| {
            let found = connection
                .query_row(
                    &format!(
                        "{RUN} JOIN device t ON t.id = r.device_id
                         WHERE t.public_uuid = ?1 AND r.ended_at_ms IS NOT NULL
                           AND r.outcome <> 'not_started'
                         ORDER BY r.ended_at_ms DESC, r.id DESC LIMIT 1"
                    ),
                    [target.as_bytes()],
                    run,
                )
                .optional()?
                .map(with_outcome)
                .transpose()?;
            Ok(found.and_then(|run| {
                Some(DeviceLastSync {
                    at_ms: run.ended_at_ms?,
                    outcome: run.outcome?,
                    actions_done: run.actions_done,
                    actions_total: run.actions_total,
                    actions_failed: run.actions_failed,
                    bytes_done: run.bytes_done,
                    bytes_total: run.bytes_total,
                })
            }))
        })
    }

    /// Every track Ritornel wrote that is currently on a target (open epoch,
    /// live `device_object` rows), aggregated to one row per canonical
    /// appearance. Pass `with_album_counts = true` only when album totals are
    /// needed (album grouping).
    pub fn sync_music(
        &self,
        target: Id,
        with_album_counts: bool,
    ) -> Result<Vec<SyncMusicItem>, Error> {
        self.read_snapshot(move |connection| {
            let row = target_row(connection, target)?;
            let album_counts: HashMap<i64, u64> = if with_album_counts {
                let mut count_stmt = connection.prepare_cached(
                    "SELECT coalesce(srel.successor_id, ta.release_id), count(*)
                     FROM track ta
                     LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
                     WHERE ta.release_id IS NOT NULL
                       AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id)
                       AND coalesce(srel.successor_id, ta.release_id) IN (
                           SELECT DISTINCT coalesce(s_own.successor_id, snow.release_id)
                           FROM device_object so
                           JOIN device_epoch e ON e.id = so.epoch_id AND e.ended_at_ms IS NULL
                           LEFT JOIN entity_successor s_sta ON s_sta.entity_id = so.track_id
                           JOIN track snow
                             ON snow.id = coalesce(s_sta.successor_id, so.track_id)
                           LEFT JOIN entity_successor s_own ON s_own.entity_id = snow.release_id
                           WHERE so.device_id = ?1 AND so.ended_at_ms IS NULL
                             AND snow.release_id IS NOT NULL
                       )
                     GROUP BY coalesce(srel.successor_id, ta.release_id)",
                )?;
                let rows = count_stmt.query_map([row], |r| {
                    Ok((r.get::<_, i64>(0)?, unsigned(r.get(1)?).unwrap_or(0)))
                })?;
                rows.collect::<Result<_, _>>()?
            } else {
                HashMap::new()
            };
            let mut stmt = connection.prepare_cached(
                "SELECT now.id, now.public_uuid, rel.id, rel.public_uuid,
                        coalesce(now.display_title, rec.display_title),
                        ac.display_text,
                        rel.display_title,
                        rac.display_text,
                        pic.public_uuid,
                        now.display_disc_number,
                        now.display_track_number,
                        sum(so.size_bytes),
                        max(so.written_at_ms)
                 FROM device_object so
                 JOIN device_epoch e ON e.id = so.epoch_id AND e.ended_at_ms IS NULL
                 LEFT JOIN entity_successor sta ON sta.entity_id = so.track_id
                 JOIN track now ON now.id = coalesce(sta.successor_id, so.track_id)
                 LEFT JOIN entity_successor sr ON sr.entity_id = now.recording_id
                 JOIN recording rec ON rec.id = coalesce(sr.successor_id, now.recording_id)
                 LEFT JOIN entity_successor srel ON srel.entity_id = now.release_id
                 LEFT JOIN release rel ON rel.id = coalesce(srel.successor_id, now.release_id)
                 LEFT JOIN artist_credit ac
                   ON ac.id = coalesce(now.display_artist_credit_id, rec.display_artist_credit_id)
                 LEFT JOIN artist_credit rac ON rac.id = rel.display_artist_credit_id
                 LEFT JOIN image pic ON pic.id = rel.display_image_id
                 WHERE so.device_id = ?1 AND so.ended_at_ms IS NULL
                 GROUP BY now.id",
            )?;
            let number = |r: &Row<'_>, at: usize| -> rusqlite::Result<Option<u32>> {
                Ok(r.get::<_, Option<i64>>(at)?
                    .and_then(|n| u32::try_from(n).ok()))
            };
            let rows = stmt.query_map([row], |r| {
                let rel_row: Option<i64> = r.get(2)?;
                Ok(SyncMusicItem {
                    appearance_row: r.get(0)?,
                    appearance_id: Id::from_bytes(r.get(1)?),
                    album_id: id_at(r, 3)?,
                    title: r.get(4)?,
                    artist: r.get(5)?,
                    album: r.get(6)?,
                    album_artist: r.get(7)?,
                    art_id: id_at(r, 8)?,
                    disc_number: number(r, 9)?,
                    track_number: number(r, 10)?,
                    album_tracks: rel_row.and_then(|id| album_counts.get(&id).copied()),
                    bytes: unsigned(r.get(11)?).unwrap_or(0),
                    written_at_ms: r.get(12)?,
                })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    /// The rows of a run, in order: `None` once a later run's have taken
    /// their place. What is in doubt of it still is shown until it is settled.
    pub fn sync_run_rows(&self, run: Id) -> Result<Option<Vec<PlanRow>>, Error> {
        self.read_snapshot(move |connection| {
            let (row, target) = run_row(connection, run)?;
            let rows = run_rows(connection, row)?;
            let replaced: bool = connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM sync_run
                                WHERE device_id = ?1 AND id > ?2
                                  AND outcome IN ('complete', 'failed_in_part'))",
                [target, row],
                |found| found.get(0),
            )?;
            let in_doubt = rows
                .iter()
                .any(|row| row.state.as_deref() == Some("issued"));
            Ok((in_doubt || !replaced).then_some(rows))
        })
    }

    /// Ends a target: its epoch and the records of its files. What it
    /// played, its logs and its runs stay. The result is its ID.
    pub fn forget_sync_target(&self, asked: WriteRequest, target: Id) -> Result<Written, Error> {
        let scoped = asked.scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        self.write(scoped, move |write| {
            let connection = write.connection();
            let row = used_row(connection, target)?;
            end_epoch(write, row, "forgotten")?;
            connection.execute("DELETE FROM device_skip_choice WHERE device_id = ?1", [row])?;
            connection.execute("DELETE FROM device_unmanaged WHERE device_id = ?1", [row])?;
            connection.execute("DELETE FROM sync_rule WHERE device_id = ?1", [row])?;
            connection.execute(
                "UPDATE device
                 SET setup = 'forgotten', forgotten_at_ms = ?2, ejected_at_ms = NULL, rev = ?3
                 WHERE id = ?1",
                params![row, write.now_ms(), write.rev()],
            )?;
            Ok(target.to_string())
        })
    }

    /// Persistent `skip` conflict choices recorded in `library.db` for `target`
    /// whose tracked `device_object` is still live.
    pub fn device_skip_choices(
        &self,
        target: Id,
        recorded: &[super::plan::Baseline],
    ) -> Result<Vec<super::plan::Choice>, Error> {
        let open: std::collections::HashSet<i64> = recorded.iter().map(|one| one.object).collect();
        self.read(move |db| {
            let mut stmt = db.prepare_cached(
                "SELECT c.action_uuid, c.device_object_id, c.signature
                 FROM device_skip_choice c JOIN device t ON t.id = c.device_id
                 WHERE t.public_uuid = ?1 AND t.setup <> 'forgotten'
                 ORDER BY c.updated_at_ms, c.action_uuid",
            )?;
            let mut found = Vec::new();
            for row in stmt.query_map([target.as_bytes()], |row| {
                Ok((
                    Id::from_bytes(row.get(0)?),
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })? {
                let (action, object, signature) = row?;
                if open.contains(&object) {
                    found.push(super::plan::Choice {
                        action,
                        signature,
                        choice: DeviceChoice::Skip,
                    });
                }
            }
            Ok(found)
        })
    }

    /// Persists `skip` choices in `library.db` and removes any prior `skip`
    /// choices overridden by non-skip resolutions (`keep_library`/`keep_device`),
    /// recording the command's `library_revision` receipt atomically in the same
    /// transaction. Returns `Ok(Some(rev))` with the committed library revision
    /// (including on command replay), or `Ok(None)` when no skip rows were
    /// added or cleared so the caller can record a server-local receipt instead.
    pub(crate) fn apply_device_skip_choices(
        &self,
        request: WriteRequest,
        target: Id,
        skips: &[(i64, Id, String)],
        cleared_actions: &[Id],
    ) -> Result<Option<i64>, Error> {
        if skips.is_empty()
            && !self.read(|db| {
                let mut check = db.prepare_cached(
                    "SELECT 1 FROM device_skip_choice c JOIN device t ON t.id = c.device_id
                     WHERE t.public_uuid = ?1 AND t.setup <> 'forgotten' AND c.action_uuid = ?2",
                )?;
                for action in cleared_actions {
                    if check.exists((target.as_bytes(), action.as_bytes()))? {
                        return Ok(true);
                    }
                }
                Ok(false)
            })?
        {
            return Ok(None);
        }
        let (skips, cleared) = (skips.to_vec(), cleared_actions.to_vec());
        let scoped = request.scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        let written = self.write(scoped, move |write| {
            let db = write.connection();
            let row = used_row(db, target)?;
            let mut del = db.prepare_cached(
                "DELETE FROM device_skip_choice WHERE device_id = ?1 AND action_uuid = ?2",
            )?;
            for action in &cleared {
                del.execute(params![row, action.as_bytes()])?;
            }
            drop(del);
            let mut upsert = db.prepare_cached(
                "INSERT INTO device_skip_choice
                   (device_id, action_uuid, device_object_id, signature, updated_at_ms, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (device_id, action_uuid) DO UPDATE SET
                   device_object_id = excluded.device_object_id, signature = excluded.signature,
                   updated_at_ms = excluded.updated_at_ms, rev = excluded.rev",
            )?;
            for (object, action, signature) in &skips {
                upsert.execute(params![
                    row,
                    action.as_bytes(),
                    object,
                    signature,
                    write.now_ms(),
                    write.rev()
                ])?;
            }
            Ok(target.to_string())
        })?;
        Ok(Some(written.revision))
    }

    /// When `target` was cleanly ejected, if it has not been attached since.
    pub fn sync_ejected_at(&self, target: Id) -> Result<Option<i64>, Error> {
        self.read(move |db| {
            Ok(db
                .query_row(
                    "SELECT ejected_at_ms FROM device WHERE public_uuid = ?1
                      AND setup <> 'forgotten'",
                    [target.as_bytes()],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten())
        })
    }

    /// Records the clean-eject timestamp for every surviving `target` in `targets`.
    pub fn set_sync_ejected_at(&self, targets: &[Id], ejected_at_ms: i64) -> Result<(), Error> {
        if targets.is_empty() {
            return Ok(());
        }
        let targets = targets.to_vec();
        self.internal_sync_write("devices.eject", move |write| {
            let mut update = write.connection().prepare_cached(
                "UPDATE device SET ejected_at_ms = ?2, rev = ?3
                 WHERE public_uuid = ?1 AND setup <> 'forgotten'",
            )?;
            for target in &targets {
                update.execute(params![target.as_bytes(), ejected_at_ms, write.rev()])?;
            }
            Ok(())
        })
    }

    /// Clears any persisted clean-eject timestamp for `target`. Skips writing
    /// when `ejected_at_ms` is already absent.
    pub fn clear_sync_ejected_at(&self, target: Id) -> Result<(), Error> {
        if self.sync_ejected_at(target)?.is_none() {
            return Ok(());
        }
        self.internal_sync_write("devices.attach", move |write| {
            write.connection().execute(
                "UPDATE device SET ejected_at_ms = NULL, rev = ?2
                 WHERE public_uuid = ?1 AND setup <> 'forgotten' AND ejected_at_ms IS NOT NULL",
                params![target.as_bytes(), write.rev()],
            )?;
            Ok(())
        })
    }

    fn internal_sync_write(
        &self,
        method: &'static str,
        body: impl FnOnce(&crate::library_store::Write<'_>) -> Result<(), Error> + Send + 'static,
    ) -> Result<(), Error> {
        self.write(
            WriteRequest {
                method,
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                body(write)?;
                Ok(String::new())
            },
        )?;
        Ok(())
    }
}

fn run_rows(connection: &Connection, run: i64) -> Result<Vec<PlanRow>, Error> {
    type Read = (
        PlanRow,
        (String, String, String, Option<String>, Option<String>),
        String,
        Option<String>,
    );
    let mut statement = connection.prepare_cached(
        "SELECT a.public_uuid, a.kind, a.reason, a.rule_uuid, ta.public_uuid, rel.public_uuid,
                a.object_key, a.bytes, a.state, a.error_code, a.error_detail, a.choice,
                a.detail_json, r.ended_at_ms IS NOT NULL, a.ordinal
         FROM sync_action a
         JOIN sync_run r ON r.id = a.run_id
         LEFT JOIN entity_successor s_first ON s_first.entity_id = a.track_id
         LEFT JOIN track ta ON ta.id = coalesce(s_first.successor_id, a.track_id)
         LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
         LEFT JOIN release rel ON rel.id = coalesce(srel.successor_id, ta.release_id)
         WHERE a.run_id = ?1 ORDER BY a.ordinal",
    )?;
    let rows = statement.query_map([run], |row| -> rusqlite::Result<Read> {
        Ok((
            PlanRow {
                id: Id::from_bytes(row.get(0)?),
                kind: Kind::Add,
                reason: Reason::Rule,
                rule: id_at(row, 3)?,
                appearance: id_at(row, 4)?,
                album: id_at(row, 5)?,
                path: row.get(6)?,
                bytes: unsigned(row.get(7)?).unwrap_or(0),
                exact: true,
                state: None,
                error: None,
                ended: row.get(13)?,
                ordinal: unsigned(row.get(14)?).unwrap_or(0),
                detail: RowDetail::default(),
            },
            (
                row.get(1)?,
                row.get(2)?,
                row.get(8)?,
                row.get(9)?,
                row.get(11)?,
            ),
            row.get(12)?,
            row.get(10)?,
        ))
    })?;
    let mut found = Vec::new();
    for read in rows {
        let (mut one, (kind, reason, state, code, choice), detail, said) = read?;
        one.kind = of_word(kind)?;
        one.reason = Reason::parse(&reason);
        one.detail = serde_json::from_str(&detail)?;
        if let Some(choice) = choice {
            let choice: DeviceChoice = of_word(choice)?;
            if let Some(conflict) = &mut one.detail.conflict {
                conflict.choice = Some(choice);
            }
        }
        one.state = Some(state);
        one.error = code.map(|code| (SyncActionErrorCode::parse(&code), said));
        found.push(one);
    }
    Ok(found)
}
