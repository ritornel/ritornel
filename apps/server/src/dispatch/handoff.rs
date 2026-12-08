//! Hub coordination for moving a queue. See "Queue and session" in docs/internals/playback.md.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ritornel_contract::{
    ErrorCode, ErrorReason, HandoffResult, Id, LinkHandoffParams, PlaybackMoveParams, Receipt,
    ReceiptStatus, RpcError, methods::PlaybackMove,
};
use ritornel_engine::{Command, ServerStore};
use ritornel_playback::{
    PendingMove, accepted_load, begin_move, expect_load, forget_move, move_receipt, pending_moves,
};
use tokio::sync::Notify;

use super::{
    Core, fingerprint, lock,
    playback::{no_player, refused, settled},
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
    using: Mutex<HashMap<Id, Id>>,
    /// First-seen monotonic instant and initial age (ms) for each unaccepted
    /// handoff attempt, so forward wall-clock jumps during a run never
    /// prematurely age out a live move.
    seen: Mutex<HashMap<Id, (Instant, i64)>>,
    finished: Condvar,
    wake: Notify,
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
}

fn is_player_busy(error: &RpcError) -> bool {
    error.reason() == Some(ErrorReason::PlayerBusy)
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
    match error.kind() {
        ErrorCode::Invalid
        | ErrorCode::Forbidden
        | ErrorCode::Unsupported
        | ErrorCode::IdempotencyMismatch => true,
        // A code a newer peer added says only whether trying again may pass.
        ErrorCode::Unrecognized => !error.data.retryable,
        _ => false,
    }
}

fn stopping() -> RpcError {
    RpcError::new(ErrorCode::Unavailable, "the server is stopping")
}
fn unexpected() -> RpcError {
    RpcError::new(ErrorCode::Internal, "unexpected handoff reply")
}
fn late() -> RpcError {
    RpcError::new(
        ErrorCode::Unavailable,
        "the local player did not answer the handoff in time",
    )
}

