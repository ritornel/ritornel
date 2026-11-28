//! Which player the system's media session shows and its keys control:
//! this server's own, or another one it follows. See "OS integration" in
//! docs/internals/playback.md.
//!
//! The server follows another player as a client of its own would: on a
//! session of its own it subscribes to that player's events, reads its
//! state and sends it the keys, so that a hub and a satellite reach it by
//! the routes they have for any client.
//!
//! Only a client on this machine makes it follow one. It asks to, with
//! `playback.setMediaTarget`, or it plays something there. What another
//! machine's client does on that player changes nothing here.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use ritornel_contract::methods::{
    EventsSubscribe, Method, PlaybackGet, PlaybackJump, PlaybackMove, PlaybackPlay, PlaybackResume,
    PlaybackSkip, QueueAdd,
};
use ritornel_contract::{
    ErrorCode, Event, Frame, Id, PlaybackGetParams, PlaybackState, PlaybackStatus, RpcError,
    TokenRole, Topic, TopicsParams,
};
use serde_json::Value;
use tokio::runtime::Handle;
use tracing::debug;

use super::{Core, lock};
use crate::session::{Caller, Session, SessionGrant};

/// How long a player that cannot be read waits to be asked again, where no
/// event says sooner that it is back.
const ASK_AGAIN: Duration = Duration::from_secs(10);

/// The player followed, if any.
#[derive(Debug, Default)]
pub(super) struct MediaTargets(Mutex<Option<Followed>>);

#[derive(Debug)]
struct Followed {
    player: Id,
    /// The server's own session, which it follows and controls the player
    /// on.
    session: Arc<Session>,
    /// The open client sessions that asked for it. While there is one, a
    /// player that has stopped or cannot be reached is followed too, as it
    /// may play again.
    asked_by: BTreeSet<u64>,
    heard: Heard,
    /// Counts the calls of a client here that have played on it: one that
    /// came while its state was read may have changed it.
    plays: u64,
}

/// What is known of the player followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heard {
    /// It has not been read yet, as a call that plays on it is followed
    /// before its state is.
    Unread,
    /// It can be reached, and does this.
    Reachable(PlaybackStatus),
    Unreachable,
}

impl Followed {
    /// Whether nothing holds it any more: it has stopped or cannot be
    /// reached, and who asked for it has gone. What it plays after that is
    /// someone else's doing.
    fn is_over(&self) -> bool {
        self.asked_by.is_empty()
            && matches!(
                self.heard,
                Heard::Reachable(PlaybackStatus::Stopped) | Heard::Unreachable
            )
    }
}

/// Which player a call plays on, if it is one that plays: `None` inside for
/// the server's own.
pub(super) fn plays_on(method: &str, params: Option<&Value>) -> Option<Option<Id>> {
    let param = |name: &str| params.and_then(|params| params.get(name));
    let player = match method {
        PlaybackPlay::NAME | PlaybackResume::NAME | PlaybackSkip::NAME | PlaybackJump::NAME => {
            "player"
        }
        QueueAdd::NAME if param("playIfEmpty") == Some(&Value::Bool(true)) => "player",
        PlaybackMove::NAME => "to",
        _ => return None,
    };
    Some(param(player).and_then(|id| serde_json::from_value(id.clone()).ok()))
}

impl Core {
    /// A client's call played on `player`: the keys go there, if the client
    /// is on this machine.
    pub(super) fn media_follows_play(&self, session: &Session, player: Option<Id>) {
        if !self.is_local_client(session) {
            return;
        }
        match player.filter(|player| *player != self.server_id) {
            Some(player) => {
                if let Err(error) = self.follow(player, None) {
                    debug!(%player, %error, "the media keys could not follow a player");
                }
            }
            // A call that left it paused has not played here.
            None if self.playing() => self.unfollow(),
            None => {}
        }
    }

    /// This server's own player has begun to play: the keys are its own.
    /// Called with the player held, as its new state is about to be shown.
    pub(super) fn media_plays_here(&self) {
        self.unfollow();
    }

    /// A session closed. The player it asked for is followed on until it
    /// stops or cannot be reached.
    pub(super) fn media_asker_closed(&self, session: &Session) {
        let mut target = lock(&self.media_target.0);
        let Some(followed) = &mut *target else { return };
        if followed.asked_by.remove(&session.id()) && followed.is_over() {
            let over = self.let_go(&mut target);
            drop(target);
            self.close_followed(over);
        }
    }

