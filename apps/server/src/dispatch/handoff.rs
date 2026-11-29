//! Hub coordination for moving a queue. See "Queue and session" in docs/internals/playback.md.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use ritornel_contract::{
    ErrorCode, HandoffResult, Id, LinkHandoffParams, PlaybackMoveParams, Receipt, ReceiptStatus,
    RpcError, methods::PlaybackMove,
};
use ritornel_engine::{Command, ServerStore, playback::PendingMove};
use tokio::sync::Notify;

use super::{
    Core, fingerprint, lock,
    playback::{no_player, refused},
};

const STEP_WAIT: Duration = Duration::from_secs(3);
const RELEASE_RETRY: Duration = Duration::from_secs(2);
/// How long an unaccepted handoff journal may linger when its target is
/// unreachable before a subsequent overlapping move clears it so future moves
/// are not wedged. Confirmed (`Done`) journals are never aged out so the
/// source is always released once it returns.
const STALE_MOVE_AGE_MS: i64 = 60_000;

#[derive(Debug, Default)]
pub(super) struct Moves {
    core: OnceLock<Weak<Core>>,
    using: Mutex<HashMap<Id, Id>>,
    /// First-seen monotonic instant and initial age (ms) for each unaccepted
    /// handoff attempt, so forward wall-clock jumps during a run never
    /// prematurely age out a live move.
    seen: Mutex<HashMap<Id, (Instant, i64)>>,
    /// Monotonic and wall-clock timestamps captured once when the coordinator
    /// starts (or first checks staleness), used to anchor the initial age of
    /// journals persisted before startup while tracking elapsed time
    /// monotonically thereafter.
    started: OnceLock<(Instant, i64)>,
    finished: Condvar,
    wake: Notify,
    stopped: AtomicBool,
}

struct InUse<'a, const N: usize> {
    moves: &'a Moves,
    places: [Id; N],
}

impl<const N: usize> Drop for InUse<'_, N> {
    fn drop(&mut self) {
        let mut using = lock(&self.moves.using);
        for id in self.places {
            using.remove(&id);
        }
        self.moves.finished.notify_all();
    }
}

fn busy() -> RpcError {
    RpcError::new(
        ErrorCode::Unavailable,
        "a move is in progress on this player",
    )
}

