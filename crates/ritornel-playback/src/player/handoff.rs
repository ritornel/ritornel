//! The player's three durable steps of a move.

use super::*;
use crate::Fingerprint;
use crate::move_store::{forget_take, taken};
use crate::queue::{GAP, QueueWrite};
use crate::store::record_command;
use ritornel_contract::{
    ContextKind as Kind, HandoffEntry, HandoffResult, HandoffSnapshot, LinkHandoffParams,
    PlayContext, PlaybackMoveParams, Repeat as WireRepeat,
};
use ritornel_store::step_command;

fn step(movement: PlaybackMoveParams, n: i64, name: &str) -> Result<Command, Error> {
    Ok(Command {
        id: step_command(movement.command_id.into(), n),
        fingerprint: Fingerprint::of(name, &serde_json::to_vec(&movement)?),
    })
}

fn receipt_request(
    command: Command,
    method: &'static str,
    result: &HandoffResult,
) -> Result<Request, Error> {
    let answer = serde_json::to_string(result)?;
    Ok(Request {
        command,
        method,
        answer: Box::new(move |_| answer),
    })
}

impl Player {
    /// Runs an authenticated handoff step, including a receipt-only load
    /// check, adding what it says to `events`. Should it fail, what it said
    /// is left for [`settle`](Self::settle).
    pub fn handoff(
        &mut self,
        params: LinkHandoffParams,
        server: &ServerStore,
        events: &mut Vec<PlayerEvent>,
    ) -> Result<HandoffResult, Error> {
        self.sync(server);
        let result = match params {
            LinkHandoffParams::Take { movement } => {
                let command = step(movement, 1, "link.handoff.take")?;
                if server.stored_result(command)?.is_some() {
                    match taken(server, self.setup.player_id, command)? {
                        Some(HandoffResult::Taken { mut snapshot })
                            if self.still_taken(&snapshot) =>
                        {
                            // A staged resume pointer cleared by delivery after
                            // the initial take must not be handed to a destination
                            // on replay.
                            if snapshot.observation_id.is_some()
                                && snapshot.observation_id.map(Id::from)
                                    != self.open_listen().or(self.resume_listen)
                            {
                                snapshot.observation_id = None;
                            }
                            HandoffResult::Taken { snapshot }
                        }
                        _ => return Err(Error::Invalid("the source changed after it was taken")),
                    }
                } else {
                    self.take(movement, command, server)?
                }
            }
            LinkHandoffParams::Load {
                movement,
                handoff_id: attempt,
                snapshot,
            } => {
                let command = step(movement, 2, "link.handoff.load")?;
                if let Some(saved) = server.stored_result(command)? {
                    serde_json::from_str(&saved)?
                } else {
                    // Serialize the probe and the load under the player lock. A
                    // load arriving after its probe must never replace the queue.
                    let probe = Command {
                        id: attempt.into(),
                        fingerprint: Fingerprint::of(
                            "link.handoff.probe",
                            &serde_json::to_vec(&movement)?,
                        ),
                    };
                    if server.stored_result(probe)?.is_some() {
                        HandoffResult::NotLoaded
                    } else if let Some(snapshot) = snapshot {
                        self.load(movement, command, snapshot, server)?;
                        HandoffResult::Loaded
                    } else {
                        record_command(
                            server,
                            self.setup.player_id,
                            probe,
                            "link.handoff.probe",
                            serde_json::to_string(&HandoffResult::NotLoaded)?,
                            None,
                        )?;
                        HandoffResult::NotLoaded
                    }
                }
            }
            LinkHandoffParams::Release { movement } => {
                let take = step(movement, 1, "link.handoff.take")?;
                let command = step(movement, 3, "link.handoff.release")?;
                if server.stored_result(command)?.is_none() {
                    if server.stored_result(take)?.is_none() {
                        return Err(Error::Invalid("this player never took the source"));
                    }
                    let request =
                        receipt_request(command, "link.handoff.release", &HandoffResult::Released)?;
                    // Once more, so that the take is judged on the last the
                    // output said before its track is let go.
                    self.sync(server);
                    let held = matches!(
                        taken(server, self.setup.player_id, take)?,
                        Some(HandoffResult::Taken { snapshot }) if self.still_taken(&snapshot)
                    );
                    if held {
                        self.recorder.handoff_end = self.taken_at.take();
                        self.empty_queue(request, None, server, EndReason::Stopped)?;
                    } else {
                        self.record_receipt(server, request)?;
                    }
                }
                forget_take(server, self.setup.player_id, take)?;
                HandoffResult::Released
            }
        };
        events.append(&mut self.events);
        Ok(result)
    }

    fn still_taken(&self, s: &HandoffSnapshot) -> bool {
        self.status() == Status::Paused
            && !self.went_on
            && u64::try_from(self.queue_revision).ok() == Some(s.queue_revision)
            && self
                .entry()
                .is_some_and(|e| e.entry_id == Id::from(s.entry_id))
    }