    /// `player` is no longer linked to this hub, so it is followed no more,
    /// whoever asked for it. Linked again, it is asked for again.
    pub(super) fn media_player_unlinked(&self, player: Id) {
        let mut target = lock(&self.media_target.0);
        if target
            .as_ref()
            .is_some_and(|followed| followed.player == player)
        {
            let over = self.let_go(&mut target);
            drop(target);
            self.close_followed(over);
        }
    }

    /// This server is no longer linked to its hub, through which it reaches
    /// every other player.
    pub(super) fn media_left_hub(&self) {
        self.unfollow();
    }

    /// The player followed, and the session it is controlled on.
    pub(super) fn media_followed(&self) -> Option<(Id, Arc<Session>)> {
        lock(&self.media_target.0)
            .as_ref()
            .map(|followed| (followed.player, Arc::clone(&followed.session)))
    }

    /// Follows `player`, for the session `asker` if one asked. Says whether
    /// it does: a server with no media session has no need to.
    pub(super) fn follow(&self, player: Id, asker: Option<&Session>) -> Result<bool, RpcError> {
        let Some(media) = self.media_session.get() else {
            return Ok(false);
        };
        let mut target = lock(&self.media_target.0);
        // One that closed meanwhile has been forgotten already, or will be
        // once this lets the target go.
        let asker = asker
            .filter(|asker| !asker.is_closed())
            .map(|asker| asker.id());
        if let Some(followed) = &mut *target
            && followed.player == player
        {
            followed.asked_by.extend(asker);
            followed.plays += u64::from(asker.is_none());
            return Ok(true);
        }
        let caller = Caller {
            client: None,
            grant: SessionGrant::for_role(TokenRole::Guest),
        };
        let session = self
            .open(&mut lock(&self.sessions), caller, None)
            .ok_or_else(|| {
                RpcError::new(
                    ErrorCode::Unavailable,
                    "this server has as many sessions open as it takes",
                )
            })?;
        session.greet();
        let started = media.follow(player, &session);
        // What was shown stays until the player has been read.
        let before = started.is_ok().then(|| {
            target.replace(Followed {
                player,
                session: Arc::clone(&session),
                asked_by: asker.into_iter().collect(),
                heard: Heard::Unread,
                plays: 0,
            })
        });
        drop(target);
        if let Err(error) = started {
            self.close_session(&session);
            return Err(RpcError::new(ErrorCode::Unavailable, error.to_string()));
        }
        debug!(%player, "the media keys follow a player");
        self.close_followed(before.flatten());
        Ok(true)
    }

    /// Follows no other player.
    pub(super) fn unfollow(&self) {
        let over = self.let_go(&mut lock(&self.media_target.0));
        self.close_followed(over);
    }

    /// Takes what is followed away, and shows this server's own player. The
    /// session is for [`close_followed`](Self::close_followed) once the
    /// target is let go.
    fn let_go(&self, target: &mut Option<Followed>) -> Option<Followed> {
        let over = target.take()?;
        debug!(player = %over.player, "the media keys are this server's own");
        if let Some(media) = self.media_session.get() {
            media.show_own();
        }
        Some(over)
    }

    fn close_followed(&self, over: Option<Followed>) {
        if let Some(over) = over {
            self.close_session(&over.session);
        }
    }

    /// How many calls have played on the player followed on `session`.
    fn media_plays(&self, session: &Session) -> u64 {
        lock(&self.media_target.0)
            .as_ref()
            .filter(|followed| followed.session.id() == session.id())
            .map_or(0, |followed| followed.plays)
    }

    /// Takes what the player followed on `session` says, or that it cannot
    /// be reached, as it was when `plays` calls had played on it. Says
    /// whether to read it again: one has since, and it seemed to be over.
    fn media_heard(&self, session: &Session, state: Option<PlaybackState>, plays: u64) -> bool {
        let mut target = lock(&self.media_target.0);
        let Some(followed) = &mut *target else {
            return false;
        };
        if followed.session.id() != session.id() {
            return false;
        }
        followed.heard = state
            .as_ref()
            .map_or(Heard::Unreachable, |state| Heard::Reachable(state.status));
        if followed.is_over() {
            if followed.plays != plays {
                followed.heard = Heard::Unread;
                return true;
            }
            let over = self.let_go(&mut target);
            drop(target);
            self.close_followed(over);
            return false;
        }
        if let Some(media) = self.media_session.get() {
            media.show_followed(state);
        }
        false
    }

