//! The preview of a target's next sync, kept in memory while the server runs:
//! recomputed on demand and the record of nothing. Persistent `skip` conflict
//! choices live in `library.db` (`device_skip_choice`); clean-eject timestamps
//! live in `library.db` (`device.ejected_at_ms`), while eject command
//! receipts remain in `server.db` (`command_receipt`).

use std::collections::{HashMap, HashSet};
use std::sync::PoisonError;

use ritornel_contract::{
    DeviceAmount, DeviceBasis, DeviceChoice, DeviceHow, DeviceResolution, DeviceRoom, Format,
    SyncActionErrorCode, SyncActionKind as Kind, SyncActionReason as Reason,
};
use serde::{Deserialize, Serialize};

use super::plan::{Action, Baseline, Choice, Plan, signature_text};
use super::records::SyncLabel;
use crate::{Command, Error, Id, LibraryStore, ServerStore, WriteRequest};

/// Key in `server_setting` holding the persisted monotonic floor for
/// `planRevision`. Each boot (or exhausted 512-revision block) advances past
/// this floor by a fresh 24-bit CSPRNG + millisecond multiple of
/// `PLAN_BLOCK_STRIDE` (`1..=2^24` whole blocks), keeping revisions strictly
/// increasing across ordinary saves and restarts (~2.1 million claims below
/// `2^53`) while ensuring any two claims with distinct salts land in completely
/// disjoint blocks (`2^-24` whole-block collision chance under OS entropy).
const PLAN_REVISION_FLOOR_KEY: &str = "sync.plan_revision_floor";
const PLAN_SALT_MASK: u64 = (1 << 24) - 1;
const PLAN_BLOCK_STRIDE: u64 = 512;
const PLAN_MAX_REVISION: u64 = (1 << 53) - 1;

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
    pub error: Option<(SyncActionErrorCode, Option<String>)>,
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
    pub how: Option<DeviceHow>,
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
    pub choice: Option<DeviceChoice>,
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
            reason: action.reason.clone(),
            rule: action.rule,
            appearance: action.appearance_id,
            album: action.album,
            path: action
                .destination
                .as_ref()
                .and_then(|destination| destination.key())
                .map(|key| key.to_storage()),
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
    /// The room as last seen: `LastSeen`, without `after`/`over_bytes`.
    pub room: DeviceRoom,
    /// What each rule wanted.
    pub wanted: Vec<(Id, DeviceAmount)>,
}

/// A preview to keep.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanPreview {
    /// What tells this plan from one that does anything else.
    pub fingerprint: [u8; 32],
    /// The library's revision it is of.
    pub library_revision: i64,
    /// Whether it is from an inventory taken now.
    pub basis: DeviceBasis,
    /// Whether all that is wanted fits.
    pub fits: bool,
    /// What is said of it.
    pub summary_json: String,
    /// Last-seen room and per-rule wanted amounts to cache alongside the plan.
    pub cache: Option<TargetCache>,
    /// Its actions, in order.
    pub rows: Vec<PlanRow>,
    /// Optional conflict-choice generation observed before computing this
    /// preview (`ServerStore::sync_choice_generation`); when `Some(expected)`
    /// and choices have since committed, `save_sync_plan` declines to install
    /// the stale preview.
    pub choice_generation: Option<u64>,
}

/// A preview that was kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPlan {
    /// Strictly increasing revision assigned in memory: stays stable while the
    /// fingerprint matches and advances across changes and deletes.
    pub revision: u64,
    /// Whether it is from an inventory taken then.
    pub basis: DeviceBasis,
    /// Whether all that is wanted fits.
    pub fits: bool,
    /// What is said of it.
    pub summary_json: String,
}

#[derive(Debug, Clone)]
struct MemoryPlan {
    revision: u64,
    fingerprint: [u8; 32],
    basis: DeviceBasis,
    fits: bool,
    summary_json: String,
    rows: Vec<PlanRow>,
}

#[derive(Debug, Clone)]
struct EphemeralChoice {
    object: i64,
    signature: String,
    choice: DeviceChoice,
    updated_at_ms: i64,
}