    fn take(
        &mut self,
        m: PlaybackMoveParams,
        command: Command,
        server: &ServerStore,
    ) -> Result<HandoffResult, Error> {
        if self.phase.active().is_some_and(|a| a.ran_out.is_some())
            || self.status() == Status::Stopped
            || self.entry().is_none_or(|e| e.entry_id != m.entry_id.into())
        {
            return Err(Error::Invalid(
                "that entry is no longer active at the source",
            ));
        }
        // Even the two IDs alone take 72 bytes. Bound the allocation before
        // encoding the full load to check its actual wire size.
        if self.queue.len() > (1 << 20) / 72 {
            return Err(Error::Invalid(
                "the queue exceeds the handoff message limit",
            ));
        }
        let entries = self
            .queue
            .iter()
            .map(|e| HandoffEntry {
                entry_id: e.entry_id.into(),
                track_id: e.appearance.into(),
                shuffle_position: e.shuffle_position,
                context: PlayContext::of(
                    match e.context_kind {
                        ContextKind::Manual => Kind::Manual,
                        ContextKind::Album => Kind::Album,
                        ContextKind::Artist => Kind::Artist,
                        ContextKind::Playlist => Kind::Playlist,
                        ContextKind::Query => Kind::Query,
                        ContextKind::Agent => Kind::Agent,
                    },
                    e.context_uuid,
                ),
            })
            .collect();
        let mut snapshot = HandoffSnapshot {
            entries,
            entry_id: m.entry_id,
            position_ms: self.position().unsigned_abs(),
            playing: self.status() != Status::Paused,
            shuffle: self.queue.shuffled(),
            repeat: match self.repeat {
                Repeat::Off => WireRepeat::Off,
                Repeat::One => WireRepeat::One,
                Repeat::All => WireRepeat::All,
            },
            observation_id: self.open_listen().or(self.resume_listen).map(Into::into),
            listener_id: self.listener.map(Into::into),
            queue_revision: self.queue_revision.unsigned_abs(),
        };
        // Leave room for the load envelope, IDs, and the final position.
        if serde_json::to_vec(&snapshot)?.len() > (1 << 20) - 1024 {
            return Err(Error::Invalid(
                "the queue exceeds the handoff message limit",
            ));
        }
        self.pause_output(server, Some(m.entry_id.into()))?;
        snapshot.position_ms = self.position().unsigned_abs();
        snapshot.observation_id = self.open_listen().or(self.resume_listen).map(Into::into);
        let result = HandoffResult::Taken { snapshot };
        self.record_receipt(
            server,
            receipt_request(command, "link.handoff.take", &result)?,
        )?;
        self.taken_at = self.open_listen().map(|id| {
            (
                id,
                (self.setup.clock.now_ms(), self.setup.timekeeper.mono_ms()),
            )
        });
        Ok(result)
    }

    fn load(
        &mut self,
        m: PlaybackMoveParams,
        command: Command,
        s: HandoffSnapshot,
        server: &ServerStore,
    ) -> Result<(), Error> {
        use std::collections::HashSet;
        let position =
            i64::try_from(s.position_ms).map_err(|_| Error::Invalid("invalid handoff position"))?;
        let mut ids = HashSet::new();
        let mut positions = HashSet::new();
        if s.entry_id != m.entry_id
            || s.entries.iter().any(|e| {
                !ids.insert(e.entry_id)
                    || e.shuffle_position.is_some() != s.shuffle
                    || e.shuffle_position.is_some_and(|p| !positions.insert(p))
            })
            || !ids.contains(&s.entry_id)
        {
            return Err(Error::Invalid("invalid handoff queue or current entry"));
        }
        let repeat = match s.repeat {
            WireRepeat::Off => Repeat::Off,
            WireRepeat::All => Repeat::All,
            WireRepeat::One => Repeat::One,
        };
        let mut current = None;
        let first_row = server.reserve_entry_rows(s.entries.len())?;
        let entries = s
            .entries
            .into_iter()
            .zip(1_i64..)
            .map(|(e, nth)| {
                let row = first_row
                    .checked_add(nth - 1)
                    .ok_or(Error::Invalid("queue entry row IDs exhausted"))?;
                if e.entry_id == s.entry_id {
                    current = Some(row);
                }
                Ok(Entry {
                    row,
                    entry_id: e.entry_id.into(),
                    appearance: e.track_id.into(),
                    position: nth * GAP,
                    shuffle_position: e.shuffle_position,
                    context_uuid: e.context.reference(),
                    context_kind: match e.context.kind() {
                        Kind::Manual => ContextKind::Manual,
                        Kind::Album => ContextKind::Album,
                        Kind::Artist => ContextKind::Artist,
                        Kind::Playlist => ContextKind::Playlist,
                        Kind::Query => ContextKind::Query,
                        Kind::Agent => ContextKind::Agent,
                    },
                    added_by: None,
                    failed_reason: None,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        self.leave(server, EndReason::Replaced);
        let change = Change {
            command: None,
            expected: None,
            listener: s.listener_id.map(Into::into),
            repeat: Some(repeat),
            volume: None,
            bump: true,
            place: (current, position, s.observation_id.map(Into::into)),
            queue: QueueWrite {
                clear: true,
                insert: entries,
                shuffle: Some(s.shuffle),
                ..Default::default()
            },
        };
        let request = receipt_request(command, "link.handoff.load", &HandoffResult::Loaded)?;
        self.commit(server, Some(request), change, Some(s.entry_id.into()))?;
        self.listener = s
            .listener_id
            .or(self.listener.map(Into::into))
            .map(Into::into);
        self.repeat = repeat;
        self.resume_listen = s.observation_id.map(Into::into);
        self.display = None;
        self.fetched.clear();
        self.begin_run();
        let mode = if s.playing {
            IdleMode::Buffering(StartReason::Resume, Wait::Handoff)
        } else {
            IdleMode::Paused(Some((StartReason::Resume, Wait::Handoff)))
        };
        self.unload_phase(position, mode);
        self.queue_changed();
        self.changed();
        Ok(())
    }
}