impl Moves {
    /// Wait only for another invocation of this same command. Unrelated
    /// controllers get a busy reply immediately when their players overlap.
    fn claim<const N: usize>(
        &self,
        places: [Id; N],
        key: Id,
        wait: Duration,
    ) -> Option<InUse<'_, N>> {
        let using = lock(&self.using);
        let (mut using, _) = self
            .finished
            .wait_timeout_while(using, wait, |using| {
                !wait.is_zero()
                    && places
                        .iter()
                        .filter_map(|p| using.get(p))
                        .any(|k| *k == key)
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if places.iter().any(|p| using.contains_key(p)) {
            return None;
        }
        using.extend(places.map(|p| (p, key)));
        Some(InUse {
            moves: self,
            places,
        })
    }

    pub(super) fn player_available(&self) {
        self.wake.notify_one();
    }

    fn note_created(&self, attempt: Id) {
        lock(&self.seen)
            .entry(attempt)
            .or_insert_with(|| (Instant::now(), 0));
    }

    fn forget_seen(&self, attempt: Id) {
        lock(&self.seen).remove(&attempt);
    }

    fn unaccepted_age_ms(&self, pending: &PendingMove, now_ms: i64) -> i64 {
        let (started_mono, started_wall_ms) =
            *self.started.get_or_init(|| (Instant::now(), now_ms));
        let mut seen = lock(&self.seen);
        let (first_seen, initial_age_ms) = *seen.entry(pending.attempt).or_insert_with(|| {
            let prior_age = if pending.created_at_ms > 0 {
                started_wall_ms.saturating_sub(pending.created_at_ms).max(0)
            } else {
                0
            };
            (started_mono, prior_age)
        });
        let elapsed_ms = i64::try_from(first_seen.elapsed().as_millis()).unwrap_or(i64::MAX);
        initial_age_ms.saturating_add(elapsed_ms)
    }
}

fn is_player_busy(error: &RpcError) -> bool {
    error.data.details.get("reason").and_then(|v| v.as_str()) == Some("player_busy")
}

fn remaining(deadline: Instant) -> Result<Duration, RpcError> {
    let time = deadline.saturating_duration_since(Instant::now());
    if time.is_zero() {
        Err(busy())
    } else {
        Ok(time.min(STEP_WAIT))
    }
}

fn permanent(error: &RpcError) -> bool {
    matches!(
        error.kind(),
        ErrorCode::Invalid
            | ErrorCode::Forbidden
            | ErrorCode::Unsupported
            | ErrorCode::IdempotencyMismatch
    )
}

fn stopping() -> RpcError {
    RpcError::new(ErrorCode::Unavailable, "the server is stopping")
}
fn unexpected() -> RpcError {
    RpcError::new(ErrorCode::Internal, "unexpected handoff reply")
}

impl Core {
    pub(crate) fn start_moves(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let _ = self.moves.core.set(Arc::downgrade(self));
        let _ = self.moves.started.set((Instant::now(), self.now_ms()));
        let core = Arc::clone(self);
        tokio::spawn(async move {
            while !core.moves.stopped.load(Ordering::Acquire) {
                let work = Arc::clone(&core);
                let Ok(pending) = tokio::task::spawn_blocking(move || work.reconcile_moves()).await
                else {
                    break;
                };
                if pending {
                    tokio::select! {
                        () = core.moves.wake.notified() => {},
                        () = tokio::time::sleep(RELEASE_RETRY) => {},
                    }
                } else {
                    core.moves.wake.notified().await;
                }
            }
        })
    }

    pub(crate) fn stop_moves(&self) {
        self.moves.stopped.store(true, Ordering::Release);
        self.moves.wake.notify_one();
    }

    fn move_store<T>(
        &self,
        work: impl FnOnce(&ServerStore) -> Result<T, ritornel_engine::Error>,
    ) -> Result<T, RpcError> {
        self.with_stores(|s| work(&s.server))
            .ok_or_else(stopping)?
            .map_err(refused)
    }

    fn check_place(&self, id: Id) -> Result<(), RpcError> {
        if id == self.server_id {
            if self.has_player() {
                Ok(())
            } else {
                Err(no_player())
            }
        } else if self.is_external(id) {
            self.require_reachable_device(id)
        } else {
            self.require_online_player(id)
        }
    }