    /// Whether `player` can be reached now.
    fn is_reachable(&self, player: Id) -> bool {
        self.players_list().is_ok_and(|list| {
            list.players
                .iter()
                .any(|row| row.player_id == player && row.reachable)
        })
    }

    /// Makes a call of the server's own, by the path a client's takes.
    pub(super) fn ask<M: Method>(
        &self,
        session: &Session,
        params: &M::Params,
    ) -> Result<M::Result, RpcError> {
        let internal =
            |error: serde_json::Error| RpcError::new(ErrorCode::Internal, error.to_string());
        let params = serde_json::to_value(params).map_err(internal)?;
        let answer = self.call(session, M::NAME, Some(params))?;
        serde_json::from_value(answer).map_err(internal)
    }
}

/// Follows `player` on `session` until the session closes, as it does once
/// another player is followed and when the server stops.
pub(crate) fn run(core: &Weak<Core>, session: &Arc<Session>, player: Id, runtime: &Handle) {
    let mut following = Following {
        session,
        player,
        revision: None,
    };
    match core.upgrade() {
        Some(core) => following.begin(&core),
        None => return,
    }
    loop {
        let unread = following.revision.is_none();
        let next = runtime.block_on(async {
            if unread {
                tokio::time::timeout(ASK_AGAIN, session.next()).await.ok()
            } else {
                Some(session.next().await)
            }
        });
        let Some(core) = core.upgrade() else { return };
        match next {
            None => following.look(&core),
            Some(Some(frame)) => following.take(&core, frame),
            Some(None) => return,
        }
    }
}

struct Following<'a> {
    session: &'a Arc<Session>,
    player: Id,
    /// The revision of the state last shown: `None` while there is none.
    revision: Option<u64>,
}

impl Following<'_> {
    /// Subscribes before reading, so that no change falls between.
    fn begin(&mut self, core: &Core) {
        for (player, topic) in [(Some(self.player), Topic::Playback), (None, Topic::Players)] {
            let topics = vec![topic];
            if let Err(error) =
                core.ask::<EventsSubscribe>(self.session, &TopicsParams { player, topics })
            {
                debug!(%error, "a player's events could not be followed");
            }
        }
        self.read(core);
    }

    fn take(&mut self, core: &Core, frame: Frame) {
        let Frame::Notification(note) = frame else {
            return;
        };
        match note.params.map(serde_json::from_value) {
            Some(Ok(Event::Playback(event))) if event.player == Some(self.player) => {
                // An older one was sent before the state was read, or by a
                // player that has started again: it is asked which. A stop
                // may have been overtaken by a call that plays, so it is
                // asked too before anything ends.
                if event.state.status == PlaybackStatus::Stopped
                    || self
                        .revision
                        .is_some_and(|held| event.state.revision < held)
                {
                    self.read(core);
                } else {
                    // It plays or is paused, which ends nothing.
                    self.show(core, Some(event.state), 0);
                }
            }
            Some(Ok(Event::Players)) => self.look(core),
            _ => {}
        }
    }

    /// Looks whether the player can be reached, and reads it once it can.
    /// Whether it can is asked first, as that alone does not keep a hub's
    /// machine awake.
    fn look(&mut self, core: &Core) {
        let plays = core.media_plays(self.session);
        match (core.is_reachable(self.player), self.revision) {
            (false, _) => {
                if self.show(core, None, plays) {
                    self.read(core);
                }
            }
            (true, None) => self.read(core),
            (true, Some(_)) => {}
        }
    }

    fn read(&mut self, core: &Core) {
        let params = PlaybackGetParams {
            player: Some(self.player),
        };
        loop {
            let plays = core.media_plays(self.session);
            let state = core
                .ask::<PlaybackGet>(self.session, &params)
                .inspect_err(|error| debug!(%error, "a player followed could not be read"))
                .ok();
            if !self.show(core, state, plays) {
                return;
            }
        }
    }

    /// Says whether it is to be read again ([`Core::media_heard`]).
    fn show(&mut self, core: &Core, state: Option<PlaybackState>, plays: u64) -> bool {
        self.revision = state.as_ref().map(|state| state.revision);
        core.media_heard(self.session, state, plays)
    }
}

#[cfg(test)]
mod tests;
