//! The preview of a target's next sync, in `server.db`: made again whenever
//! it is wanted, and the record of nothing. Only a choice made on one of its
//! conflicts outlives it, until a run has carried that out.

use std::collections::{HashMap, HashSet};

use ritornel_contract::{
    Format, SyncDeviceActionErrorCode, SyncDeviceActionKind as Kind,
    SyncDeviceActionReason as Reason, SyncDeviceBasis, SyncDeviceChoice, SyncDeviceHow,
    SyncDeviceResolution,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::plan::{Action, Baseline, Choice, Plan, signature_text};
use super::records::{SyncLabel, of_word, word};
use super::store::sql_bytes;
use crate::{Command, Error, Id, ServerStore};

/// One row of a plan or of a run.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanRow {
    /// The action.
    pub id: Id,
    /// What it does.
    pub kind: Kind,
    /// Why.
    pub reason: Reason,
    /// The rule that wants it.
    pub rule: Option<Id>,
    /// The track.
    pub appearance: Option<Id>,
    /// The record it is on.
    pub album: Option<Id>,
    /// Where its file is, or goes, on the device.
    pub path: Option<String>,
    /// Its bytes.
    pub bytes: u64,
    /// Whether those are known.
    pub exact: bool,
    /// Where it is, as a run keeps it. `None` in a plan.
    pub state: Option<String>,
    /// Why it was not done: its error code, and what the system said.
    pub error: Option<(SyncDeviceActionErrorCode, Option<String>)>,
    /// Whether its run has ended.
    pub ended: bool,
    /// Its place.
    pub ordinal: u64,
    /// What its row shows.
    pub detail: RowDetail,
}

/// What a row shows besides.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RowDetail {
    /// The title.
    pub title: Option<String>,
    /// The artist.
    pub artist: Option<String>,
    /// The album.
    pub album: Option<String>,
    /// The album's artist.
    pub album_artist: Option<String>,
    /// How many tracks the album has.
    pub album_tracks: Option<u64>,
    /// The cover.
    pub art: Option<Id>,
    /// The master's format.
    pub from: Option<Format>,
    /// The file's.
    pub to: Option<Format>,
    /// How it is made.
    pub how: Option<SyncDeviceHow>,
    /// What conflicts.
    pub conflict: Option<RowConflict>,
    /// Pre-existing keys on the device with the same byte length as an issued
    /// device-assigned write, which crash recovery must never claim. Internal
    /// to `sync_action.detail_json` and never sent on the wire.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_keys: Vec<String>,
}

/// Both sides of a conflict, as its row shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowConflict {
    /// The library's file, where it has one to write.
    pub library_bytes: Option<u64>,
    /// The device's.
    pub device_bytes: u64,
    /// When the device says it was changed.
    pub device_ms: Option<i64>,
    /// What the device's is told by. Empty where it was not read.
    pub signature: String,
    /// The choice made.
    pub choice: Option<SyncDeviceChoice>,
    /// The record of the file on the device: a choice is of it alone.
    #[serde(default)]
    pub object: Option<i64>,
}

impl PlanRow {
    /// The row of a plan's action, with what its track is shown by.
    pub fn of(action: &Action, label: Option<&SyncLabel>) -> Self {
        let label = label.cloned().unwrap_or_default();
        let transfer_file = action
            .file
            .as_ref()
            .filter(|_| matches!(action.kind, Kind::Add | Kind::Replace));
        Self {
            id: action.id,
            kind: action.kind,
            reason: action.reason,
            rule: action.rule,
            appearance: action.appearance_id,
            album: action.album,
            path: action
                .destination
                .as_ref()
                .map(|destination| destination.storage_key(action.id)),
            bytes: action.size.bytes,
            exact: action.size.exact,
            state: None,
            error: None,
            ended: false,
            ordinal: 0,
            detail: RowDetail {
                title: label.title,
                artist: label.artist,
                album: label.album,
                album_artist: label.album_artist,
                album_tracks: label.album_tracks,
                art: label.art,
                from: transfer_file.map(|file| file.from.clone()),
                to: transfer_file.map(|file| file.to.clone()),
                how: transfer_file.map(|file| file.how),
                conflict: action.conflict.as_ref().map(|conflict| RowConflict {
                    library_bytes: conflict.library_bytes,
                    device_bytes: conflict.device_bytes,
                    device_ms: conflict.device_ms,
                    signature: conflict
                        .signature
                        .as_ref()
                        .map(signature_text)
                        .unwrap_or_default(),
                    choice: conflict.choice,
                    object: action.old.as_ref().map(|(object, _)| *object),
                }),
                exclude_keys: Vec::new(),
            },
        }
    }