    /// Runs a step on the player `on` of this server. A queue given to an
    /// external player is the first command some have, and makes them.
    pub(super) fn local_handoff(
        &self,
        on: Id,
        p: LinkHandoffParams,
    ) -> Result<HandoffResult, RpcError> {
        let target = match &p {
            LinkHandoffParams::Load { movement, .. } => movement.to,
            LinkHandoffParams::Take { movement } | LinkHandoffParams::Release { movement } => {
                movement.from
            }
        };
        if target != on {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "handoff names another player",
            ));
        }
        if matches!(
            &p,
            LinkHandoffParams::Load {
                snapshot: Some(snapshot),
                ..
            } if snapshot.listener.is_none()
        ) && let Some(result) = self.with_stores(|s| self.ensure_satellite_listener(s))
        {
            result?;
        }
        self.with_stores(|s| {
            let slot = if on == self.server_id {
                Arc::clone(&self.own)
            } else if matches!(&p, LinkHandoffParams::Load { .. }) {
                self.external_player(s, on)?
            } else {
                self.external_slot(on).ok_or_else(|| {
                    RpcError::new(ErrorCode::Invalid, "nothing has been played there")
                })?
            };
            self.with_player(s, &slot, |player, server, _| {
                let mut events = Vec::new();
                let result = player.handoff(p, server, &mut events).map_err(refused);
                Ok((result, events))
            })
        })
        .ok_or_else(stopping)??
    }

    fn handoff_step(
        &self,
        id: Id,
        p: LinkHandoffParams,
        within: Duration,
    ) -> Result<HandoffResult, RpcError> {
        let rt = self.runtime.as_ref().ok_or_else(stopping)?;
        if id == self.server_id || self.is_external(id) {
            let core = self
                .moves
                .core
                .get()
                .and_then(Weak::upgrade)
                .ok_or_else(stopping)?;
            rt.block_on(async {
                tokio::time::timeout(
                    within,
                    tokio::task::spawn_blocking(move || core.local_handoff(id, p)),
                )
                .await
                .map_err(|_| {
                    RpcError::new(
                        ErrorCode::Unavailable,
                        "the local player did not answer the handoff in time",
                    )
                })?
                .map_err(|_| stopping())?
            })
        } else {
            let wire = serde_json::to_value(p).map_err(|_| unexpected())?;
            let answer =
                rt.block_on(self.call_player_within(id, "link.handoff", Some(wire), within))?;
            serde_json::from_value(answer).map_err(|_| unexpected())
        }
    }

    pub(super) fn move_playback(&self, m: PlaybackMoveParams) -> Result<Receipt, RpcError> {
        if m.from == m.to {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "choose two different players",
            ));
        }
        let command = Command {
            id: m.idempotency_key,
            fingerprint: fingerprint::<PlaybackMove>(&m)?,
        };
        let receipt = self.move_store(|s| s.begin_move(command))?;
        if receipt.status == ReceiptStatus::Done {
            return Ok(receipt);
        }
        // Leave a full second inside the uplink timeout. A resend may
        // have to wait for a probe and then replay the two player steps.
        let deadline = Instant::now() + Duration::from_secs(7);
        let claim = self
            .moves
            .claim(
                [m.from, m.to],
                m.idempotency_key,
                deadline.saturating_duration_since(Instant::now()),
            )
            .ok_or_else(busy)?;
        // A pending source may still be released. Nor may a late load
        // overwrite another move on a destination whose answer was lost.
        for pending in self.move_store(ServerStore::pending_moves)? {
            let prior = pending.movement;
            if prior.from == m.from || prior.from == m.to || prior.to == m.from || prior.to == m.to
            {
                let Some(status) = self.move_receipt(prior)? else {
                    tracing::warn!(
                        movement = %prior.idempotency_key,
                        "clearing orphaned handoff journal with missing receipt"
                    );
                    self.forget_pending(pending)?;
                    continue;
                };
                if prior == m {
                    if status.status == ReceiptStatus::Done {
                        return Ok(status);
                    }
                    if let Some(done) = self.probe_load(pending, remaining(deadline)?)? {
                        drop(claim);
                        self.moves.wake.notify_one();
                        return Ok(done);
                    }
                    continue;
                }
                if prior.from == m.from
                    || prior.from == m.to
                    || status.status != ReceiptStatus::Done
                {
                    if self.try_clear_prior(
                        pending,
                        status.status == ReceiptStatus::Done,
                        remaining(deadline)?,
                    )? {
                        continue;
                    }
                    return Err(busy());
                }
            }
        }
        // A worker may have finished a pending move between the first
        // receipt check and our claim.
        if let Some(saved) = self.move_receipt(m)?
            && saved.status == ReceiptStatus::Done
        {
            return Ok(saved);
        }
        let result = self.transfer(m, deadline);
        drop(claim);
        self.moves.wake.notify_one();
        result
    }

    fn forget_pending(&self, pending: PendingMove) -> Result<(), RpcError> {
        self.move_store(|s| s.forget_move(pending))?;
        self.moves.forget_seen(pending.attempt);
        Ok(())
    }

    fn is_stale_unaccepted(&self, pending: &PendingMove) -> bool {
        self.moves.unaccepted_age_ms(pending, self.now_ms()) >= STALE_MOVE_AGE_MS
    }

    /// Tries to settle an overlapping prior move journal (probe/release), or
    /// retire an unaccepted journal whose target is unreachable and stale.
    /// Confirmed (`Done`) journals are never aged out on transient errors so
    /// the source is always released once it returns.
    fn try_clear_prior(
        &self,
        pending: PendingMove,
        already_done: bool,
        within: Duration,
    ) -> Result<bool, RpcError> {
        let prior = pending.movement;
        if !already_done {
            match self.probe_load(pending, within) {
                Ok(None) => return Ok(true),
                Ok(Some(_)) => {
                    // The destination accepted the load; this move is now
                    // confirmed `Done` and may not be aged out below.
                }
                Err(error) if permanent(&error) => {
                    tracing::warn!(
                        movement = %prior.idempotency_key,
                        reason = %error.message,
                        "clearing refused prior handoff journal"
                    );
                    self.forget_pending(pending)?;
                    return Ok(true);
                }
                Err(error)
                    if error.kind() == ErrorCode::Unavailable
                        && !is_player_busy(&error)
                        && self.is_stale_unaccepted(&pending) =>
                {
                    tracing::warn!(
                        movement = %prior.idempotency_key,
                        age_ms = self.moves.unaccepted_age_ms(&pending, self.now_ms()),
                        reason = %error.message,
                        "clearing stale unaccepted handoff journal"
                    );
                    self.forget_pending(pending)?;
                    return Ok(true);
                }
                Err(_) => return Ok(false),
            }
        }
        match self.handoff_step(
            prior.from,
            LinkHandoffParams::Release { movement: prior },
            within,
        ) {
            Ok(HandoffResult::Released) => {
                self.forget_pending(pending)?;
                Ok(true)
            }
            Ok(_) => Ok(false),
            Err(error) if permanent(&error) => {
                tracing::warn!(
                    movement = %prior.idempotency_key,
                    reason = %error.message,
                    "clearing refused prior handoff release"
                );
                self.forget_pending(pending)?;
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    fn move_receipt(&self, m: PlaybackMoveParams) -> Result<Option<Receipt>, RpcError> {
        let command = Command {
            id: m.idempotency_key,
            fingerprint: fingerprint::<PlaybackMove>(&m)?,
        };
        Ok(self
            .move_store(|s| s.stored_result(command))?
            .and_then(|s| serde_json::from_str(&s).ok()))
    }

    fn transfer(&self, m: PlaybackMoveParams, deadline: Instant) -> Result<Receipt, RpcError> {
        self.check_place(m.to)?;
        let HandoffResult::Taken { snapshot } = self.handoff_step(
            m.from,
            LinkHandoffParams::Take { movement: m },
            remaining(deadline)?,
        )?
        else {
            return Err(unexpected());
        };
        // Check remaining budget before writing the journal, then compute
        // `load_wait` after writing so the load step excludes the DB write
        // and cleans up the journal if the deadline expired in between.
        let _ = remaining(deadline)?;
        let now = self.now_ms();
        let attempt = ritornel_engine::new_id(now, &*self.entropy).map_err(refused)?;
        let pending = PendingMove {
            movement: m,
            attempt,
            created_at_ms: now,
        };
        self.move_store(|s| s.expect_load(pending))?;
        self.moves.note_created(pending.attempt);
        let load_wait = match remaining(deadline) {
            Ok(wait) => wait,
            Err(err) => {
                let _ = self.forget_pending(pending);
                return Err(err);
            }
        };
        let reply = self.handoff_step(
            m.to,
            LinkHandoffParams::Load {
                movement: m,
                attempt,
                snapshot: Some(snapshot),
            },
            load_wait,
        );
        match reply {
            Ok(HandoffResult::Loaded) => self.move_store(|s| s.accepted_load(m)),
            Ok(HandoffResult::NotLoaded) => {
                self.forget_pending(pending)?;
                Err(busy())
            }
            Ok(_) => {
                self.forget_pending(pending)?;
                Err(unexpected())
            }
            Err(e) => {
                if permanent(&e) || is_player_busy(&e) {
                    self.forget_pending(pending)?;
                    return Err(e);
                }
                // Best-effort probe and fence while still holding the claim so
                // an answered load returns `done` and an unanswered one fences
                // the target immediately when the target is reachable. If the
                // probe itself fails transiently, keep the unaccepted journal
                // for background reconciliation.
                let probe_wait = deadline
                    .saturating_duration_since(Instant::now())
                    .clamp(Duration::from_millis(500), STEP_WAIT);
                match self.probe_load(pending, probe_wait) {
                    Ok(Some(receipt)) => Ok(receipt),
                    Ok(None) => Err(e),
                    Err(probe_err) => {
                        if permanent(&probe_err) {
                            let _ = self.forget_pending(pending);
                        }
                        Err(e)
                    }
                }
            }
        }
    }

    fn probe_load(
        &self,
        journal: PendingMove,
        within: Duration,
    ) -> Result<Option<Receipt>, RpcError> {
        let m = journal.movement;
        let check = LinkHandoffParams::Load {
            movement: m,
            attempt: journal.attempt,
            snapshot: None,
        };
        match self.handoff_step(m.to, check, within)? {
            HandoffResult::Loaded => self.move_store(|s| s.accepted_load(m)).map(Some),
            HandoffResult::NotLoaded => {
                self.forget_pending(journal)?;
                Ok(None)
            }
            _ => Err(unexpected()),
        }
    }

    /// Reconcile lost load answers and retry releases. A receipt probe cannot
    /// install a queue, even if the destination never received the original load.
    fn reconcile_moves(&self) -> bool {
        let Ok(moves) = self.move_store(ServerStore::pending_moves) else {
            return true;
        };
        let mut pending = false;
        for journal in moves {
            if self.moves.stopped.load(Ordering::Acquire) {
                break;
            }
            let m = journal.movement;
            let result = (|| {
                let Some(receipt) = self.move_receipt(m)? else {
                    tracing::warn!(
                        movement = %m.idempotency_key,
                        "clearing orphaned handoff journal with missing receipt"
                    );
                    self.forget_pending(journal)?;
                    return Ok(());
                };
                if receipt.status != ReceiptStatus::Done {
                    let _claim = self
                        .moves
                        .claim([m.from, m.to], m.idempotency_key, Duration::ZERO)
                        .ok_or_else(busy)?;
                    let Some(receipt) = self.move_receipt(m)? else {
                        self.forget_pending(journal)?;
                        return Ok(());
                    };
                    if receipt.status != ReceiptStatus::Done
                        && self.probe_load(journal, STEP_WAIT)?.is_none()
                    {
                        return Ok(());
                    }
                }
                let _source = self
                    .moves
                    .claim([m.from], m.idempotency_key, Duration::ZERO)
                    .ok_or_else(busy)?;
                if self.handoff_step(
                    m.from,
                    LinkHandoffParams::Release { movement: m },
                    STEP_WAIT,
                )? != HandoffResult::Released
                {
                    return Err(unexpected());
                }
                self.forget_pending(journal)?;
                Ok(())
            })();
            // A missing player or definitive rejection ends this obligation.
            // Transient failures (offline peer or active move claim) keep the
            // journal so confirmed moves always release the source once it
            // returns; unaccepted journals age out only when blocking a new
            // move (`try_clear_prior`).
            if let Err(e) = result {
                if permanent(&e) {
                    tracing::warn!(movement = %m.idempotency_key, reason = %e.message, "ending a refused handoff");
                    pending |= self.forget_pending(journal).is_err();
                } else {
                    pending = true;
                }
            }
        }
        pending
    }
}