/// Ephemeral per-target sync state kept in RAM on [`ServerStore`].
#[derive(Debug, Default)]
pub(crate) struct SyncRuntimeState {
    /// Next revision to issue in the active boot epoch (`0` until lazily seeded
    /// from `server_setting` on the first preview save of this boot).
    next_revision: u64,
    /// Exclusive upper bound of the current boot epoch's revision block.
    revision_limit: u64,
    plans: HashMap<Id, MemoryPlan>,
    target_cache: HashMap<Id, TargetCache>,
    ephemeral_choices: HashMap<(Id, Id), EphemeralChoice>,
    /// Targets currently inside a `choose_sync` DB commit; while reserved here,
    /// concurrent `save_sync_plan` calls do not install a consumable preview
    /// and `consume_sync_plan` returns `false`.
    resolving_targets: HashSet<Id>,
    /// Per-target monotonic counter incremented whenever `choose_sync` commits
    /// choices, so a planner that read choices before a commit cannot publish
    /// a stale preview after the reservation is released.
    choice_generations: HashMap<Id, u64>,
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
        /// Targets sharing the disk being ejected that have not reattached or
        /// been forgotten since the eject began.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        devices: Vec<Id>,
    },
    /// It is ejected.
    Done,
    /// It was cut short, and the device may have come again since.
    Refused,
}