    /// The rows of a plan, in its order.
    pub fn all(plan: &Plan, labels: &HashMap<i64, SyncLabel>) -> Vec<Self> {
        plan.actions
            .iter()
            .map(|action| {
                let label = action.appearance.and_then(|track| labels.get(&track));
                Self::of(action, label)
            })
            .collect()
    }
}

/// What a group of rows that share a name is told by, short and the same for
/// the same name.
pub fn group_key(name: &str) -> String {
    let hash = blake3::hash(name.as_bytes()).to_hex();
    hash.get(..16).unwrap_or_default().to_owned()
}

/// Last-seen room and per-rule wanted amounts cached per target so clients
/// stay steady while a plan is absent during a run or post-run read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetCache {
    /// Serialized `SyncDeviceRoom` (`LastSeen`, without `after`/`over_bytes`).
    pub room_json: String,
    /// Serialized `Vec<(Id, SyncDeviceAmount)>`.
    pub wanted_json: String,
}

/// A preview to keep.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanPreview {
    /// What tells this plan from one that does anything else.
    pub fingerprint: [u8; 32],
    /// The library's revision it is of.
    pub library_revision: i64,
    /// Whether it is from an inventory taken now.
    pub basis: SyncDeviceBasis,
    /// Whether all that is wanted fits.
    pub fits: bool,
    /// What is said of it.
    pub summary_json: String,
    /// Last-seen room and per-rule wanted amounts to cache alongside the plan.
    pub cache: Option<TargetCache>,
    /// Its actions, in order.
    pub rows: Vec<PlanRow>,
}

/// A preview that was kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPlan {
    /// The `sync_plan.id` (`AUTOINCREMENT`), which stays stable while the
    /// fingerprint matches and strictly increases across changes and deletes.
    pub revision: u64,
    /// Whether it is from an inventory taken then.
    pub basis: SyncDeviceBasis,
    /// Whether all that is wanted fits.
    pub fits: bool,
    /// What is said of it.
    pub summary_json: String,
}

/// Why [`ServerStore::choose_sync`] refused a conflict resolution request.
#[derive(Debug)]
pub enum ChooseSyncError {
    /// The target no longer has an unspent preview at the requested `plan_revision`.
    PlanStale,
    /// One of the named conflict actions does not exist in that preview.
    NotFound,
    /// A conflict action's file signature no longer matches what the client saw.
    Signature(Id),
    /// An underlying storage or serialization error.
    Engine(Error),
}

impl From<Error> for ChooseSyncError {
    fn from(error: Error) -> Self {
        Self::Engine(error)
    }
}

/// What a command to eject a device came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "eject")]
pub enum Eject {
    /// It was begun, and is not known to be over.
    Begun {
        /// The run of the server that began it.
        boot: Id,
        /// Which of the times that run saw the device come.
        arrival: u64,
        /// When the eject was begun.
        #[serde(default)]
        at_ms: i64,
    },
    /// It is ejected.
    Done,
    /// It was cut short, and the device may have come again since.
    Refused,
}

fn upsert_target_cache(
    tx: &rusqlite::Connection,
    target: Id,
    cache: &TargetCache,
    now: i64,
) -> Result<(), Error> {
    tx.prepare_cached(
        "INSERT INTO sync_target_cache (target_pid, room_json, wanted_json, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (target_pid) DO UPDATE SET
           room_json = excluded.room_json,
           wanted_json = excluded.wanted_json,
           updated_at_ms = excluded.updated_at_ms",
    )?
    .execute(params![
        target.as_bytes(),
        cache.room_json,
        cache.wanted_json,
        now,
    ])?;
    Ok(())
}

