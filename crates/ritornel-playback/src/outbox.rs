//! Delivering finished listens to the hub, from the outbox. See "Recording a
//! listen" in docs/internals/playback.md and "Jobs and outbox" in
//! docs/internals/server.md.
//!
//! A listen is staged in `server.db` and its delivery is an outbox row,
//! written in the transaction that closed it. Delivering is the one ingest
//! call: on a hub a call into the library here, and on a satellite a call
//! to its hub. Only
//! once the hub has the listen do its staging row and its outbox row go,
//! so a crash between the two sends it again, and the hub, keyed on the
//! listen's ID, writes nothing the second time.

use crate::store::{
    Staged, delivered, delivery_failed, delivery_quarantined, due_deliveries,
    forget_quarantined_resumes, forget_resume, staged_in, staged_record, staged_resumes,
};
use crate::{Clock, Error, ServerStore};
use ritornel_domain::history::EndReason;
use ritornel_store::history_record::{ContextId, LISTEN_RECORD_VERSION, ListenRecord};
use ritornel_store::sqlite::snapshot;

/// The most deliveries one pass makes.
const PER_PASS: u32 = 100;

/// The longest a failed delivery waits before it is tried again.
pub const MAX_BACKOFF_MS: i64 = 5 * 60 * 1000;

/// What a pass of deliveries did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Delivered {
    /// Listens the hub now has, and whose rows here are gone.
    pub delivered: Vec<crate::Id>,
    /// Of those, the ones it had already: a resend.
    pub duplicates: usize,
    /// Of those, the ones it already held as another record.
    pub conflicts: Vec<crate::Id>,
    /// Deliveries that failed transiently, each with why, to be tried again.
    pub failed: Vec<(crate::Id, String)>,
    /// Deliveries parked after a rejection or a local read error. The ID is
    /// `None` when the row's `observation_uuid` itself is malformed.
    pub quarantined: Vec<(Option<crate::Id>, String)>,
    /// When the next delivery that is not due yet is due.
    pub next_due_ms: Option<i64>,
}

/// Whether `error`, from the destination, is a permanent rejection of the
/// listen that retrying will never fix. The destination's own corruption is
/// not the listen's, and is tried again.
///
/// A hub's own player delivers into the library it holds, so a listen that
/// library cannot take ([`Error::BadListen`]) names what this server itself
/// lost, and waits in quarantine for an operator. A satellite's hub answers
/// the same refusal as `invalid` with no reason, which the satellite tries
/// again, since the hub it reaches may yet be restored or relinked; what
/// reaches it here as [`Error::RejectedListen`] is only what no hub takes.
/// [`Error::CommandMismatch`] is a listen whose ID another endpoint's listen
/// holds, which no retry changes on either path.
fn is_permanent(error: &Error) -> bool {
    matches!(
        error,
        Error::BadListen(_) | Error::RejectedListen(_) | Error::CommandMismatch { .. }
    )
}

/// The record a staged listen is sent as.
pub(crate) fn record(staged: &Staged, actor: Option<crate::Id>) -> Result<ListenRecord, Error> {
    let ended = staged
        .ended
        .as_ref()
        .ok_or(Error::Corrupt("a listen to deliver that is still open"))?;
    let handoff_mono_ms = (ended.end_reason == EndReason::Shutdown)
        .then_some(ended.handoff_mono_ms)
        .flatten();
    let started = &staged.started;
    let kind = started.context_kind.as_str();
    // A context that names nothing never carries an ID: one that does is
    // malformed, and is quarantined rather than sent without it.
    let context_id = match started.context_uuid {
        None => None,
        Some(id) => Some(ContextId::named(kind, id).ok_or(Error::BadListen(
            "its context kind names no entity, yet it carries a context ID",
        ))?),
    };
    Ok(ListenRecord {
        record_version: LISTEN_RECORD_VERSION,
        observation_id: started.listen_id.into(),
        listener_id: started.listener.into(),
        actor_session_id: actor.map(Into::into),
        played_on_server_id: started.played_on_server.into(),
        // A server's own player is the server: left out, as it was before
        // there were others, so a listen sent again is the same record.
        player_id: Some(started.player)
            .filter(|player| *player != started.played_on_server)
            .map(Into::into),
        track_id: started.appearance.into(),
        audio_asset_id: started.asset.into(),
        copy_kind: started.copy_kind.as_str().to_owned(),
        hardware_kind: started.hardware_kind,
        via: started.via,
        source_item_id: started.source_item.into(),
        source_revision_number: started.source_revision,
        started_at_ms: started.started_at_ms,
        zone_name: started.zone_name.clone(),
        started_mono_ms: started.started_mono_ms,
        boot_id: started.boot.into(),
        start_reason: started.start_reason.as_str().to_owned(),
        continues_observation_id: started.continues.map(Into::into),
        start_position_ms: started.start_position_ms,
        track_duration_ms: started.track_duration_ms,
        played_ms: staged.heard.played_ms,
        heard_ranges: serde_json::from_str(&staged.heard.ranges_json)
            .map_err(|_| Error::Corrupt("invalid heard_ranges_json in observation_outbox"))?,
        heard_ranges_approximate: staged.heard.ranges_approximate,
        max_position_ms: staged.heard.max_position_ms,
        seek_count: staged.heard.seek_count,
        pause_count: staged.heard.pause_count,
        end_position_ms: ended.end_position_ms,
        end_reason: ended.end_reason.as_str().to_owned(),
        ended_at_ms: ended.ended_at_ms,
        ended_mono_ms: ended.ended_mono_ms,
        handoff_mono_ms,
        context_kind: kind.to_owned(),
        context_id,
        shuffle: started.shuffle,
        output_name: started.output_name.clone(),
        platform: started.platform,
    })
}