impl ServerStore {
    /// Lazily claims a strictly higher `PLAN_BLOCK_STRIDE`-revision block
    /// above `sync.plan_revision_floor` by stepping forward by a fresh 24-bit
    /// entropy + millisecond count of whole `PLAN_BLOCK_STRIDE`-sized blocks
    /// (`1..=2^24`), so distinct salts yield completely non-overlapping blocks
    /// after a backup restore while keeping every issued revision strictly
    /// increasing on an intact database and safely within 53-bit JSON integers.
    fn claim_plan_block(&self) -> Result<(u64, u64), Error> {
        self.transact(|tx, now_ms, entropy| {
            use rusqlite::OptionalExtension;
            let raw: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM server_setting WHERE key = ?1",
                    [PLAN_REVISION_FLOOR_KEY],
                    |row| row.get(0),
                )
                .optional()?;
            let floor = match raw {
                Some(text) => serde_json::from_str::<u64>(&text).map_err(|_| {
                    Error::Corrupt("sync.plan_revision_floor is not an unsigned integer")
                })?,
                None => 0,
            };
            let mut bytes = [0_u8; 8];
            entropy.fill(&mut bytes)?;
            let rand_bits = u64::from_le_bytes(bytes);
            let time_bits = u64::from_le_bytes(now_ms.to_le_bytes());
            let step_blocks = ((rand_bits ^ time_bits) & PLAN_SALT_MASK) + 1;
            let step = step_blocks
                .checked_mul(PLAN_BLOCK_STRIDE)
                .ok_or(Error::Corrupt("sync.plan_revision_floor overflowed"))?;
            let base = floor
                .checked_add(step)
                .ok_or(Error::Corrupt("sync.plan_revision_floor overflowed"))?;
            let limit = base
                .checked_add(PLAN_BLOCK_STRIDE)
                .ok_or(Error::Corrupt("sync.plan_revision_floor overflowed"))?;
            if limit - 1 > PLAN_MAX_REVISION {
                return Err(Error::Corrupt(
                    "sync.plan_revision_floor exceeded 53-bit JSON safe integer range",
                ));
            }
            tx.execute(
                "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                (PLAN_REVISION_FLOOR_KEY, limit.to_string()),
            )?;
            Ok((base, limit))
        })
    }

    /// Returns the current conflict-choice generation for `target`, used by
    /// planners to detect whether a concurrent `choose_sync` committed between
    /// reading choices and saving the resulting preview.
    pub fn sync_choice_generation(&self, target: Id) -> u64 {
        let state = self
            .sync_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.choice_generations.get(&target).copied().unwrap_or(0)
    }

    /// Keeps the preview of a target's next sync in place of the one before,
    /// and returns its `planRevision`. When the fingerprint matches the stored
    /// preview, updates it in place so `revision` stays stable; when changed
    /// or absent, advances `revision` strictly across both saves and server
    /// restarts. Also updates the target cache when `preview.cache` is provided.
    ///
    /// While `choose_sync` holds a reservation on `target`, or when
    /// `preview.choice_generation` predates a committed `choose_sync`, a
    /// concurrent save still advances `revision` and updates `target_cache`,
    /// but does not install a consumable preview computed from old choices.
    pub fn save_sync_plan(&self, target: Id, mut preview: PlanPreview) -> Result<u64, Error> {
        for (ordinal, row) in preview.rows.iter_mut().enumerate() {
            row.ordinal = ordinal as u64;
        }
        loop {
            let needs_block = {
                let mut state = self
                    .sync_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(cache) = preview.cache.take() {
                    state.target_cache.insert(target, cache);
                }
                let current_gen = state.choice_generations.get(&target).copied().unwrap_or(0);
                let stale = state.resolving_targets.contains(&target)
                    || preview
                        .choice_generation
                        .is_some_and(|expected| expected != current_gen);
                if !stale
                    && let Some(existing) = state.plans.get_mut(&target)
                    && existing.fingerprint == preview.fingerprint
                {
                    existing.basis = preview.basis;
                    existing.fits = preview.fits;
                    existing.summary_json = preview.summary_json;
                    existing.rows = preview.rows;
                    return Ok(existing.revision);
                }
                if state.next_revision > 0 && state.next_revision < state.revision_limit {
                    let revision = state.next_revision;
                    state.next_revision += 1;
                    if !stale {
                        state.plans.insert(
                            target,
                            MemoryPlan {
                                revision,
                                fingerprint: preview.fingerprint,
                                basis: preview.basis,
                                fits: preview.fits,
                                summary_json: preview.summary_json,
                                rows: preview.rows,
                            },
                        );
                    }
                    return Ok(revision);
                }
                true
            };
            if needs_block {
                let (base, limit) = self.claim_plan_block()?;
                let mut state = self
                    .sync_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if state.next_revision < base {
                    state.next_revision = base;
                    state.revision_limit = limit;
                }
            }
        }
    }

    /// Atomically consumes a target's stored preview if it still stands at
    /// `plan_revision` (and matches `fingerprint`, when given). Returns `true`
    /// iff a preview was consumed. When consumed and `cache` is provided,
    /// updates the target cache under the same lock.
    pub fn consume_sync_plan(
        &self,
        target: Id,
        plan_revision: u64,
        fingerprint: Option<[u8; 32]>,
        cache: Option<TargetCache>,
    ) -> Result<bool, Error> {
        let mut state = self
            .sync_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.resolving_targets.contains(&target) {
            return Ok(false);
        }
        let matches = state.plans.get(&target).is_some_and(|plan| {
            plan.revision == plan_revision
                && fingerprint.is_none_or(|hash| plan.fingerprint == hash)
        });
        if !matches {
            return Ok(false);
        }
        state.plans.remove(&target);
        if let Some(cache) = cache {
            state.target_cache.insert(target, cache);
        }
        Ok(true)
    }

    /// Drops a target's stored preview without touching its choices, eject
    /// state, or last-seen room/wanted cache (used on startup recovery when
    /// closing a crash-interrupted open run).
    pub fn clear_sync_plan(&self, target: Id) {
        let mut state = self
            .sync_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.plans.remove(&target);
    }

    /// The last-seen room and per-rule wanted amounts cached for `target`.
    pub fn sync_target_cache(&self, target: Id) -> Option<TargetCache> {
        let state = self
            .sync_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.target_cache.get(&target).cloned()
    }

    /// The preview of a target's next sync, where one was made.
    pub fn sync_plan(&self, target: Id) -> Result<Option<StoredPlan>, Error> {
        let state = self
            .sync_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(state.plans.get(&target).map(|plan| StoredPlan {
            revision: plan.revision,
            basis: plan.basis,
            fits: plan.fits,
            summary_json: plan.summary_json.clone(),
        }))
    }

    /// The actions of the preview at `revision`, in order: `None` where that
    /// is no longer the preview.
    pub fn sync_plan_rows(&self, target: Id, revision: u64) -> Option<Vec<PlanRow>> {
        let state = self
            .sync_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state
            .plans
            .get(&target)
            .filter(|plan| plan.revision == revision)
            .map(|plan| plan.rows.clone())
    }

    /// Forgets a target's in-memory preview, cached display state, ephemeral
    /// choices, moving-root marker, and open eject entries. Durable `skip`
    /// choices and `ejected_at_ms` are cleared in `library.db` by
    /// [`LibraryStore::forget_sync_target`].
    pub fn delete_sync_plan(&self, target: Id) -> Result<(), Error> {
        {
            let mut state = self
                .sync_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.plans.remove(&target);
            state.target_cache.remove(&target);
            state.ephemeral_choices.retain(|(t, _), _| *t != target);
        }
        let _eject = self
            .eject_transition
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.transact(move |tx, _, _| {
            tx.execute(
                "DELETE FROM server_setting WHERE key = ?1",
                [super::store::moving_key(target)],
            )?;
            prune_open_ejects_tx(tx, target)
        })
    }

    /// The choices made on a target's conflicts that are of the files it is
    /// recorded to hold now: persistent `skip` choices from `library.db`
    /// merged with ephemeral non-skip choices from this run.
    pub fn sync_choices(
        &self,
        library: &LibraryStore,
        target: Id,
        recorded: &[Baseline],
    ) -> Result<Vec<Choice>, Error> {
        let open: HashSet<i64> = recorded.iter().map(|one| one.object).collect();
        let mut found = library.device_skip_choices(target, recorded)?;
        let state = self
            .sync_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut ephemeral: Vec<(i64, Id, Choice)> = state
            .ephemeral_choices
            .iter()
            .filter(|((t, _), item)| *t == target && open.contains(&item.object))
            .map(|((_, action), item)| {
                (
                    item.updated_at_ms,
                    *action,
                    Choice {
                        action: *action,
                        signature: item.signature.clone(),
                        choice: item.choice,
                    },
                )
            })
            .collect();
        ephemeral.sort_by_key(|(at_ms, action, _)| (*at_ms, *action));
        for (_, action, choice) in ephemeral {
            if let Some(existing) = found.iter_mut().find(|c| c.action == action) {
                *existing = choice;
            } else {
                found.push(choice);
            }
        }
        Ok(found)
    }

    /// Carries out the command that makes choices on a target's conflicts,
    /// once, atomically validating and consuming `plan_revision` under the
    /// RAM lock so no concurrent run can consume the same preview, verifying
    /// conflict action IDs and signatures, recording durable `skip` choices
    /// (and their `library_revision` receipt) atomically in `library.db` or
    /// recording a server-local receipt when only ephemeral choices change,
    /// invalidating any preview saved during the write, and updating RAM
    /// choices without holding `sync_state` across database writes.
    ///
    /// Returns `Ok(Some(rev))` when `library.db` committed (or replayed) a
    /// library revision, or `Ok(None)` when only ephemeral choices were
    /// recorded in `server.db`.
    pub fn choose_sync(
        &self,
        library: &LibraryStore,
        request: WriteRequest,
        target: Id,
        plan_revision: u64,
        all: Option<DeviceChoice>,
        choices: &[DeviceResolution],
    ) -> Result<Option<i64>, ChooseSyncError> {
        self.choose_sync_inner(
            library,
            request,
            (target, plan_revision),
            all,
            choices,
            || {},
        )
    }

    #[cfg(test)]
    pub(crate) fn choose_sync_with_hook(
        &self,
        library: &LibraryStore,
        request: WriteRequest,
        target_plan: (Id, u64),
        all: Option<DeviceChoice>,
        choices: &[DeviceResolution],
        after_reserve: impl FnOnce(),
    ) -> Result<Option<i64>, ChooseSyncError> {
        self.choose_sync_inner(library, request, target_plan, all, choices, after_reserve)
    }

    fn choose_sync_inner(
        &self,
        library: &LibraryStore,
        request: WriteRequest,
        (target, plan_revision): (Id, u64),
        all: Option<DeviceChoice>,
        choices: &[DeviceResolution],
        after_reserve: impl FnOnce(),
    ) -> Result<Option<i64>, ChooseSyncError> {
        let _resolve = self
            .choose_sync_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(command) = request.command {
            if let Some(written) = library.replay(&command).map_err(ChooseSyncError::Engine)? {
                return Ok(Some(written.revision));
            }
            if self
                .read(move |db| Ok(crate::jobs::receipt(db, &command)?.is_some()))
                .map_err(ChooseSyncError::Engine)?
            {
                return Ok(None);
            }
        }

        // Validate against the current preview and remove it under the same
        // brief RAM-only lock before releasing `sync_state`, so neither a
        // concurrent run preflight (`consume_sync_plan`) nor another resolve
        // can reuse `plan_revision` while database I/O runs.
        let made: Vec<(i64, Choice)> = {
            let mut state = self
                .sync_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(plan) = state
                .plans
                .get(&target)
                .filter(|plan| plan.revision == plan_revision)
            else {
                return Err(ChooseSyncError::PlanStale);
            };
            let conflict_rows: Vec<(Id, &RowDetail)> = plan
                .rows
                .iter()
                .filter(|row| row.kind == Kind::Conflict)
                .map(|row| (row.id, &row.detail))
                .collect();
            let file = |detail: &RowDetail| {
                let conflict = detail.conflict.as_ref()?;
                let signature = Some(conflict.signature.clone()).filter(|one| !one.is_empty())?;
                Some((conflict.object?, signature))
            };
            let made = match all {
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
                    // Validate every item first, then collapse duplicate action
                    // IDs to their final choice so library.db and RAM always
                    // converge to the same state before and after restart.
                    let mut validated = Vec::with_capacity(choices.len());
                    for one in choices {
                        let Some((_, detail)) = conflict_rows
                            .iter()
                            .find(|(id, _)| *id == one.sync_action_id.into())
                        else {
                            return Err(ChooseSyncError::NotFound);
                        };
                        let Some((object, _)) =
                            file(detail).filter(|(_, signature)| *signature == one.signature)
                        else {
                            return Err(ChooseSyncError::Signature(one.sync_action_id.into()));
                        };
                        validated.push((
                            object,
                            Choice {
                                action: one.sync_action_id.into(),
                                signature: one.signature.clone(),
                                choice: one.choice,
                            },
                        ));
                    }
                    let mut collapsed: Vec<(i64, Choice)> = Vec::with_capacity(validated.len());
                    for (object, choice) in validated {
                        if let Some(pos) = collapsed
                            .iter()
                            .position(|(_, c)| c.action == choice.action)
                        {
                            collapsed.remove(pos);
                        }
                        collapsed.push((object, choice));
                    }
                    collapsed
                }
            };
            state.plans.remove(&target);
            state.resolving_targets.insert(target);
            made
        };
        struct TargetReserve<'a> {
            store: &'a ServerStore,
            target: Id,
            active: bool,
        }
        impl Drop for TargetReserve<'_> {
            fn drop(&mut self) {
                if self.active {
                    let mut state = self
                        .store
                        .sync_state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    state.resolving_targets.remove(&self.target);
                }
            }
        }
        let mut reserve = TargetReserve {
            store: self,
            target,
            active: true,
        };
        after_reserve();

        let mut skips = Vec::new();
        let mut cleared_skips = Vec::new();
        for (object, choice) in &made {
            if choice.choice == DeviceChoice::Skip {
                skips.push((*object, choice.action, choice.signature.clone()));
            } else {
                cleared_skips.push(choice.action);
            }
        }

        // Commit at most ONE database transaction: if durable skip rows change,
        // `library.db` commits them together with `library_revision`; otherwise
        // `server.db` records `command_receipt` for the ephemeral choice.
        let library_revision = library
            .apply_device_skip_choices(request, target, &skips, &cleared_skips)
            .map_err(ChooseSyncError::Engine)?;
        let now = if library_revision.is_some() {
            library.clock().now_ms()
        } else if let Some(command) = request.command {
            self.transact(move |tx, now, _| {
                if crate::jobs::receipt(tx, &command)?.is_none() {
                    crate::jobs::record_receipt(
                        tx,
                        &command,
                        request.method,
                        &target.to_string(),
                        now,
                    )?;
                }
                Ok(now)
            })
            .map_err(ChooseSyncError::Engine)?
        } else {
            library.clock().now_ms()
        };

        let mut state = self
            .sync_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for (object, choice) in made {
            if choice.choice == DeviceChoice::Skip {
                state.ephemeral_choices.remove(&(target, choice.action));
            } else {
                state.ephemeral_choices.insert(
                    (target, choice.action),
                    EphemeralChoice {
                        object,
                        signature: choice.signature,
                        choice: choice.choice,
                        updated_at_ms: now,
                    },
                );
            }
        }
        state.plans.remove(&target);
        state.resolving_targets.remove(&target);
        let generation = state.choice_generations.entry(target).or_insert(0);
        *generation = generation.wrapping_add(1);
        reserve.active = false;
        Ok(library_revision)
    }

    /// Lets go of the ephemeral choices that a run which did all of it has left
    /// nothing for: those that destroy or give up a file. Durable `skip`
    /// choices in `library.db` stay for as long as their conflict does.
    pub fn choices_carried_out(&self, target: Id) {
        let mut state = self
            .sync_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.ephemeral_choices.retain(|(t, _), _| *t != target);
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
        let _eject = self
            .eject_transition
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.transact(move |tx, now, _| {
            let begun = Eject::Begun {
                boot,
                arrival,
                at_ms: now,
                devices,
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
    /// `stamp_at = Some(at_ms)`, persists `ejected_at_ms` in `library.db`
    /// (`device`) for every device still listed in `Begun.devices` before
    /// flipping the receipt in `server.db` to `Eject::Done`. Every eject
    /// transition (`begin_eject`, `end_eject`, `clear_eject_on_attach`,
    /// `delete_sync_plan`) holds `eject_transition` so the receipt cannot
    /// change between the two writes; if `library.db` fails, `server.db` stays
    /// `Begun` and remains retryable.
    pub fn end_eject(
        &self,
        library: &LibraryStore,
        command: Command,
        came_to: Option<Eject>,
        stamp_at: Option<i64>,
    ) -> Result<Option<Eject>, Error> {
        let _eject = self
            .eject_transition
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if matches!(came_to, Some(Eject::Done))
            && let Some(stamped) = stamp_at
            && let Some(Eject::Begun { devices, .. }) =
                self.read(move |db| held_eject(db, &command))?
        {
            library.set_sync_ejected_at(&devices, stamped)?;
        }
        self.transact(move |tx, _, _| match held_eject(tx, &command)? {
            Some(Eject::Begun { .. }) => {
                match &came_to {
                    Some(came_to) => put_eject(tx, &command, came_to)?,
                    None => {
                        tx.execute(
                            "DELETE FROM command_receipt WHERE command_uuid = ?1",
                            [command.id.as_bytes()],
                        )?;
                    }
                }
                Ok(came_to)
            }
            held => Ok(held),
        })
    }

    /// Atomically prunes `target` from any open `devices.eject` receipts and
    /// clears its persisted `ejected_at_ms` under `eject_transition` so a
    /// concurrent `end_eject` retry can never stamp a reattaching device.
    pub fn clear_eject_on_attach(&self, library: &LibraryStore, target: Id) -> Result<(), Error> {
        let _eject = self
            .eject_transition
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.transact(move |tx, _, _| prune_open_ejects_tx(tx, target))?;
        library.clear_sync_ejected_at(target)
    }
}

fn prune_open_ejects_tx(tx: &rusqlite::Connection, target: Id) -> Result<(), Error> {
    let open: Vec<([u8; 16], String)> = {
        let mut select = tx.prepare_cached(
            "SELECT command_uuid, result_json FROM command_receipt WHERE method = 'devices.eject'",
        )?;
        let rows = select.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut update =
        tx.prepare_cached("UPDATE command_receipt SET result_json = ?2 WHERE command_uuid = ?1")?;
    for (command_uuid, result_json) in open {
        let Ok(Eject::Begun {
            boot,
            arrival,
            at_ms,
            mut devices,
        }) = serde_json::from_str::<Eject>(&result_json)
        else {
            continue;
        };
        let before = devices.len();
        devices.retain(|id| *id != target);
        if devices.len() != before {
            let updated = serde_json::to_string(&Eject::Begun {
                boot,
                arrival,
                at_ms,
                devices,
            })?;
            update.execute((command_uuid, updated))?;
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
        "UPDATE command_receipt SET result_json = ?2 WHERE command_uuid = ?1",
        (command.id.as_bytes(), serde_json::to_string(came_to)?),
    )?;
    Ok(())
}