impl ServerStore {
    /// Keeps the preview of a target's next sync in place of the one before,
    /// and returns its `id` (`planRevision`). When the fingerprint matches the
    /// stored row, updates it in place so `id` stays stable; when changed or
    /// absent, deletes and inserts so `AUTOINCREMENT` strictly increases `id`.
    /// Also upserts `sync_target_cache` when `preview.cache` is provided.
    pub fn save_sync_plan(&self, target: Id, preview: PlanPreview) -> Result<u64, Error> {
        self.transact(move |tx, now, _| {
            if let Some(cache) = &preview.cache {
                upsert_target_cache(tx, target, cache, now)?;
            }
            let before: Option<(i64, [u8; 32])> = tx
                .query_row(
                    "SELECT id, inputs_hash FROM sync_plan WHERE target_pid = ?1",
                    [target.as_bytes()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let plan = match before {
                Some((id, hash)) if hash == preview.fingerprint => {
                    tx.execute(
                        "UPDATE sync_plan
                         SET library_revision = ?2, basis = ?3, fits = ?4,
                             summary_json = ?5, made_at_ms = ?6
                         WHERE id = ?1",
                        params![
                            id,
                            preview.library_revision,
                            word(&preview.basis)?,
                            preview.fits,
                            preview.summary_json,
                            now,
                        ],
                    )?;
                    tx.execute("DELETE FROM sync_plan_action WHERE plan_id = ?1", [id])?;
                    id
                }
                _ => {
                    tx.execute(
                        "DELETE FROM sync_plan WHERE target_pid = ?1",
                        [target.as_bytes()],
                    )?;
                    tx.execute(
                        "INSERT INTO sync_plan
                           (target_pid, inputs_hash, library_revision, basis, fits,
                            summary_json, made_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            target.as_bytes(),
                            preview.fingerprint,
                            preview.library_revision,
                            word(&preview.basis)?,
                            preview.fits,
                            preview.summary_json,
                            now,
                        ],
                    )?;
                    tx.last_insert_rowid()
                }
            };
            let mut insert = tx.prepare_cached(
                "INSERT INTO sync_plan_action
                   (plan_id, action_pid, ordinal, kind, reason, rule_pid, appearance_pid,
                    album_pid, object_key, bytes, exact, detail_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            for (ordinal, row) in preview.rows.iter().enumerate() {
                insert.execute(params![
                    plan,
                    row.id.as_bytes(),
                    sql_bytes(ordinal as u64),
                    word(&row.kind)?,
                    word(&row.reason)?,
                    row.rule.as_ref().map(Id::as_bytes),
                    row.appearance.as_ref().map(Id::as_bytes),
                    row.album.as_ref().map(Id::as_bytes),
                    row.path,
                    sql_bytes(row.bytes),
                    row.exact,
                    serde_json::to_string(&row.detail)?,
                ])?;
            }
            Ok(u64::try_from(plan).unwrap_or(0))
        })
    }

    /// Atomically consumes a target's stored preview if it still stands at
    /// `plan_revision` (and matches `fingerprint`, when given). Returns `true`
    /// iff a row was deleted. When consumed and `cache` is provided, updates
    /// `sync_target_cache` in the same transaction.
    pub fn consume_sync_plan(
        &self,
        target: Id,
        plan_revision: u64,
        fingerprint: Option<[u8; 32]>,
        cache: Option<TargetCache>,
    ) -> Result<bool, Error> {
        self.transact(move |tx, now, _| {
            let deleted = match fingerprint {
                Some(hash) => tx.execute(
                    "DELETE FROM sync_plan
                     WHERE target_pid = ?1 AND id = ?2 AND inputs_hash = ?3",
                    params![target.as_bytes(), sql_bytes(plan_revision), hash],
                )?,
                None => tx.execute(
                    "DELETE FROM sync_plan WHERE target_pid = ?1 AND id = ?2",
                    params![target.as_bytes(), sql_bytes(plan_revision)],
                )?,
            };
            if deleted > 0
                && let Some(cache) = &cache
            {
                upsert_target_cache(tx, target, cache, now)?;
            }
            Ok(deleted > 0)
        })
    }

    /// Drops a target's stored preview without touching its choices, eject
    /// state, or last-seen room/wanted cache (used on startup recovery when
    /// closing a crash-interrupted open run).
    pub fn clear_sync_plan(&self, target: Id) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            tx.execute(
                "DELETE FROM sync_plan WHERE target_pid = ?1",
                [target.as_bytes()],
            )?;
            Ok(())
        })
    }

    /// The last-seen room and per-rule wanted amounts cached for `target`.
    pub fn sync_target_cache(&self, target: Id) -> Result<Option<TargetCache>, Error> {
        self.read(|db| {
            Ok(db
                .query_row(
                    "SELECT room_json, wanted_json FROM sync_target_cache WHERE target_pid = ?1",
                    [target.as_bytes()],
                    |row| {
                        Ok(TargetCache {
                            room_json: row.get(0)?,
                            wanted_json: row.get(1)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// The preview of a target's next sync, where one was made.
    pub fn sync_plan(&self, target: Id) -> Result<Option<StoredPlan>, Error> {
        self.read(|db| {
            db.query_row(
                "SELECT id, basis, fits, summary_json
                 FROM sync_plan WHERE target_pid = ?1",
                [target.as_bytes()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get(2)?,
                        row.get(3)?,
                    ))
                },
            )
            .optional()?
            .map(|(revision, basis, fits, summary_json)| {
                Ok(StoredPlan {
                    revision: u64::try_from(revision).unwrap_or(0),
                    basis: of_word(basis)?,
                    fits,
                    summary_json,
                })
            })
            .transpose()
        })
    }

    /// The actions of the preview at `revision`, in order: `None` where that
    /// is no longer the preview.
    pub fn sync_plan_rows(&self, target: Id, revision: u64) -> Result<Option<Vec<PlanRow>>, Error> {
        self.read(|db| {
            // One statement, so that what it reads is of one preview.
            let mut statement = db.prepare_cached(
                "SELECT a.action_pid, a.kind, a.reason, a.rule_pid, a.appearance_pid,
                        a.album_pid, a.object_key, a.bytes, a.exact, a.detail_json, a.ordinal
                 FROM sync_plan p LEFT JOIN sync_plan_action a ON a.plan_id = p.id
                 WHERE p.target_pid = ?1 AND p.id = ?2
                 ORDER BY a.ordinal",
            )?;
            let mut rows = statement.query((target.as_bytes(), sql_bytes(revision)))?;
            let (mut found, mut there) = (Vec::new(), false);
            while let Some(row) = rows.next()? {
                there = true;
                let Some(id) = row.get::<_, Option<[u8; 16]>>(0)? else {
                    continue;
                };
                let of = |at: usize| -> Result<Option<Id>, Error> {
                    Ok(row.get::<_, Option<[u8; 16]>>(at)?.map(Id::from_bytes))
                };
                found.push(PlanRow {
                    id: Id::from_bytes(id),
                    kind: of_word(row.get(1)?)?,
                    reason: of_word(row.get(2)?)?,
                    rule: of(3)?,
                    appearance: of(4)?,
                    album: of(5)?,
                    path: row.get(6)?,
                    bytes: u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
                    exact: row.get(8)?,
                    state: None,
                    error: None,
                    ended: false,
                    ordinal: u64::try_from(row.get::<_, i64>(10)?).unwrap_or(0),
                    detail: serde_json::from_str(&row.get::<_, String>(9)?)?,
                });
            }
            Ok(there.then_some(found))
        })
    }

    /// Forgets a target's preview, cached display state, every choice on it,
    /// and what it was in the middle of.
    pub fn delete_sync_plan(&self, target: Id) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            tx.execute(
                "DELETE FROM sync_plan WHERE target_pid = ?1",
                [target.as_bytes()],
            )?;
            tx.execute(
                "DELETE FROM sync_target_cache WHERE target_pid = ?1",
                [target.as_bytes()],
            )?;
            tx.execute(
                "DELETE FROM sync_choice WHERE target_pid = ?1",
                [target.as_bytes()],
            )?;
            tx.execute(
                "DELETE FROM sync_eject WHERE target_pid = ?1",
                [target.as_bytes()],
            )?;
            tx.execute(
                "DELETE FROM sync_eject_open WHERE target_pid = ?1",
                [target.as_bytes()],
            )?;
            tx.execute(
                "DELETE FROM server_setting WHERE key = ?1",
                [super::store::moving_key(target)],
            )?;
            Ok(())
        })
    }

    /// The choices made on a target's conflicts that are of the files it is
    /// recorded to hold now. One whose file was replaced, removed or let go
    /// of since has been carried out.
    pub fn sync_choices(&self, target: Id, recorded: &[Baseline]) -> Result<Vec<Choice>, Error> {
        let open: HashSet<i64> = recorded.iter().map(|one| one.object).collect();
        self.read(|db| {
            let mut statement = db.prepare_cached(
                "SELECT action_pid, sync_object_id, signature, choice
                 FROM sync_choice WHERE target_pid = ?1 ORDER BY updated_at_ms, action_pid",
            )?;
            let rows = statement.query_map([target.as_bytes()], |row| {
                Ok((
                    Id::from_bytes(row.get(0)?),
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            let mut found = Vec::new();
            for row in rows {
                let (action, object, signature, choice) = row?;
                if open.contains(&object) {
                    found.push(Choice {
                        action,
                        signature,
                        choice: of_word(choice)?,
                    });
                }
            }
            Ok(found)
        })
    }

    /// Carries out the command that makes choices on a target's conflicts,
    /// once, atomically validating that `plan_revision` is still the current
    /// unspent preview, verifying conflict action IDs and signatures, recording
    /// the choices, superseding that preview so competing resolves cannot
    /// overwrite them, and recording the command receipt.
    pub fn choose_sync(
        &self,
        command: Command,
        method: &'static str,
        target: Id,
        plan_revision: u64,
        all: Option<SyncDeviceChoice>,
        choices: &[SyncDeviceResolution],
    ) -> Result<(), ChooseSyncError> {
        let choices = choices.to_vec();
        let rejected = self
            .transact(move |tx, now, _| {
                if crate::jobs::receipt(tx, &command)?.is_some() {
                    return Ok(None);
                }
                let Some(plan_id): Option<i64> = tx
                    .query_row(
                        "SELECT id FROM sync_plan
                         WHERE target_pid = ?1 AND id = ?2",
                        params![target.as_bytes(), sql_bytes(plan_revision)],
                        |row| row.get(0),
                    )
                    .optional()?
                else {
                    return Ok(Some(ChooseSyncError::PlanStale));
                };
                let mut conflicts_stmt = tx.prepare_cached(
                    "SELECT action_pid, detail_json
                     FROM sync_plan_action
                     WHERE plan_id = ?1 AND kind = 'conflict'
                     ORDER BY ordinal",
                )?;
                let conflict_rows: Vec<(Id, RowDetail)> = conflicts_stmt
                    .query_map([plan_id], |row| {
                        Ok((Id::from_bytes(row.get(0)?), row.get::<_, String>(1)?))
                    })?
                    .map(|row| {
                        let (id, json) = row?;
                        Ok::<_, Error>((id, serde_json::from_str(&json)?))
                    })
                    .collect::<Result<_, _>>()?;
                drop(conflicts_stmt);
                let file = |detail: &RowDetail| {
                    let conflict = detail.conflict.as_ref()?;
                    let signature =
                        Some(conflict.signature.clone()).filter(|one| !one.is_empty())?;
                    Some((conflict.object?, signature))
                };
                let made: Vec<(i64, Choice)> = match all {
                    Some(choice) => conflict_rows
                        .iter()
                        .filter_map(|(id, detail)| {
                            let (object, signature) = file(detail)?;
                            Some((
                                object,
                                Choice {
                                    action: *id,
                                    signature,
                                    choice,
                                },
                            ))
                        })
                        .collect(),
                    None => {
                        let mut out = Vec::with_capacity(choices.len());
                        for one in &choices {
                            let Some((_, detail)) =
                                conflict_rows.iter().find(|(id, _)| *id == one.action_id)
                            else {
                                return Ok(Some(ChooseSyncError::NotFound));
                            };
                            let Some((object, _)) =
                                file(detail).filter(|(_, signature)| *signature == one.signature)
                            else {
                                return Ok(Some(ChooseSyncError::Signature(one.action_id)));
                            };
                            out.push((
                                object,
                                Choice {
                                    action: one.action_id,
                                    signature: one.signature.clone(),
                                    choice: one.choice,
                                },
                            ));
                        }
                        out
                    }
                };
                let mut upsert = tx.prepare_cached(
                    "INSERT INTO sync_choice
                       (target_pid, action_pid, sync_object_id, signature, choice, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (target_pid, action_pid) DO UPDATE SET
                       sync_object_id = excluded.sync_object_id,
                       signature = excluded.signature,
                       choice = excluded.choice,
                       updated_at_ms = excluded.updated_at_ms",
                )?;
                for (object, choice) in &made {
                    upsert.execute(params![
                        target.as_bytes(),
                        choice.action.as_bytes(),
                        object,
                        choice.signature,
                        word(&choice.choice)?,
                        now,
                    ])?;
                }
                drop(upsert);
                // Consume this preview revision inside the same write
                // transaction so a competing `devices.resolve` or `devices.sync`
                // targeting the same revision fails with `plan_stale`.
                let deleted = tx.execute(
                    "DELETE FROM sync_plan WHERE target_pid = ?1 AND id = ?2",
                    params![target.as_bytes(), plan_id],
                )?;
                if deleted == 0 {
                    return Ok(Some(ChooseSyncError::PlanStale));
                }
                crate::jobs::record_receipt(tx, &command, method, &target.to_string(), now)?;
                Ok(None)
            })
            .map_err(ChooseSyncError::Engine)?;
        match rejected {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Lets go of the choices that a run which did all of it has left nothing
    /// for: those that destroy or give up a file. One to skip stays for as
    /// long as its conflict does.
    pub fn choices_carried_out(&self, target: Id) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            tx.execute(
                "DELETE FROM sync_choice WHERE target_pid = ?1 AND choice <> 'skip'",
                [target.as_bytes()],
            )?;
            Ok(())
        })
    }

    /// Whether a command of this server's own was carried out before.
    pub fn device_command_done(&self, command: &Command) -> Result<bool, Error> {
        let command = *command;
        self.read(move |db| Ok(crate::jobs::receipt(db, &command)?.is_some()))
    }

    /// What a command to eject a device came to, where it was asked for
    /// before. The same ID with another request is refused.
    pub fn eject(&self, command: &Command) -> Result<Option<Eject>, Error> {
        let command = *command;
        self.read(move |db| held_eject(db, &command))
    }

    /// Says that a device is about to be ejected, before the system is asked:
    /// the command's receipt is what is known of it after a crash, and no
    /// other command changes it. What the command came to before stays, and
    /// one that was begun at another arrival is refused: only where this
    /// gives [`Eject::Begun`] is the device to be ejected.
    pub fn begin_eject(
        &self,
        command: Command,
        method: &'static str,
        boot: Id,
        arrival: u64,
        devices: Vec<Id>,
    ) -> Result<Eject, Error> {
        self.transact(move |tx, now, _| {
            let begun = Eject::Begun {
                boot,
                arrival,
                at_ms: now,
            };
            let Some(held) = held_eject(tx, &command)? else {
                let result = serde_json::to_string(&begun)?;
                crate::jobs::record_receipt(tx, &command, method, &result, now)?;
                let mut insert = tx.prepare_cached(
                    "INSERT OR IGNORE INTO sync_eject_open (command_id, target_pid)
                     VALUES (?1, ?2)",
                )?;
                for target in &devices {
                    insert.execute(params![command.id.as_bytes(), target.as_bytes()])?;
                }
                return Ok(begun);
            };
            if let Eject::Begun {
                boot: in_boot,
                arrival: at_arrival,
                ..
            } = &held
                && (*in_boot, *at_arrival) != (boot, arrival)
            {
                put_eject(tx, &command, &Eject::Refused)?;
                tx.execute(
                    "DELETE FROM sync_eject_open WHERE command_id = ?1",
                    [command.id.as_bytes()],
                )?;
                return Ok(Eject::Refused);
            }
            Ok(held)
        })
    }

    /// Says what an eject that was begun came to: `None` where the device was
    /// not ejected, and its command may be sent again. What it came to before
    /// stays, and is the result.
    ///
    /// When transitioning from [`Eject::Begun`] to [`Eject::Done`] with
    /// `stamp_at = Some(at_ms)`, persists `sync_eject` for every device still
    /// open under this eject command in the same transaction.
    pub fn end_eject(
        &self,
        command: Command,
        came_to: Option<Eject>,
        stamp_at: Option<i64>,
    ) -> Result<Option<Eject>, Error> {
        self.transact(move |tx, _, _| match held_eject(tx, &command)? {
            Some(Eject::Begun { .. }) => {
                let devices: Vec<Id> = {
                    let mut select = tx.prepare_cached(
                        "SELECT target_pid FROM sync_eject_open WHERE command_id = ?1",
                    )?;
                    let rows = select.query_map([command.id.as_bytes()], |row| {
                        Ok(Id::from_bytes(row.get(0)?))
                    })?;
                    rows.collect::<Result<_, _>>()?
                };
                tx.execute(
                    "DELETE FROM sync_eject_open WHERE command_id = ?1",
                    [command.id.as_bytes()],
                )?;
                match &came_to {
                    Some(came_to) => {
                        put_eject(tx, &command, came_to)?;
                        if matches!(came_to, Eject::Done)
                            && let Some(stamped) = stamp_at
                        {
                            let mut upsert = tx.prepare_cached(
                                "INSERT INTO sync_eject (target_pid, ejected_at_ms)
                                 VALUES (?1, ?2)
                                 ON CONFLICT (target_pid) DO UPDATE
                                   SET ejected_at_ms = excluded.ejected_at_ms",
                            )?;
                            for target in &devices {
                                upsert.execute(params![target.as_bytes(), stamped])?;
                            }
                        }
                    }
                    None => {
                        tx.execute(
                            "DELETE FROM command_receipt WHERE command_id = ?1",
                            [command.id.as_bytes()],
                        )?;
                    }
                }
                Ok(came_to)
            }
            held => Ok(held),
        })
    }

    /// When `target` was cleanly ejected, if it has not been attached since.
    pub fn sync_ejected_at(&self, target: Id) -> Result<Option<i64>, Error> {
        self.read(move |db| {
            Ok(db
                .query_row(
                    "SELECT ejected_at_ms FROM sync_eject WHERE target_pid = ?1",
                    [target.as_bytes()],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Clears any persisted clean-eject timestamp for `target`, and drops
    /// `target` from any open eject command so a later crash-retry never
    /// stamps a device that has since reattached.
    pub fn clear_sync_ejected_at(&self, target: Id) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            tx.execute(
                "DELETE FROM sync_eject WHERE target_pid = ?1",
                [target.as_bytes()],
            )?;
            tx.execute(
                "DELETE FROM sync_eject_open WHERE target_pid = ?1",
                [target.as_bytes()],
            )?;
            Ok(())
        })
    }
}

fn held_eject(db: &rusqlite::Connection, command: &Command) -> Result<Option<Eject>, Error> {
    let held = crate::jobs::receipt(db, command)?;
    Ok(held.map(|held| serde_json::from_str(&held)).transpose()?)
}

fn put_eject(db: &rusqlite::Connection, command: &Command, came_to: &Eject) -> Result<(), Error> {
    db.execute(
        "UPDATE command_receipt SET result_json = ?2 WHERE command_id = ?1",
        (command.id.as_bytes(), serde_json::to_string(came_to)?),
    )?;
    Ok(())
}
