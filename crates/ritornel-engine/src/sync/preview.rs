//! The preview of a target's next sync, in `server.db`: made again whenever
//! it is wanted, and the record of nothing. Only a choice made on one of its
//! conflicts outlives it, until a run has carried that out.

use std::collections::{HashMap, HashSet};

use ritornel_contract::{
    Format, SyncDeviceActionKind as Kind, SyncDeviceActionReason as Reason, SyncDeviceBasis,
    SyncDeviceChoice, SyncDeviceHow,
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
    /// The source that wants it.
    pub source: Option<Id>,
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
    /// Why it was not done: a word, and what the system said.
    pub error: Option<(String, Option<String>)>,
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
        Self {
            id: action.id,
            kind: action.kind,
            reason: action.reason,
            source: action.source,
            appearance: action.appearance_id,
            album: action.album,
            path: action.path.clone(),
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
                from: action.file.as_ref().map(|file| file.from.clone()),
                to: action.file.as_ref().map(|file| file.to.clone()),
                how: action.file.as_ref().map(|file| file.how),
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
    /// Its actions, in order.
    pub rows: Vec<PlanRow>,
}

/// A preview that was kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPlan {
    /// It moves only when what the plan does moves.
    pub revision: u64,
    /// Whether it is from an inventory taken then.
    pub basis: SyncDeviceBasis,
    /// Whether all that is wanted fits.
    pub fits: bool,
    /// What is said of it.
    pub summary_json: String,
}

/// A choice on a conflict, as it is kept. It is of one record of a file: what
/// carries it out ends that record in the transaction that says it was done,
/// so that a choice is never carried out twice, whatever stops in between.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeptChoice {
    action: Id,
    object: i64,
    signature: String,
    choice: SyncDeviceChoice,
}

fn choices_key(target: Id) -> String {
    format!("sync.choices.{target}")
}

fn ejected_key(target: Id) -> String {
    format!("sync.ejected.{target}")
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
        /// Every device on the disk that is being ejected together.
        #[serde(default)]
        devices: Vec<Id>,
        /// When the eject was begun.
        #[serde(default)]
        at_ms: i64,
    },
    /// It is ejected.
    Done,
    /// It was cut short, and the device may have come again since.
    Refused,
}

