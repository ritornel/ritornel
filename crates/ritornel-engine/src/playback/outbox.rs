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

use crate::playback::listen::Ranges;
use crate::playback::store::Staged;
use crate::{Clock, Error, LibraryStore, ServerStore};
use ritornel_history::history_store::{Ingested, LISTEN_RECORD_VERSION, ListenRecord};

pub use ritornel_history::history_store::SendStamps;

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
    /// Deliveries that failed transiently, each with why, to be tried again.
    pub failed: Vec<(crate::Id, String)>,
    /// Deliveries permanently rejected by the hub and quarantined until
    /// retried or discarded by an operator (`None` when the row's `listen_uuid`
    /// itself is malformed on disk).
    pub quarantined: Vec<(Option<crate::Id>, String)>,
    /// When the next delivery that is not due yet is due.
    pub next_due_ms: Option<i64>,
}

/// Whether `error` is a permanent rejection that retrying will never fix.
fn is_permanent(error: &Error) -> bool {
    matches!(
        error,
        Error::BadListen(_) | Error::RejectedListen(_) | Error::Corrupt(_)
    )
}

/// The record a staged listen is sent as.
pub(crate) fn record(
    staged: &Staged,
    actor: Option<crate::Id>,
    handoff_mono_ms: Option<i64>,
) -> Result<ListenRecord, Error> {
    let ended = staged
        .ended
        .as_ref()
        .ok_or(Error::Corrupt("a listen to deliver that is still open"))?;
    let started = &staged.started;
    Ok(ListenRecord {
        v: LISTEN_RECORD_VERSION,
        listen_id: started.listen_id,
        listener: started.listener,
        actor_session: actor,
        played_on_server: started.played_on_server,
        // A server's own player is the server: left out, as it was before
        // there were others, so a listen sent again is the same record.
        player: Some(started.player).filter(|player| *player != started.played_on_server),
        appearance: started.appearance,
        asset: started.asset,
        copy_kind: started.copy_kind.as_str().to_owned(),
        device_kind: started.device_kind,
        via: started.via,
        source_item: started.source_item,
        source_revision: started.source_revision,
        started_at_ms: started.started_at_ms,
        zone: started.zone.clone(),
        started_mono_ms: started.started_mono_ms,
        boot: started.boot,
        start_reason: started.start_reason.as_str().to_owned(),
        continues: started.continues,
        start_position_ms: started.start_position_ms,
        track_duration_ms: started.track_duration_ms,
        ms_played: staged.heard.ms_played,
        heard_ranges: Ranges::parse(&staged.heard.ranges_json),
        heard_ranges_approximate: staged.heard.ranges_approximate,
        max_position_ms: staged.heard.max_position_ms,
        seek_count: staged.heard.seek_count,
        pause_count: staged.heard.pause_count,
        end_position_ms: ended.end_position_ms,
        end_reason: ended.end_reason.as_str().to_owned(),
        ended_at_ms: ended.ended_at_ms,
        ended_mono_ms: ended.ended_mono_ms,
        handoff_mono_ms,
        context_kind: started.context_kind.as_str().to_owned(),
        context_ref: started.context_ref,
        shuffle: started.shuffle,
        output_name: None,
        platform: None,
    })
}

/// The record a staged listen is sent as, with what `server` keeps of it
/// elsewhere.
fn record_of(server: &ServerStore, staged: &Staged) -> Result<ListenRecord, Error> {
    let actor = match staged.started.actor_session {
        Some(row) => server.session_public_id(row)?,
        None => None,
    };
    let pause = if staged
        .ended
        .as_ref()
        .is_some_and(|end| end.end_reason == ritornel_domain::history::EndReason::Shutdown)
    {
        server.handoff_pause(staged.started.listen_id)?
    } else {
        None
    };
    record(staged, actor, pause)
}

/// Forgets each listen a resume would continue that `library` already holds
/// as another record, and returns those. A `server.db` put back from a
/// backup can have a listen open that ended and was delivered before
/// `library.db` was copied: closed as a crash, it is another record of that
/// listen, and what is played next is a play of its own rather than more of
/// the one that ended.
///
/// For a server's start, once crashed listens are closed and before any
/// player is restored. A listen delivered is no longer staged, so it is
/// asked before any is delivered.
pub fn forget_superseded_resumes(
    server: &ServerStore,
    library: &LibraryStore,
) -> Result<Vec<crate::Id>, Error> {
    let mut forgotten = Vec::new();
    for staged in server.staged_resumes()? {
        if library
            .history()
            .holds_another_record(&record_of(server, &staged)?)?
        {
            server.forget_resume(staged.started.listen_id)?;
            forgotten.push(staged.started.listen_id);
        }
    }
    Ok(forgotten)
}

/// Delivers the listens whose turn has come to the library, and removes
/// each from `server.db` once the library has it. `stamps` stamps each send
/// afresh. A delivery that fails is tried again later, waiting twice as
/// long each time up to five minutes.
///
/// `after_ingest` is for the crash test alone: it runs between the
/// library's commit and the removal here, where a crash leaves a listen the
/// hub has and this server still holds. An error from it stops the pass
/// there.
pub fn deliver_listens(
    server: &ServerStore,
    library: &LibraryStore,
    clock: &dyn Clock,
    stamps: &dyn Fn() -> SendStamps,
    after_ingest: &dyn Fn() -> Result<(), Error>,
) -> Result<Delivered, Error> {
    deliver_listens_to(
        server,
        &Destination {
            library: library.library_id(),
            ingest: &|record, stamps| library.history().ingest_listen(record, stamps, None),
        },
        clock,
        stamps,
        after_ingest,
        MAX_BACKOFF_MS,
        &|| false,
    )
}