/// The record the staged listen `listen_id` is sent as, read in one
/// snapshot. The inner error is the row's: [`Error::Corrupt`] where it can
/// never be sent, because it cannot be read, is gone or is still open,
/// [`Error::BadListen`] where it reads but is malformed, which delivery
/// quarantines as no destination would take it, and any other from reading
/// what it names, which is tried again with the row alone. The outer one is
/// the read's own, such as the reader pool's, and says nothing of the row.
fn record_to_send(
    server: &ServerStore,
    listen_id: crate::Id,
) -> Result<Result<ListenRecord, Error>, Error> {
    server.read(|db| {
        snapshot(db, |db| match staged_in(db, listen_id) {
            Ok(Some(staged)) => Ok(staged_record(db, &staged)),
            Ok(None) => Ok(Err(Error::Corrupt(
                "an outbox row for a listen that is not staged",
            ))),
            Err(error @ Error::Corrupt(_)) => Ok(Err(error)),
            Err(error) => Err(error),
        })
    })
}

/// Forgets each staged resume pointer or continuation naming an already
/// quarantined or unreadable staged listen, without needing `library.db`.
/// Runs on every server's startup (hub and satellite) before any player is
/// restored.
pub fn forget_unresumable_resumes(server: &ServerStore) -> Result<Vec<crate::Id>, Error> {
    let mut forgotten = forget_quarantined_resumes(server)?;
    for listen_id in staged_resumes(server)? {
        if matches!(
            record_to_send(server, listen_id)?,
            Err(Error::BadListen(_) | Error::Corrupt(_))
        ) {
            forget_resume(server, listen_id)?;
            forgotten.push(listen_id);
        }
    }
    Ok(forgotten)
}

/// Forgets each listen a resume would continue for which `holds_another`
/// reports the library already holds another record, and returns those. A
/// `server.db` put back from a backup can have a listen open that ended and
/// was delivered before `library.db` was copied: closed as a crash, it is
/// another record of that listen, and what is played next is a play of its
/// own rather than more of the one that ended. A listen whose ID another
/// endpoint's observation holds is forgotten too: it is quarantined rather
/// than delivered, and a resume of it would join that endpoint's listen.
///
/// For a server's start, once crashed listens are closed and before any
/// player is restored. A listen delivered is no longer staged, so it is
/// asked before any is delivered.
pub fn forget_superseded_resumes(
    server: &ServerStore,
    holds_another: &dyn Fn(&ListenRecord) -> Result<bool, Error>,
) -> Result<Vec<crate::Id>, Error> {
    let mut forgotten = Vec::new();
    for listen_id in staged_resumes(server)? {
        // A listen no library would take cannot be held by this one, nor
        // continued: no resume names it, its row stays for delivery to
        // quarantine, and the start goes on.
        let record = match record_to_send(server, listen_id)? {
            Err(Error::BadListen(_) | Error::Corrupt(_)) => {
                forget_resume(server, listen_id)?;
                continue;
            }
            other => other?,
        };
        if holds_another(&record)? {
            forget_resume(server, listen_id)?;
            forgotten.push(listen_id);
        }
    }
    Ok(forgotten)
}

/// What a listen's destination answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// The destination recorded the listen.
    Stored,
    /// The destination already had this exact listen.
    Duplicate,
    /// The destination already had a different record under the same ID.
    Conflict,
}

/// What takes a listen in: the library's ingest, here or at the hub.
pub type Ingest<'a> = &'a dyn Fn(&ListenRecord) -> Result<DeliveryOutcome, Error>;

/// Where listens are delivered.
pub struct Destination<'a> {
    /// The library that takes them in. A listen heard from another waits.
    pub library: crate::Id,
    /// What takes one in.
    pub ingest: Ingest<'a>,
}

impl std::fmt::Debug for Destination<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Destination")
            .field("library", &self.library)
            .finish_non_exhaustive()
    }
}

/// Delivers the listens whose turn has come to wherever `to` takes them,
/// removing each from `server.db` once accepted. A delivery that fails is
/// tried again later, waiting twice as long each time up to `max_backoff_ms`.
///
/// `after_ingest` is for crash testing: it runs between the destination's
/// commit and removal here. `stop` is asked before each listen is sent, and
/// after one fails. Once it says to stop, the pass ends there: the listens
/// it has not sent, and one whose sending the stop cut short, are left as
/// they were, staged and due, for the next run, and no next pass is asked
/// for in this one.
pub fn deliver_listens_to(
    server: &ServerStore,
    to: &Destination<'_>,
    clock: &dyn Clock,
    after_ingest: &dyn Fn() -> Result<(), Error>,
    max_backoff_ms: i64,
    stop: &dyn Fn() -> bool,
) -> Result<Delivered, Error> {
    deliver_listens_with(
        server,
        to,
        clock,
        after_ingest,
        max_backoff_ms,
        stop,
        &|_| {},
    )
}