impl ServerStore {
    /// Keeps the preview of a target's next sync in place of the one before,
    /// and gives its revision: the one it had, if it does the same.
    pub fn save_sync_plan(&self, target: Id, preview: PlanPreview) -> Result<u64, Error> {
        self.transact(move |tx, now, _| {
            let before: Option<(i64, [u8; 32])> = tx
                .query_row(
                    "SELECT plan_revision, inputs_hash FROM sync_plan WHERE target_pid = ?1",
                    [target.as_bytes()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let revision = match before {
                Some((revision, hash)) if hash == preview.fingerprint => revision,
                Some((revision, _)) => revision + 1,
                None => 1,
            };
            tx.execute(
                "DELETE FROM sync_plan WHERE target_pid = ?1",
                [target.as_bytes()],
            )?;
            tx.execute(
                "INSERT INTO sync_plan
                   (target_pid, plan_revision, inputs_hash, library_revision, basis, fits,
                    summary_json, made_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    target.as_bytes(),
                    revision,
                    preview.fingerprint,
                    preview.library_revision,
                    word(&preview.basis)?,
                    preview.fits,
                    preview.summary_json,
                    now,
                ],
            )?;
            let plan = tx.last_insert_rowid();
            let mut insert = tx.prepare_cached(
                "INSERT INTO sync_plan_action
                   (plan_id, action_pid, ordinal, kind, reason, source_pid, appearance_pid,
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
                    row.source.as_ref().map(Id::as_bytes),
                    row.appearance.as_ref().map(Id::as_bytes),
                    row.album.as_ref().map(Id::as_bytes),
                    row.path,
                    sql_bytes(row.bytes),
                    row.exact,
                    serde_json::to_string(&row.detail)?,
                ])?;
            }
            Ok(u64::try_from(revision).unwrap_or(0))
        })
    }

    /// The preview of a target's next sync, where one was made.
    pub fn sync_plan(&self, target: Id) -> Result<Option<StoredPlan>, Error> {
        self.read(|db| {
            db.query_row(
                "SELECT plan_revision, basis, fits, summary_json FROM sync_plan
                 WHERE target_pid = ?1",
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
                "SELECT a.action_pid, a.kind, a.reason, a.source_pid, a.appearance_pid,
                        a.album_pid, a.object_key, a.bytes, a.exact, a.detail_json, a.ordinal
                 FROM sync_plan p LEFT JOIN sync_plan_action a ON a.plan_id = p.id
                 WHERE p.target_pid = ?1 AND p.plan_revision = ?2 ORDER BY a.ordinal",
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
                    source: of(3)?,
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

    /// Forgets a target's preview, every choice on it, and what it was in the
    /// middle of.
    pub fn delete_sync_plan(&self, target: Id) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            tx.execute(
                "DELETE FROM sync_plan WHERE target_pid = ?1",
                [target.as_bytes()],
            )?;
            for key in [
                choices_key(target),
                ejected_key(target),
                super::store::moving_key(target),
            ] {
                tx.execute("DELETE FROM server_setting WHERE key = ?1", [key])?;
            }
            prune_eject_target(tx, target)?;
            Ok(())
        })
    }

    /// The choices made on a target's conflicts that are of the files it is
    /// recorded to hold now. One whose file was replaced, removed or let go
    /// of since has been carried out.
    pub fn sync_choices(&self, target: Id, recorded: &[Baseline]) -> Result<Vec<Choice>, Error> {
        let open: HashSet<i64> = recorded.iter().map(|one| one.object).collect();
        self.read(|db| {
            Ok(held_choices(db, target)?
                .into_iter()
                .filter(|one| open.contains(&one.object))
                .map(|one| Choice {
                    action: one.action,
                    signature: one.signature,
                    choice: one.choice,
                })
                .collect())
        })
    }

    /// Carries out the command that makes choices on a target's conflicts,
    /// once, each with the record of the file it is of. A later choice on a
    /// conflict takes the place of one before.
    pub fn choose_sync(
        &self,
        command: Command,
        method: &'static str,
        target: Id,
        made: Vec<(i64, Choice)>,
    ) -> Result<(), Error> {
        self.transact(move |tx, now, _| {
            if crate::jobs::receipt(tx, &command)?.is_some() {
                return Ok(());
            }
            let mut kept = held_choices(tx, target)?;
            for (object, choice) in &made {
                kept.retain(|one| one.action != choice.action);
                kept.push(KeptChoice {
                    action: choice.action,
                    object: *object,
                    signature: choice.signature.clone(),
                    choice: choice.choice,
                });
            }
            put_choices(tx, target, &kept)?;
            crate::jobs::record_receipt(tx, &command, method, &target.to_string(), now)
        })
    }

    /// Lets go of the choices that a run which did all of it has left nothing
    /// for: those that destroy or give up a file. One to skip stays for as
    /// long as its conflict does.
    pub fn choices_carried_out(&self, target: Id) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            let mut kept = held_choices(tx, target)?;
            let before = kept.len();
            kept.retain(|one| one.choice == SyncDeviceChoice::Skip);
            if kept.len() < before {
                put_choices(tx, target, &kept)?;
            }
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
                devices: devices.clone(),
                at_ms: now,
            };
            let Some(held) = held_eject(tx, &command)? else {
                let result = serde_json::to_string(&begun)?;
                crate::jobs::record_receipt(tx, &command, method, &result, now)?;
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
    /// `stamp_at = Some(at_ms)`, persists `sync.ejected.<id>` for every device
    /// still listed in `Begun.devices` in the same transaction.
    pub fn end_eject(
        &self,
        command: Command,
        came_to: Option<Eject>,
        stamp_at: Option<i64>,
    ) -> Result<Option<Eject>, Error> {
        self.transact(move |tx, _, _| match held_eject(tx, &command)? {
            Some(Eject::Begun { devices, .. }) => {
                match &came_to {
                    Some(came_to) => {
                        put_eject(tx, &command, came_to)?;
                        if matches!(came_to, Eject::Done)
                            && let Some(stamped) = stamp_at
                        {
                            let value = serde_json::to_string(&stamped)?;
                            for target in &devices {
                                tx.execute(
                                    "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
                                     ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                                    params![ejected_key(*target), value],
                                )?;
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
        let key = ejected_key(target);
        self.read(move |db| {
            let kept: Option<String> = db
                .query_row(
                    "SELECT value_json FROM server_setting WHERE key = ?1",
                    [key],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(kept
                .map(|value| serde_json::from_str::<i64>(&value))
                .transpose()?)
        })
    }

    /// Clears any persisted clean-eject timestamp for `target`, and drops
    /// `target` from any open `Eject::Begun` receipt so a later crash-retry
    /// never stamps a device that has since reattached.
    pub fn clear_sync_ejected_at(&self, target: Id) -> Result<(), Error> {
        let key = ejected_key(target);
        self.transact(move |tx, _, _| {
            tx.execute("DELETE FROM server_setting WHERE key = ?1", [key])?;
            prune_eject_target(tx, target)?;
            Ok(())
        })
    }
}

fn prune_eject_target(tx: &rusqlite::Connection, target: Id) -> Result<(), Error> {
    let mut select = tx.prepare(
        "SELECT id, result_json FROM command_receipt
         WHERE method = 'devices.eject' AND result_json LIKE '%\"begun\"%'",
    )?;
    let rows: Vec<(i64, String)> = select
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    drop(select);
    for (row_id, json) in rows {
        let Ok(mut eject) = serde_json::from_str::<Eject>(&json) else {
            continue;
        };
        if let Eject::Begun { devices, .. } = &mut eject {
            let before = devices.len();
            devices.retain(|one| *one != target);
            if devices.len() != before {
                tx.execute(
                    "UPDATE command_receipt SET result_json = ?2 WHERE id = ?1",
                    params![row_id, serde_json::to_string(&eject)?],
                )?;
            }
        }
    }
    Ok(())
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

fn held_choices(db: &rusqlite::Connection, target: Id) -> Result<Vec<KeptChoice>, Error> {
    let kept: Option<String> = db
        .query_row(
            "SELECT value_json FROM server_setting WHERE key = ?1",
            [choices_key(target)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match kept {
        Some(kept) => serde_json::from_str(&kept)?,
        None => Vec::new(),
    })
}

fn put_choices(db: &rusqlite::Connection, target: Id, kept: &[KeptChoice]) -> Result<(), Error> {
    db.execute(
        "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
        params![choices_key(target), serde_json::to_string(kept)?],
    )?;
    Ok(())
}