/// What takes a listen in: the library's ingest, here or at the hub.
pub type Ingest<'a> = &'a dyn Fn(&ListenRecord, SendStamps) -> Result<Ingested, Error>;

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

/// Delivers listens as [`deliver_listens`] does, to wherever `to` takes
/// them, waiting at most `max_backoff_ms` before a failed one is
/// tried again.
///
/// `stop` is asked before each listen is sent, and after one fails. Once
/// it says to stop, the pass ends there: the listens it has not sent, and
/// one whose sending the stop cut short, are left as they were, staged and
/// due, for the next run, and no next pass is asked for in this one.
pub fn deliver_listens_to(
    server: &ServerStore,
    to: &Destination<'_>,
    clock: &dyn Clock,
    stamps: &dyn Fn() -> SendStamps,
    after_ingest: &dyn Fn() -> Result<(), Error>,
    max_backoff_ms: i64,
    stop: &dyn Fn() -> bool,
) -> Result<Delivered, Error> {
    let now = clock.now_ms();
    let (due, mut next_due_ms) = server.due_deliveries(to.library, now, PER_PASS)?;
    // A full pass may have left more that are due already: the next pass
    // is due at once.
    if due.len() >= PER_PASS as usize {
        next_due_ms = Some(now);
    }
    let mut done = Delivered::default();
    for delivery in due {
        if stop() {
            next_due_ms = None;
            break;
        }
        let Some(listen_id) = delivery.listen_id else {
            let reason = Error::Corrupt("corrupt listen_uuid in observation_outbox").to_string();
            server.delivery_quarantined(delivery.row, reason.clone())?;
            done.quarantined.push((None, reason));
            continue;
        };
        let sent = match server.staged_listen(listen_id) {
            Ok(Some(staged)) => {
                record_of(server, &staged).and_then(|record| (to.ingest)(&record, stamps()))
            }
            Ok(None) => Err(Error::Corrupt(
                "an outbox row for a listen that is not staged",
            )),
            Err(error) if is_permanent(&error) => Err(error),
            Err(error) => return Err(error),
        };
        match sent {
            Ok(ingested) => {
                after_ingest()?;
                server.delivered(listen_id)?;
                if ingested == Ingested::Duplicate {
                    done.duplicates += 1;
                }
                done.delivered.push(listen_id);
            }
            // Cut short by the stop, it may have reached the hub or not:
            // the next run sends it again, and the hub takes it once.
            Err(_) if stop() => {
                next_due_ms = None;
                break;
            }
            Err(error) if is_permanent(&error) => {
                let reason = error.to_string();
                server.delivery_quarantined(delivery.row, reason.clone())?;
                done.quarantined.push((Some(listen_id), reason));
            }
            Err(error) => {
                let wait = (1000_i64 << delivery.attempts.clamp(0, 20)).min(max_backoff_ms);
                let at = now.saturating_add(wait);
                server.delivery_failed(delivery.row, error.to_string(), at)?;
                next_due_ms = Some(next_due_ms.map_or(at, |next| next.min(at)));
                done.failed.push((listen_id, error.to_string()));
            }
        }
    }
    done.next_due_ms = next_due_ms;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::Id;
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
                       listen_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                       appearance_uuid, asset_uuid, copy_kind, source_item_uuid,
                       source_revision_no, started_at_ms, started_mono_ms, boot_uuid,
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
                       listen_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                       appearance_uuid, asset_uuid, copy_kind, source_item_uuid,
                       source_revision_no, started_at_ms, started_mono_ms, boot_uuid,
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
                ingest: &|record, _| {
                    assert_eq!(record.listen_id, good_id);
                    Ok(Ingested::Stored(1))
                },
            },
            &*clock,
            &|| SendStamps {
                sent_at_ms: T0,
                sent_mono_ms: 0,
                sent_boot: Id::from_bytes([0; 16]),
            },
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();

        assert_eq!(delivered.delivered, vec![good_id]);
        assert_eq!(delivered.quarantined.len(), 1);
        assert_eq!(delivered.quarantined[0].0, Some(bad_id));
        assert!(delivered.failed.is_empty());

        let depths = server.outbox_depths(T0).unwrap();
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
                // Row 1: 15-byte listen_uuid written past CHECK constraints.
                tx.execute_batch("PRAGMA ignore_check_constraints = ON")?;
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
                       zeroblob(16), 'master', zeroblob(16), 1, ?2, 0, zeroblob(16),
                       'user_pick', 0, 1000, 'manual', 0, 1000, ?2,
                       1000, 'finished', ?2, ?2, ?2)",
                    (&[0x11_u8; 15][..], T0),
                )?;
                tx.execute_batch("PRAGMA ignore_check_constraints = OFF")?;
                // Row 2: valid closed listen queued right after the malformed UUID row.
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
                ingest: &|record, _| {
                    assert_eq!(record.listen_id, good_id);
                    Ok(Ingested::Stored(1))
                },
            },
            &*clock,
            &|| SendStamps {
                sent_at_ms: T0,
                sent_mono_ms: 0,
                sent_boot: Id::from_bytes([0; 16]),
            },
            &|| Ok(()),
            MAX_BACKOFF_MS,
            &|| false,
        )
        .unwrap();

        assert_eq!(delivered.delivered, vec![good_id]);
        assert_eq!(delivered.quarantined.len(), 1);
        assert_eq!(delivered.quarantined[0].0, None);
        assert!(delivered.failed.is_empty());

        let depths = server.outbox_depths(T0).unwrap();
        assert_eq!(depths.pending, 0);
        assert_eq!(depths.quarantined, 1);
    }
}