/// As [`deliver_listens_to`], invoking `on_unresumable` before a conflicted
/// or permanently quarantined listen is removed or parked in `server.db`.
/// Running live-player invalidation before the atomic database update ensures
/// neither a concurrent player command nor a mid-pass crash can resurrect an
/// invalidated resume pointer after the outbox row is removed.
pub fn deliver_listens_with(
    server: &ServerStore,
    to: &Destination<'_>,
    clock: &dyn Clock,
    after_ingest: &dyn Fn() -> Result<(), Error>,
    max_backoff_ms: i64,
    stop: &dyn Fn() -> bool,
    on_unresumable: &dyn Fn(crate::Id),
) -> Result<Delivered, Error> {
    let now = clock.now_ms();
    let mut done = Delivered::default();
    let mut remaining = PER_PASS;
    let mut next_due_ms: Option<i64> = None;
    let mut stopped = false;

    while remaining > 0 {
        if stop() {
            stopped = true;
            break;
        }
        let (due, queried_next) = due_deliveries(server, to.library, now, remaining)?;
        if let Some(at) = queried_next {
            next_due_ms = Some(next_due_ms.map_or(at, |next| next.min(at)));
        }
        if due.is_empty() {
            break;
        }
        let mut progressed = false;
        for delivery in due {
            if stop() {
                stopped = true;
                break;
            }
            remaining -= 1;
            let Some(listen_id) = delivery.listen_id else {
                let reason =
                    Error::Corrupt("corrupt observation_uuid in observation_outbox").to_string();
                delivery_quarantined(server, delivery.row, None, reason.clone(), now)?;
                done.quarantined.push((None, reason));
                progressed = true;
                continue;
            };
            let sent = match record_to_send(server, listen_id)? {
                Ok(record) => (to.ingest)(&record),
                // A staged listen that cannot be read here is never sent.
                Err(unreadable @ Error::Corrupt(_)) => {
                    let reason = unreadable.to_string();
                    on_unresumable(listen_id);
                    delivery_quarantined(
                        server,
                        delivery.row,
                        Some(listen_id),
                        reason.clone(),
                        now,
                    )?;
                    done.quarantined.push((Some(listen_id), reason));
                    progressed = true;
                    continue;
                }
                Err(error) => Err(error),
            };
            match sent {
                Ok(outcome) => {
                    after_ingest()?;
                    let conflict = outcome == DeliveryOutcome::Conflict;
                    if conflict {
                        on_unresumable(listen_id);
                    }
                    delivered(server, listen_id, conflict)?;
                    if outcome == DeliveryOutcome::Duplicate {
                        done.duplicates += 1;
                    } else if conflict {
                        done.conflicts.push(listen_id);
                    }
                    done.delivered.push(listen_id);
                    progressed = true;
                }
                // Cut short by the stop, it may have reached the hub or not:
                // the next run sends it again, and the hub takes it once.
                Err(_) if stop() => {
                    stopped = true;
                    break;
                }
                Err(error) if is_permanent(&error) => {
                    let reason = error.to_string();
                    on_unresumable(listen_id);
                    delivery_quarantined(
                        server,
                        delivery.row,
                        Some(listen_id),
                        reason.clone(),
                        now,
                    )?;
                    done.quarantined.push((Some(listen_id), reason));
                    progressed = true;
                }
                Err(error) => {
                    let wait = (1000_i64 << delivery.attempts.clamp(0, 20)).min(max_backoff_ms);
                    let at = now.saturating_add(wait);
                    delivery_failed(server, delivery.row, error.to_string(), at)?;
                    next_due_ms = Some(next_due_ms.map_or(at, |next| next.min(at)));
                    done.failed.push((listen_id, error.to_string()));
                }
            }
        }
        if stopped || !progressed {
            break;
        }
    }
    if stopped {
        next_due_ms = None;
    } else if remaining == 0 {
        // A full pass may have left more that are due already: the next pass
        // is due at once.
        next_due_ms = Some(now);
    }
    Ok(Delivered {
        next_due_ms,
        ..done
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::Id;
    use crate::store::outbox_depths;
    use crate::testing::{CountingEntropy, FixedClock};

    #[test]
    fn delivery_quarantines_malformed_row_without_blocking_later_listens() {
        const T0: i64 = 1_763_000_000_000;
        let clock = Arc::new(FixedClock::at(T0));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let bad_id = Id::from_bytes([0x11; 16]);
        let good_id = Id::from_bytes([0x22; 16]);
        let library_id = Id::from_bytes([0x33; 16]);

        server
            .transact(move |tx, _, _| {
                // Row 1: corrupt end_reason written past CHECK constraints.
                tx.execute_batch("PRAGMA ignore_check_constraints = ON")?;
                tx.execute(
                    "INSERT INTO observation_outbox (
                       observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                       track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                       source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                       start_reason, start_position_ms, track_duration_ms, context_kind,
                       shuffle, checkpoint_position_ms, checkpoint_at_ms,
                       end_position_ms, end_reason, ended_at_ms,
                       next_attempt_at_ms, queued_at_ms)
                     VALUES (?1, zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16),
                       zeroblob(16), 'master', zeroblob(16), 1, ?2, 0, zeroblob(16),
                       'user_pick', 0, 1000, 'manual', 0, 1000, ?2,
                       1000, 'corrupt_reason', ?2, ?2, ?2)",
                    (bad_id.as_bytes(), T0),
                )?;
                tx.execute_batch("PRAGMA ignore_check_constraints = OFF")?;
                // Row 2: valid closed listen queued right after the corrupt row.
                tx.execute(
                    "INSERT INTO observation_outbox (
                       observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                       track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                       source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                       start_reason, start_position_ms, track_duration_ms, context_kind,
                       shuffle, checkpoint_position_ms, checkpoint_at_ms,
                       end_position_ms, end_reason, ended_at_ms,
                       next_attempt_at_ms, queued_at_ms)
                     VALUES (?1, zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16),
                       zeroblob(16), 'master', zeroblob(16), 1, ?2, 0, zeroblob(16),
                       'user_pick', 0, 1000, 'manual', 0, 1000, ?2,
                       1000, 'finished', ?2, ?2, ?2)",
                    (good_id.as_bytes(), T0),
                )?;
                tx.execute(
                    "INSERT INTO playback_session
                         (player_uuid, resume_observation_uuid, updated_at_ms)
                     VALUES (zeroblob(16), ?1, ?2)",
                    (bad_id.as_bytes(), T0),
                )?;
                Ok(())
            })
            .unwrap();

        // Starting on a restored database must reach delivery despite the unreadable row.
        forget_superseded_resumes(&server, &|_| panic!("corrupt resume reached history")).unwrap();
        let resume: Option<Vec<u8>> = server
            .read(|db| {
                Ok(db.query_row(
                    "SELECT resume_observation_uuid FROM playback_session",
                    [],
                    |row| row.get("resume_observation_uuid"),
                )?)
            })
            .unwrap();
        assert_eq!(resume, None);
        let delivered = deliver_listens_to(
            &server,
            &Destination {
                library: library_id,
                ingest: &|record| {
                    assert_eq!(Id::from(record.observation_id), good_id);
                    Ok(DeliveryOutcome::Stored)
                },
            },
            &*clock,
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();

        assert_eq!(delivered.delivered, vec![good_id]);
        assert_eq!(delivered.quarantined.len(), 1);
        assert_eq!(delivered.quarantined[0].0, Some(bad_id));
        assert!(delivered.failed.is_empty());

        let depths = outbox_depths(&server, T0).unwrap();
        assert_eq!(depths.pending, 0);
        assert_eq!(depths.quarantined, 1);
    }

    #[test]
    fn delivery_quarantines_malformed_listen_uuid_without_blocking_later_listens() {
        const T0: i64 = 1_763_000_000_000;
        let clock = Arc::new(FixedClock::at(T0));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let good_id = Id::from_bytes([0x23; 16]);
        let library_id = Id::from_bytes([0x34; 16]);

        server
            .transact(move |tx, _, _| {
                // Row 1: 15-byte observation_uuid written past CHECK constraints.
                tx.execute_batch("PRAGMA ignore_check_constraints = ON")?;
                tx.execute(
                    "INSERT INTO observation_outbox (
                       observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                       track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                       source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                       start_reason, start_position_ms, track_duration_ms, context_kind,
                       shuffle, checkpoint_position_ms, checkpoint_at_ms,
                       end_position_ms, end_reason, ended_at_ms,
                       next_attempt_at_ms, queued_at_ms)
                     VALUES (?1, zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16),
                       zeroblob(16), 'master', zeroblob(16), 1, ?2, 0, zeroblob(16),
                       'user_pick', 0, 1000, 'manual', 0, 1000, ?2,
                       1000, 'finished', ?2, ?2, ?2)",
                    (&[0x11_u8; 15][..], T0),
                )?;
                tx.execute_batch("PRAGMA ignore_check_constraints = OFF")?;
                // Row 2: valid closed listen queued right after the malformed UUID row.
                tx.execute(
                    "INSERT INTO observation_outbox (
                       observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                       track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                       source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                       start_reason, start_position_ms, track_duration_ms, context_kind,
                       shuffle, checkpoint_position_ms, checkpoint_at_ms,
                       end_position_ms, end_reason, ended_at_ms,
                       next_attempt_at_ms, queued_at_ms)
                     VALUES (?1, zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16),
                       zeroblob(16), 'master', zeroblob(16), 1, ?2, 0, zeroblob(16),
                       'user_pick', 0, 1000, 'manual', 0, 1000, ?2,
                       1000, 'finished', ?2, ?2, ?2)",
                    (good_id.as_bytes(), T0),
                )?;
                Ok(())
            })
            .unwrap();

        let delivered = deliver_listens_to(
            &server,
            &Destination {
                library: library_id,
                ingest: &|record| {
                    assert_eq!(Id::from(record.observation_id), good_id);
                    Ok(DeliveryOutcome::Stored)
                },
            },
            &*clock,
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();

        assert_eq!(delivered.delivered, vec![good_id]);
        assert_eq!(delivered.quarantined.len(), 1);
        assert_eq!(delivered.quarantined[0].0, None);
        assert!(delivered.failed.is_empty());

        let depths = outbox_depths(&server, T0).unwrap();
        assert_eq!(depths.pending, 0);
        assert_eq!(depths.quarantined, 1);
    }

    /// Queues a closed listen whose delivery is next tried at `next_at_ms`.
    fn queue(server: &ServerStore, listen: Id, next_at_ms: i64) {
        queue_with_quarantine(server, listen, next_at_ms, None);
    }

    fn queue_with_quarantine(
        server: &ServerStore,
        listen: Id,
        next_at_ms: i64,
        quarantined_at_ms: Option<i64>,
    ) {
        server
            .transact(move |tx, _, _| {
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
                       zeroblob(16), 'master', zeroblob(16), 1, 1000, 0, zeroblob(16),
                       'user_pick', 0, 1000, 'manual', 0, 1000, 1000,
                       1000, 'finished', 1000, ?2, 1000, ?3)",
                    (listen.as_bytes(), next_at_ms, quarantined_at_ms),
                )?;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn unreadable_heard_ranges_stay_quarantined_while_later_listens_drain() {
        const NOW: i64 = 1000;
        let clock = Arc::new(FixedClock::at(NOW));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let library = Id::from_bytes([1; 16]);
        let corrupt = Id::from_bytes([2; 16]);
        let good = Id::from_bytes([3; 16]);
        queue(&server, corrupt, NOW);
        queue(&server, good, NOW);
        server
            .transact(move |tx, _, _| {
                // Valid SQLite JSON with the wrong shape.
                tx.execute(
                    "UPDATE observation_outbox SET heard_ranges_json = '[1]'
                     WHERE observation_uuid = ?1",
                    [corrupt.as_bytes()],
                )?;
                Ok(())
            })
            .unwrap();
        let pass = || {
            deliver_listens_to(
                &server,
                &Destination {
                    library,
                    ingest: &|record| {
                        assert_eq!(Id::from(record.observation_id), good);
                        Ok(DeliveryOutcome::Stored)
                    },
                },
                &*clock,
                &|| Ok(()),
                MAX_BACKOFF_MS,
                &|| false,
            )
            .unwrap()
        };
        let first = pass();
        let reason = Error::Corrupt("invalid heard_ranges_json in observation_outbox").to_string();
        assert_eq!(first.delivered, [good]);
        assert_eq!(first.quarantined, [(Some(corrupt), reason.clone())]);
        assert!(first.failed.is_empty());
        assert_eq!(pass(), Delivered::default());
        let parked = crate::outbox_listens(&server, true).unwrap();
        assert_eq!(parked.len(), 1);
        assert_eq!(parked[0].listen_id, Some(corrupt));
        assert_eq!(parked[0].last_error.as_ref(), Some(&reason));
    }

    #[test]
    fn quarantined_row_stays_put_at_clock_end() {
        const NOW: i64 = i64::MAX - MAX_BACKOFF_MS;
        let clock = Arc::new(FixedClock::at(NOW));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let library = Id::from_bytes([0x34; 16]);
        queue_with_quarantine(&server, Id::from_bytes([0x29; 16]), NOW, Some(NOW));
        let (due, next) = crate::store::due_deliveries(&server, library, NOW, PER_PASS).unwrap();
        assert!(due.is_empty());
        assert_eq!(next, None);
        let depths = outbox_depths(&server, NOW).unwrap();
        assert_eq!(
            (depths.pending, depths.ready, depths.quarantined),
            (0, 0, 1)
        );

        // Even when backoff saturates at i64::MAX, the row remains pending (not quarantined).
        clock.set(i64::MAX - 1);
        queue(&server, Id::from_bytes([0x2a; 16]), i64::MAX - 2);
        let delivered = deliver_listens_to(
            &server,
            &Destination {
                library,
                ingest: &|_| Err(Error::Corrupt("the hub could not take it")),
            },
            &*clock,
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();
        assert_eq!(delivered.failed.len(), 1);
        assert_eq!(delivered.next_due_ms, Some(i64::MAX));
        let depths = outbox_depths(&server, NOW).unwrap();
        assert_eq!((depths.pending, depths.quarantined), (1, 1));
    }

    #[test]
    fn retry_put_off_while_clock_ran_ahead_is_due_once_it_is_back() {
        const T0: i64 = 1_763_000_000_000;
        let clock = Arc::new(FixedClock::at(T0));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let ahead = Id::from_bytes([0x27; 16]);
        let waiting = Id::from_bytes([0x28; 16]);
        // One put off by a pass whose clock read ten days ahead, one by the
        // longest backoff from now, and one quarantined.
        queue(&server, ahead, T0 + 10 * 24 * 60 * 60 * 1000);
        queue(&server, waiting, T0 + MAX_BACKOFF_MS);
        queue_with_quarantine(&server, Id::from_bytes([0x2b; 16]), T0, Some(T0));
        let delivered = deliver_listens_to(
            &server,
            &Destination {
                library: Id::from_bytes([0x34; 16]),
                ingest: &|_| Ok(DeliveryOutcome::Stored),
            },
            &*clock,
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();
        assert_eq!(delivered.delivered, [ahead]);
        assert_eq!(delivered.next_due_ms, Some(T0 + MAX_BACKOFF_MS));
        let depths = outbox_depths(&server, T0).unwrap();
        assert_eq!(
            (depths.pending, depths.ready, depths.quarantined),
            (1, 0, 1)
        );
    }

    #[test]
    fn delivery_quarantines_context_id_its_kind_does_not_name() {
        const T0: i64 = 1_763_000_000_000;
        let clock = Arc::new(FixedClock::at(T0));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let manual_id = Id::from_bytes([0x24; 16]);
        let album_id = Id::from_bytes([0x25; 16]);
        let release = Id::from_bytes([0x26; 16]);
        server
            .transact(move |tx, _, _| {
                // The manual listen's ID is written past the CHECK that refuses it.
                tx.execute_batch("PRAGMA ignore_check_constraints = ON")?;
                for (id, kind) in [(manual_id, "manual"), (album_id, "album")] {
                    tx.execute(
                        "INSERT INTO observation_outbox (
                           observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                           track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                           source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                           start_reason, start_position_ms, track_duration_ms, context_kind,
                           context_uuid, shuffle, checkpoint_position_ms, checkpoint_at_ms,
                           end_position_ms, end_reason, ended_at_ms,
                           next_attempt_at_ms, queued_at_ms)
                         VALUES (?1, zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16),
                           zeroblob(16), 'master', zeroblob(16), 1, ?2, 0, zeroblob(16),
                           'user_pick', 0, 1000, ?3, ?4, 0, 1000, ?2,
                           1000, 'finished', ?2, ?2, ?2)",
                        (id.as_bytes(), T0, kind, release.as_bytes()),
                    )?;
                }
                tx.execute_batch("PRAGMA ignore_check_constraints = OFF")?;
                Ok(())
            })
            .unwrap();

        let delivered = deliver_listens_to(
            &server,
            &Destination {
                library: Id::from_bytes([0x35; 16]),
                ingest: &|record| {
                    // Only the album's listen is sent, naming its release.
                    assert_eq!(Id::from(record.observation_id), album_id);
                    assert_eq!(record.context_id, Some(ContextId::Release(release.into())));
                    Ok(DeliveryOutcome::Stored)
                },
            },
            &*clock,
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();

        assert_eq!(delivered.delivered, vec![album_id]);
        let [(quarantined, reason)] = delivered.quarantined.as_slice() else {
            panic!("{:?}", delivered.quarantined);
        };
        assert_eq!(*quarantined, Some(manual_id));
        assert!(reason.contains("context ID"), "{reason}");
        assert!(delivered.failed.is_empty());
    }
    #[test]
    fn startup_forgets_resume_of_a_malformed_listen_and_delivery_quarantines_it() {
        const T0: i64 = 1_763_000_000_000;
        let clock = Arc::new(FixedClock::at(T0));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let listen = Id::from_bytes([0x27; 16]);
        server
            .transact(move |tx, _, _| {
                // Closed as a crash, its context kind names nothing yet it
                // carries an ID (past the CHECK), and the player would resume it.
                tx.execute_batch("PRAGMA ignore_check_constraints = ON")?;
                tx.execute(
                    "INSERT INTO observation_outbox (
                       observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                       track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                       source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                       start_reason, start_position_ms, track_duration_ms, context_kind,
                       context_uuid, shuffle, checkpoint_position_ms, checkpoint_at_ms,
                       end_position_ms, end_reason, ended_at_ms,
                       next_attempt_at_ms, queued_at_ms)
                     VALUES (?1, zeroblob(16), zeroblob(16), zeroblob(16), zeroblob(16),
                       zeroblob(16), 'master', zeroblob(16), 1, ?2, 0, zeroblob(16),
                       'user_pick', 0, 1000, 'manual', ?1, 0, 500, ?2,
                       500, 'crash', ?2, ?2, ?2)",
                    (listen.as_bytes(), T0),
                )?;
                tx.execute_batch("PRAGMA ignore_check_constraints = OFF")?;
                tx.execute(
                    "INSERT INTO playback_session (player_uuid, resume_observation_uuid,
                                                   updated_at_ms)
                     VALUES (zeroblob(16), ?1, ?2)",
                    (listen.as_bytes(), T0),
                )?;
                Ok(())
            })
            .unwrap();

        let forgotten = forget_superseded_resumes(&server, &|_| {
            panic!("a listen no library takes is never asked after")
        })
        .unwrap();
        assert!(forgotten.is_empty(), "{forgotten:?}");
        let (resume, staged): (Option<Vec<u8>>, i64) = server
            .read(|db| {
                Ok(db.query_row(
                    "SELECT (SELECT resume_observation_uuid FROM playback_session) AS resume,
                            (SELECT count(*) FROM observation_outbox) AS staged",
                    [],
                    |row| Ok((row.get("resume")?, row.get("staged")?)),
                )?)
            })
            .unwrap();
        assert_eq!((resume, staged), (None, 1));

        let delivered = deliver_listens_to(
            &server,
            &Destination {
                library: Id::from_bytes([0x36; 16]),
                ingest: &|_| panic!("a malformed listen is never sent"),
            },
            &*clock,
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();
        assert_eq!(delivered.quarantined.len(), 1);
        assert_eq!(delivered.quarantined[0].0, Some(listen));
    }

    fn insert_closed_outbox(
        tx: &rusqlite::Transaction<'_>,
        listen_id: Id,
        player_id: Id,
        continues: Option<Id>,
        quarantined_at: Option<i64>,
        now_ms: i64,
    ) -> rusqlite::Result<()> {
        tx.execute(
            "INSERT INTO observation_outbox (
               observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
               track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
               source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
               start_reason, continues_observation_uuid, start_position_ms, track_duration_ms,
               context_kind, shuffle, checkpoint_position_ms, checkpoint_at_ms,
               end_position_ms, end_reason, ended_at_ms,
               next_attempt_at_ms, queued_at_ms, quarantined_at_ms)
             VALUES (?1, zeroblob(16), zeroblob(16), ?2, zeroblob(16), zeroblob(16),
               'master', zeroblob(16), 1, ?5, 0, zeroblob(16), 'user_pick', ?3, 0, 1000,
               'manual', 0, 500, ?5, 500, 'shutdown', ?5, ?5, ?5, ?4)",
            (
                listen_id.as_bytes(),
                player_id.as_bytes(),
                continues.as_ref().map(Id::as_bytes),
                quarantined_at,
                now_ms,
            ),
        )?;
        Ok(())
    }

    fn session_resume(server: &ServerStore, player_id: Id) -> Option<Id> {
        server
            .read(|db| {
                let bytes: Option<[u8; 16]> = db.query_row(
                    "SELECT resume_observation_uuid FROM playback_session WHERE player_uuid = ?1",
                    [player_id.as_bytes()],
                    |row| row.get(0),
                )?;
                Ok(bytes.map(Id::from_bytes))
            })
            .unwrap()
    }

    #[test]
    fn delivery_quarantine_forgets_resume_and_queued_continuation() {
        const T0: i64 = 1_763_000_000_000;
        let clock = Arc::new(FixedClock::at(T0));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let player = Id::from_bytes([0x40; 16]);
        let colliding = Id::from_bytes([0x41; 16]);
        let follow_up = Id::from_bytes([0x42; 16]);
        server
            .transact(move |tx, _, _| {
                insert_closed_outbox(tx, colliding, player, None, None, T0)?;
                insert_closed_outbox(tx, follow_up, player, Some(colliding), None, T0)?;
                tx.execute(
                    "INSERT INTO playback_session (player_uuid, resume_observation_uuid,
                                                   updated_at_ms)
                     VALUES (?1, ?2, ?3)",
                    (player.as_bytes(), colliding.as_bytes(), T0),
                )?;
                Ok(())
            })
            .unwrap();

        let sent_continues = std::sync::Mutex::new(Vec::new());
        let done = deliver_listens_to(
            &server,
            &Destination {
                library: Id::from_bytes([0x43; 16]),
                ingest: &|record| {
                    let id = Id::from(record.observation_id);
                    if id == colliding {
                        return Err(Error::RejectedListen(
                            "that listen's ID is already another observation's".to_owned(),
                        ));
                    }
                    sent_continues
                        .lock()
                        .unwrap()
                        .push((id, record.continues_observation_id));
                    Ok(DeliveryOutcome::Stored)
                },
            },
            &*clock,
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();

        assert_eq!(done.delivered, vec![follow_up]);
        assert_eq!(done.quarantined.len(), 1);
        assert_eq!(done.quarantined[0].0, Some(colliding));
        assert_eq!(session_resume(&server, player), None);
        assert_eq!(*sent_continues.lock().unwrap(), vec![(follow_up, None)]);
    }

    #[test]
    fn delivery_conflict_forgets_resume_while_stored_and_duplicate_keep_it() {
        const T0: i64 = 1_763_000_000_000;
        let clock = Arc::new(FixedClock::at(T0));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let p_stored = Id::from_bytes([0x51; 16]);
        let p_dup = Id::from_bytes([0x52; 16]);
        let p_conflict = Id::from_bytes([0x53; 16]);
        let l_stored = Id::from_bytes([0x61; 16]);
        let l_dup = Id::from_bytes([0x62; 16]);
        let l_conflict = Id::from_bytes([0x63; 16]);
        let l_follow = Id::from_bytes([0x64; 16]);
        server
            .transact(move |tx, _, _| {
                insert_closed_outbox(tx, l_stored, p_stored, None, None, T0)?;
                insert_closed_outbox(tx, l_dup, p_dup, None, None, T0)?;
                insert_closed_outbox(tx, l_conflict, p_conflict, None, None, T0)?;
                insert_closed_outbox(tx, l_follow, p_conflict, Some(l_conflict), None, T0)?;
                for (player, listen) in [
                    (p_stored, l_stored),
                    (p_dup, l_dup),
                    (p_conflict, l_conflict),
                ] {
                    tx.execute(
                        "INSERT INTO playback_session (player_uuid, resume_observation_uuid,
                                                       updated_at_ms)
                         VALUES (?1, ?2, ?3)",
                        (player.as_bytes(), listen.as_bytes(), T0),
                    )?;
                }
                Ok(())
            })
            .unwrap();

        let follow_continues = std::sync::Mutex::new(None);
        let done = deliver_listens_to(
            &server,
            &Destination {
                library: Id::from_bytes([0x65; 16]),
                ingest: &|record| match Id::from(record.observation_id) {
                    id if id == l_stored => Ok(DeliveryOutcome::Stored),
                    id if id == l_dup => Ok(DeliveryOutcome::Duplicate),
                    id if id == l_conflict => Ok(DeliveryOutcome::Conflict),
                    id if id == l_follow => {
                        *follow_continues.lock().unwrap() = Some(record.continues_observation_id);
                        Ok(DeliveryOutcome::Stored)
                    }
                    other => panic!("unexpected listen {other}"),
                },
            },
            &*clock,
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();

        assert_eq!(done.conflicts, vec![l_conflict]);
        assert_eq!(session_resume(&server, p_stored), Some(l_stored));
        assert_eq!(session_resume(&server, p_dup), Some(l_dup));
        assert_eq!(session_resume(&server, p_conflict), None);
        assert_eq!(*follow_continues.lock().unwrap(), Some(None));
    }

    #[test]
    fn forget_unresumable_resumes_clears_quarantined_rows_without_library() {
        const T0: i64 = 1_763_000_000_000;
        let clock = Arc::new(FixedClock::at(T0));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let p_quarantined = Id::from_bytes([0x71; 16]);
        let p_healthy = Id::from_bytes([0x72; 16]);
        let l_quarantined = Id::from_bytes([0x73; 16]);
        let l_follow = Id::from_bytes([0x74; 16]);
        let l_healthy = Id::from_bytes([0x75; 16]);
        server
            .transact(move |tx, _, _| {
                insert_closed_outbox(tx, l_quarantined, p_quarantined, None, Some(T0), T0)?;
                insert_closed_outbox(
                    tx,
                    l_follow,
                    p_quarantined,
                    Some(l_quarantined),
                    None,
                    T0 + 1,
                )?;
                insert_closed_outbox(tx, l_healthy, p_healthy, None, None, T0 + 2)?;
                for (player, listen) in [(p_quarantined, l_quarantined), (p_healthy, l_healthy)] {
                    tx.execute(
                        "INSERT INTO playback_session (player_uuid, resume_observation_uuid,
                                                       updated_at_ms)
                         VALUES (?1, ?2, ?3)",
                        (player.as_bytes(), listen.as_bytes(), T0),
                    )?;
                }
                Ok(())
            })
            .unwrap();

        let forgotten = forget_unresumable_resumes(&server).unwrap();
        assert_eq!(forgotten, vec![l_quarantined]);
        assert_eq!(session_resume(&server, p_quarantined), None);
        assert_eq!(session_resume(&server, p_healthy), Some(l_healthy));
        let follow_continues: Option<Vec<u8>> = server
            .read(|db| {
                Ok(db.query_row(
                    "SELECT continues_observation_uuid FROM observation_outbox
                     WHERE observation_uuid = ?1",
                    [l_follow.as_bytes()],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(follow_continues, None);
    }

    #[test]
    fn delivery_defers_successor_while_predecessor_is_backed_off() {
        const T0: i64 = 1_763_000_000_000;
        let clock = Arc::new(FixedClock::at(T0));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let player = Id::from_bytes([0x80; 16]);
        let predecessor = Id::from_bytes([0x81; 16]);
        let successor = Id::from_bytes([0x82; 16]);
        server
            .transact(move |tx, _, _| {
                insert_closed_outbox(tx, predecessor, player, None, None, T0)?;
                insert_closed_outbox(tx, successor, player, Some(predecessor), None, T0)?;
                Ok(())
            })
            .unwrap();

        // Pass 1: predecessor fails transiently; successor must not overtake it.
        let pass1 = deliver_listens_to(
            &server,
            &Destination {
                library: Id::from_bytes([0x83; 16]),
                ingest: &|record| {
                    let id = Id::from(record.observation_id);
                    assert_eq!(id, predecessor, "successor overtook backed-off predecessor");
                    Err(Error::Playback("hub unreachable".to_owned()))
                },
            },
            &*clock,
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();
        assert!(pass1.delivered.is_empty());
        assert_eq!(pass1.failed.len(), 1);
        assert_eq!(pass1.next_due_ms, Some(T0 + 1000));

        // Pass 2 once backoff expires: predecessor is quarantined, releasing
        // successor in the same pass with `continues_observation_id == None`.
        let later_clock = FixedClock::at(T0 + 1000);
        let sent_continues = std::sync::Mutex::new(Vec::new());
        let pass2 = deliver_listens_to(
            &server,
            &Destination {
                library: Id::from_bytes([0x83; 16]),
                ingest: &|record| {
                    let id = Id::from(record.observation_id);
                    if id == predecessor {
                        return Err(Error::RejectedListen(
                            "that listen's ID is already another observation's".to_owned(),
                        ));
                    }
                    sent_continues
                        .lock()
                        .unwrap()
                        .push((id, record.continues_observation_id));
                    Ok(DeliveryOutcome::Stored)
                },
            },
            &later_clock,
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();
        assert_eq!(pass2.quarantined.len(), 1);
        assert_eq!(pass2.quarantined[0].0, Some(predecessor));
        assert_eq!(pass2.delivered, vec![successor]);
        assert_eq!(*sent_continues.lock().unwrap(), vec![(successor, None)]);
    }

    #[test]
    fn delivery_invokes_unresumable_before_deleting_conflict_even_if_pass_fails_later() {
        const T0: i64 = 1_763_000_000_000;
        let clock = Arc::new(FixedClock::at(T0));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let player = Id::from_bytes([0x90; 16]);
        let conflicted = Id::from_bytes([0x91; 16]);
        let later = Id::from_bytes([0x92; 16]);
        server
            .transact(move |tx, _, _| {
                insert_closed_outbox(tx, conflicted, player, None, None, T0)?;
                insert_closed_outbox(tx, later, player, None, None, T0)?;
                tx.execute(
                    "INSERT INTO playback_session (player_uuid, resume_observation_uuid,
                                                   updated_at_ms)
                     VALUES (?1, ?2, ?3)",
                    (player.as_bytes(), conflicted.as_bytes(), T0),
                )?;
                Ok(())
            })
            .unwrap();

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let invalidated = std::sync::Mutex::new(Vec::new());
        let row_present_during_callback = std::sync::atomic::AtomicBool::new(false);
        let failed = deliver_listens_with(
            &server,
            &Destination {
                library: Id::from_bytes([0x93; 16]),
                ingest: &|record| {
                    if Id::from(record.observation_id) == conflicted {
                        Ok(DeliveryOutcome::Conflict)
                    } else {
                        Ok(DeliveryOutcome::Stored)
                    }
                },
            },
            &*clock,
            &|| {
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                    Err(Error::Invalid("injected mid-pass failure"))
                } else {
                    Ok(())
                }
            },
            MAX_BACKOFF_MS,
            &|| false,
            &|id| {
                // Live-player invalidation must run while the conflicted row is
                // still durably staged, before the DB delete commits.
                let present: i64 = server
                    .read(|db| {
                        Ok(db.query_row(
                            "SELECT count(*) FROM observation_outbox WHERE observation_uuid = ?1",
                            [id.as_bytes()],
                            |row| row.get(0),
                        )?)
                    })
                    .unwrap();
                row_present_during_callback
                    .store(present == 1, std::sync::atomic::Ordering::SeqCst);
                invalidated.lock().unwrap().push(id);
            },
        );

        assert!(failed.is_err(), "second row should fail the pass");
        assert!(
            row_present_during_callback.load(std::sync::atomic::Ordering::SeqCst),
            "on_unresumable must run before the conflicted row is deleted"
        );
        assert_eq!(*invalidated.lock().unwrap(), vec![conflicted]);
        assert_eq!(session_resume(&server, player), None);
    }

    #[test]
    fn discard_outbox_listens_forgets_quarantined_resume_and_continuation() {
        const T0: i64 = 1_763_000_000_000;
        let clock = Arc::new(FixedClock::at(T0));
        let server =
            ServerStore::open_in_memory(clock.clone(), Arc::new(CountingEntropy::default()))
                .unwrap();
        let player = Id::from_bytes([0xa0; 16]);
        let quarantined = Id::from_bytes([0xa1; 16]);
        let follow_up = Id::from_bytes([0xa2; 16]);
        server
            .transact(move |tx, _, _| {
                insert_closed_outbox(tx, quarantined, player, None, Some(T0), T0)?;
                insert_closed_outbox(tx, follow_up, player, Some(quarantined), None, T0)?;
                tx.execute(
                    "INSERT INTO playback_session (player_uuid, resume_observation_uuid,
                                                   updated_at_ms)
                     VALUES (?1, ?2, ?3)",
                    (player.as_bytes(), quarantined.as_bytes(), T0),
                )?;
                Ok(())
            })
            .unwrap();

        let discarded =
            crate::discard_outbox_listens(&server, crate::OutboxSelection::Quarantined).unwrap();
        assert_eq!(discarded, vec![Some(quarantined)]);
        assert_eq!(session_resume(&server, player), None);
        let follow_continues: Option<Vec<u8>> = server
            .read(|db| {
                Ok(db.query_row(
                    "SELECT continues_observation_uuid FROM observation_outbox
                     WHERE observation_uuid = ?1",
                    [follow_up.as_bytes()],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(follow_continues, None);
    }
}