impl Core {
    pub(crate) async fn run_moves(self: Arc<Self>) {
        let mut stop = self.shutdown_signal();
        while !self.is_stopping() {
            let Some(pending) = self.run_in_flight(Self::reconcile_moves).await else {
                break;
            };
            tokio::select! {
                biased;
                () = super::stopped(&mut stop) => break,
                () = self.moves.wake.notified() => {},
                () = tokio::time::sleep(RELEASE_RETRY), if pending => {},
            }
        }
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
    ///
    /// The step and a caller that gives up on it race to set `decided`: the
    /// step runs only if it sets it first, with the player held, so a caller
    /// told the step failed never finds it done after all.
    pub(super) fn local_handoff(
        &self,
        on: Id,
        p: LinkHandoffParams,
        decided: &AtomicBool,
    ) -> Result<HandoffResult, RpcError> {
        let target = match &p {
            LinkHandoffParams::Load { movement, .. } => movement.to_player_id,
            LinkHandoffParams::Take { movement } | LinkHandoffParams::Release { movement } => {
                movement.from_player_id
            }
        };
        if target != on.into() {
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
            } if snapshot.listener_id.is_none()
        ) && let Some(handles) = self.store_handles()
        {
            self.ensure_satellite_listener(&handles)?;
        }
        let (handles, slot) = self
            .with_stores(|s| {
                let slot = if on == self.server_id {
                    Arc::clone(&self.own)
                } else if matches!(&p, LinkHandoffParams::Load { .. }) {
                    self.external_player(s, on)?
                } else {
                    self.external_slot(on).ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "nothing has been played there")
                    })?
                };
                Ok::<_, RpcError>((s.handles(), slot))
            })
            .ok_or_else(stopping)??;
        let held = slot.lock_player()?;
        if decided.swap(true, Ordering::AcqRel) {
            return Err(late());
        }
        self.with_player(held, &handles, &slot, |player, server, _| {
            let mut events = Vec::new();
            // Answered as a result, so it is settled here, as a failed call is.
            let result = settled(player, |player| player.handoff(p, server, &mut events));
            let result = result.map_err(|(error, said)| {
                for event in said {
                    if !events.contains(&event) {
                        events.push(event);
                    }
                }
                refused(error)
            });
            Ok((result, events))
        })?
    }

    fn handoff_step(
        &self,
        id: Id,
        p: LinkHandoffParams,
        within: Duration,
    ) -> Result<HandoffResult, RpcError> {
        let rt = self.runtime.as_ref().ok_or_else(stopping)?;
        if id == self.server_id || self.is_external(id) {
            let core = self.me.upgrade().ok_or_else(stopping)?;
            let decided = Arc::new(AtomicBool::new(false));
            rt.block_on(async {
                let mut step = std::pin::pin!(core.run_in_flight({
                    let decided = Arc::clone(&decided);
                    move |core| core.local_handoff(id, p, &decided)
                }));
                let done = match tokio::time::timeout(within, &mut step).await {
                    Ok(done) => done,
                    // The step began in time, so its answer stands, however
                    // long it takes: a take is never made after its failure
                    // was reported. One that ends past the move's deadline
                    // still leaves the source paused, before any journal.
                    Err(_) if decided.swap(true, Ordering::AcqRel) => step.await,
                    Err(_) => return Err(late()),
                };
                done.ok_or_else(stopping)?
            })
        } else {
            let wire = serde_json::to_value(p).map_err(|_| unexpected())?;
            let answer =
                rt.block_on(self.call_player_within(id, "link.handoff", Some(wire), within))?;
            serde_json::from_value(answer).map_err(|_| unexpected())
        }
    }

    pub(super) fn move_playback(&self, m: PlaybackMoveParams) -> Result<Receipt, RpcError> {
        if m.from_player_id == m.to_player_id {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "choose two different players",
            ));
        }
        let command = Command {
            id: m.command_id.into(),
            fingerprint: fingerprint::<PlaybackMove>(&m)?,
        };
        let receipt = self.move_store(|s| begin_move(s, command))?;
        if receipt.status == ReceiptStatus::Done {
            return Ok(receipt);
        }
        // Leave a full second inside the uplink timeout. A resend may
        // have to wait for a probe and then replay the two player steps.
        let deadline = Instant::now() + Duration::from_secs(7);
        let claim = self
            .moves
            .claim(
                [m.from_player_id.into(), m.to_player_id.into()],
                m.command_id.into(),
                deadline.saturating_duration_since(Instant::now()),
            )
            .ok_or_else(busy)?;
        // A pending source may still be released. Nor may a late load
        // overwrite another move on a destination whose answer was lost.
        for pending in self.move_store(|s| pending_moves(s))? {
            let prior = pending.movement;
            if prior.from_player_id == m.from_player_id
                || prior.from_player_id == m.to_player_id
                || prior.to_player_id == m.from_player_id
                || prior.to_player_id == m.to_player_id
            {
                let Some(status) = self.move_receipt(prior)? else {
                    tracing::warn!(
                        movement = %prior.command_id,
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
                if prior.from_player_id == m.from_player_id
                    || prior.from_player_id == m.to_player_id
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
        self.move_store(|s| forget_move(s, pending))?;
        self.moves.forget_seen(pending.handoff_id.into());
        Ok(())
    }

    fn unaccepted_age_ms(&self, pending: &PendingMove) -> i64 {
        let mut seen = lock(&self.moves.seen);
        let (first_seen, initial_age_ms) =
            *seen.entry(pending.handoff_id.into()).or_insert_with(|| {
                let prior_age = self.started_at_ms.saturating_sub(pending.created_at_ms);
                (self.started_at, prior_age.max(0))
            });
        let elapsed_ms = i64::try_from(first_seen.elapsed().as_millis()).unwrap_or(i64::MAX);
        initial_age_ms.saturating_add(elapsed_ms)
    }

    fn is_stale_unaccepted(&self, pending: &PendingMove) -> bool {
        self.unaccepted_age_ms(pending) >= STALE_MOVE_AGE_MS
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
                        movement = %prior.command_id,
                        reason = %error.message,
                        "clearing refused prior handoff journal"
                    );
                    self.forget_pending(pending)?;
                    return Ok(true);
                }
                Err(error)
                    if error.known_kind() == ErrorCode::Unavailable
                        && !is_player_busy(&error)
                        && self.is_stale_unaccepted(&pending) =>
                {
                    tracing::warn!(
                        movement = %prior.command_id,
                        age_ms = self.unaccepted_age_ms(&pending),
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
            prior.from_player_id.into(),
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
                    movement = %prior.command_id,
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
        self.move_store(|s| move_receipt(s, m))
    }

    fn transfer(&self, m: PlaybackMoveParams, deadline: Instant) -> Result<Receipt, RpcError> {
        self.check_place(m.to_player_id.into())?;
        let HandoffResult::Taken { snapshot } = self.handoff_step(
            m.from_player_id.into(),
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
            handoff_id: attempt.into(),
            created_at_ms: now,
        };
        self.move_store(|s| expect_load(s, pending))?;
        self.moves.note_created(attempt);
        let load_wait = match remaining(deadline) {
            Ok(wait) => wait,
            Err(err) => {
                let _ = self.forget_pending(pending);
                return Err(err);
            }
        };
        let reply = self.handoff_step(
            m.to_player_id.into(),
            LinkHandoffParams::Load {
                movement: m,
                handoff_id: attempt.into(),
                snapshot: Some(snapshot),
            },
            load_wait,
        );
        match reply {
            Ok(HandoffResult::Loaded) => self.move_store(|s| accepted_load(s, m)),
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
            handoff_id: journal.handoff_id,
            snapshot: None,
        };
        match self.handoff_step(m.to_player_id.into(), check, within)? {
            HandoffResult::Loaded => self.move_store(|s| accepted_load(s, m)).map(Some),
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
        let Ok(moves) = self.move_store(|s| pending_moves(s)) else {
            return true;
        };
        let mut pending = false;
        for journal in moves {
            if self.is_stopping() {
                break;
            }
            let m = journal.movement;
            let result = (|| {
                let Some(receipt) = self.move_receipt(m)? else {
                    tracing::warn!(
                        movement = %m.command_id,
                        "clearing orphaned handoff journal with missing receipt"
                    );
                    self.forget_pending(journal)?;
                    return Ok(());
                };
                if receipt.status != ReceiptStatus::Done {
                    let _claim = self
                        .moves
                        .claim(
                            [m.from_player_id.into(), m.to_player_id.into()],
                            m.command_id.into(),
                            Duration::ZERO,
                        )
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
                    .claim(
                        [m.from_player_id.into()],
                        m.command_id.into(),
                        Duration::ZERO,
                    )
                    .ok_or_else(busy)?;
                if self.handoff_step(
                    m.from_player_id.into(),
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
                    tracing::warn!(
                        movement = %m.command_id,
                        reason = %e.message,
                        "ending a refused handoff"
                    );
                    pending |= self.forget_pending(journal).is_err();
                } else {
                    pending = true;
                }
            }
        }
        pending
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ritornel_contract::{
        ContextKind, ErrorCode, HandoffEntry, HandoffResult, HandoffSnapshot, Id,
        LinkHandoffParams, PlayContext, PlaybackMoveParams, Repeat, RpcError,
    };

    use super::permanent;
    use crate::testing::{core, with_player};

    /// A load the caller gave up on while the player was held never runs
    /// once the player is let go, and the same load sent again in time does.
    #[test]
    fn timed_out_load_leaves_queue() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (core, _scratch) = {
            let _rt = rt.enter();
            core()
        };
        with_player(&core);
        let here = core.server_id();
        let entry = Id::from_bytes([0xe1; 16]);
        let movement = PlaybackMoveParams {
            command_id: Id::from_bytes([0xc1; 16]).into(),
            from_player_id: Id::from_bytes([0xa1; 16]).into(),
            to_player_id: here.into(),
            entry_id: entry.into(),
        };
        let load = LinkHandoffParams::Load {
            movement,
            handoff_id: Id::from_bytes([0xd1; 16]).into(),
            snapshot: Some(HandoffSnapshot {
                entries: vec![HandoffEntry {
                    entry_id: entry.into(),
                    track_id: Id::from_bytes([0xf1; 16]).into(),
                    context: PlayContext::of(ContextKind::Manual, None),
                    shuffle_position: None,
                }],
                entry_id: entry.into(),
                position_ms: 0,
                playing: false,
                shuffle: false,
                repeat: Repeat::Off,
                observation_id: None,
                listener_id: Some(Id::from_bytes([0x11; 16]).into()),
                queue_revision: 1,
            }),
        };
        let held = core.own.lock_player().unwrap();
        let before = held.as_ref().unwrap().state().queue_revision;
        let late = core
            .handoff_step(here, load.clone(), Duration::from_millis(20))
            .unwrap_err();
        assert_eq!(late.kind(), ErrorCode::Unavailable);
        drop(held);
        rt.block_on(core.wait_in_flight());
        let revision = || {
            core.own
                .lock_player()
                .unwrap()
                .as_ref()
                .unwrap()
                .state()
                .queue_revision
        };
        assert_eq!(revision(), before);
        let answer = core.handoff_step(here, load, Duration::from_secs(60));
        assert_eq!(answer.unwrap(), HandoffResult::Loaded);
        assert!(revision() > before);
    }

    #[test]
    fn unknown_code_is_permanent_only_when_not_retryable() {
        let unknown = |retryable| {
            let mut error = RpcError::new(ErrorCode::Unrecognized, "later");
            error.data.retryable = retryable;
            error
        };
        assert!(permanent(&unknown(false)));
        assert!(!permanent(&unknown(true)));
        assert!(!permanent(&RpcError::new(ErrorCode::Unavailable, "")));
    }
}
