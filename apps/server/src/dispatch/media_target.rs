//! Which player the system's media session shows and its keys control:
//! this server's own, or another one it follows. See "OS integration" in
//! docs/internals/playback.md.
//!
//! The server follows another player through an internal async subscription
//! rather than a synthetic client session: on a hub it subscribes directly to
//! server playback and player-list events; on a satellite it subscribes over a
//! hub event stream before its initial read and reuses that subscribed hub
//! connection for reads and commands.
//!
//! Only a client on this machine makes it follow one. It asks to, with
//! `playback.setMediaTarget`, or it plays something there. What another
//! machine's client does on that player changes nothing here.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use ritornel_client::{Client, EventReceiver};
use ritornel_contract::methods::{
    Method, PlaybackGet, PlaybackJump, PlaybackMove, PlaybackPlay, PlaybackResume, PlaybackSkip,
    PlayersListCall, QueueEdit,
};
use ritornel_contract::{
    ErrorCode, Event, Id, NoParams, PlaybackGetParams, PlaybackState, PlaybackStatus, PlayerId,
    RpcError, TokenRole,
};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinSet;
use tracing::debug;

use super::{Core, lock};
use crate::session::{Caller, Session, SessionGrant};

/// How long a player that cannot be read waits to be asked again, where no
/// event says sooner that it is back.
const ASK_AGAIN: Duration = Duration::from_secs(10);

/// The player followed, if any, and its async follower task(s).
#[derive(Debug, Default)]
pub(super) struct MediaTargets(Mutex<MediaTargetState>);

#[derive(Debug, Default)]
struct MediaTargetState {
    next_id: u64,
    followed: Option<Followed>,
    tasks: JoinSet<()>,
}

#[derive(Debug)]
struct Followed {
    id: u64,
    player: Id,
    /// Dropped when this target ends so its follower task exits immediately.
    _stop: oneshot::Sender<()>,
    /// On a satellite, the subscribed hub connection reused for reads and keys.
    hub: Option<Arc<Client>>,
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
            "playerId"
        }
        QueueEdit::NAME
            if param("type") == Some(&json!("add"))
                && param("playIfEmpty") == Some(&Value::Bool(true)) =>
        {
            "playerId"
        }
        PlaybackMove::NAME => "toPlayerId",
        _ => return None,
    };
    Some(
        param(player)
            .and_then(|id| serde_json::from_value::<PlayerId>(id.clone()).ok())
            .map(Id::from),
    )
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

    /// A session closed. The player it asked for is followed on until it
    /// stops or cannot be reached.
    pub(super) fn media_asker_closed(&self, session: &Session) {
        let mut state = lock(&self.media_target.0);
        if let Some(followed) = &mut state.followed
            && followed.asked_by.remove(&session.id())
            && followed.is_over()
        {
            self.let_go(&mut state);
        }
    }

    /// `player` is no longer linked to this hub, so it is followed no more,
    /// whoever asked for it. Linked again, it is asked for again.
    pub(super) fn media_player_unlinked(&self, player: Id) {
        let mut state = lock(&self.media_target.0);
        if state.followed.as_ref().is_some_and(|f| f.player == player) {
            self.let_go(&mut state);
        }
    }

    /// Target for a media key: `None` once shutdown begins so a queued remote
    /// key cannot divert to this server's own player after `unfollow()`.
    pub(super) fn media_key_target(&self) -> Option<Option<Id>> {
        let state = lock(&self.media_target.0);
        (!self.is_stopping()).then(|| state.followed.as_ref().map(|f| f.player))
    }

    #[cfg(test)]
    pub(super) fn media_followed(&self) -> Option<(Id, u64)> {
        lock(&self.media_target.0)
            .followed
            .as_ref()
            .map(|followed| (followed.player, followed.id))
    }

    /// Follows `player`, for the session `asker` if one asked. Says whether
    /// it does: a server with no media session has no need to.
    pub(super) fn follow(&self, player: Id, asker: Option<&Session>) -> Result<bool, RpcError> {
        if self.media_session().is_none() {
            return Ok(false);
        }
        let mut state = lock(&self.media_target.0);
        let Some(runtime) = self.runtime.as_ref().filter(|_| !self.is_stopping()) else {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "the server is stopping",
            ));
        };
        let asker = asker
            .filter(|asker| !asker.is_closed())
            .map(|asker| asker.id());
        if let Some(followed) = &mut state.followed
            && followed.player == player
        {
            followed.asked_by.extend(asker);
            followed.plays += u64::from(asker.is_none());
            return Ok(true);
        }
        while state.tasks.try_join_next().is_some() {}
        state.next_id += 1;
        let id = state.next_id;
        // Subscribe before spawning so no local event (including satellite
        // `hub_changed()` notifications) falls before the initial read.
        let local = self.media_events.subscribe();
        let feed = if self.uplink().is_some() {
            Feed::Hub(None)
        } else {
            Feed::Local
        };
        let (stop, stop_rx) = oneshot::channel();
        let following = Following {
            id,
            player,
            revision: None,
            local,
            feed,
            losses: 0,
        };
        state
            .tasks
            .spawn_on(following.run(self.me.clone(), stop_rx), runtime);
        state.followed = Some(Followed {
            id,
            player,
            _stop: stop,
            hub: None,
            asked_by: asker.into_iter().collect(),
            heard: Heard::Unread,
            plays: 0,
        });
        debug!(%player, "the media keys follow a player");
        Ok(true)
    }

    /// Follows no other player.
    pub(super) fn unfollow(&self) {
        self.let_go(&mut lock(&self.media_target.0));
    }

    /// Stops any active media-target follower and joins all follower tasks
    /// within `grace`.
    pub(crate) async fn stop_media_target(&self, grace: Duration) {
        let mut tasks = {
            let mut state = lock(&self.media_target.0);
            self.let_go(&mut state);
            std::mem::take(&mut state.tasks)
        };
        let _ = crate::transport::end_within(&mut tasks, grace).await;
    }

    /// Aborts follower tasks immediately when a server is dropped unstopped.
    pub(super) fn abandon_media_target(&self) {
        lock(&self.media_target.0).tasks = JoinSet::new();
    }

    fn let_go(&self, state: &mut MediaTargetState) {
        if let Some(over) = state.followed.take() {
            debug!(player = %over.player, "the media keys are this server's own");
            if let Some(media) = self.media_session() {
                media.show_own();
            }
        }
    }

    fn media_plays(&self, target_id: u64) -> u64 {
        lock(&self.media_target.0)
            .followed
            .as_ref()
            .filter(|f| f.id == target_id)
            .map_or(0, |f| f.plays)
    }

    fn media_heard(&self, target_id: u64, state: Option<PlaybackState>, plays: u64) -> bool {
        let mut targets = lock(&self.media_target.0);
        let Some(followed) = targets.followed.as_mut().filter(|f| f.id == target_id) else {
            return false;
        };
        followed.heard = state
            .as_ref()
            .map_or(Heard::Unreachable, |state| Heard::Reachable(state.status));
        if followed.is_over() {
            if followed.plays != plays {
                followed.heard = Heard::Unread;
                return true;
            }
            self.let_go(&mut targets);
            return false;
        }
        // Enqueue while holding `targets` (same lock order as `let_go`) so a
        // concurrent `ShowOwn` cannot overtake this `Followed` update.
        if let Some(media) = self.media_session() {
            media.show_followed(state);
        }
        false
    }

    fn set_media_hub(&self, target_id: u64, client: Option<Arc<Client>>) -> bool {
        let mut state = lock(&self.media_target.0);
        let Some(followed) = state.followed.as_mut().filter(|f| f.id == target_id) else {
            return false;
        };
        followed.hub = client;
        true
    }

    /// Whether `player` can be reached now.
    fn is_reachable(&self, player: Id) -> bool {
        if self.uplink().is_some_and(|uplink| uplink.away()) {
            return false;
        }
        self.ask::<PlayersListCall>(Some(player), &NoParams {})
            .is_ok_and(|list| {
                list.players
                    .iter()
                    .any(|row| row.player_id == player.into() && row.reachable)
            })
    }

    /// Dispatches an internal playback call without opening a client session:
    /// remote targets on a satellite reuse the follower's subscribed hub
    /// connection (returning `unavailable` while disconnected rather than
    /// opening the server's own uplink), while local or hub-routed targets run
    /// through an ephemeral unregistered caller.
    pub(super) fn ask<M: Method>(
        &self,
        player: Option<Id>,
        params: &M::Params,
    ) -> Result<M::Result, RpcError> {
        let internal =
            |error: serde_json::Error| RpcError::new(ErrorCode::Internal, error.to_string());
        let encoded = serde_json::to_value(params).map_err(internal)?;
        let answer = if let (Some(target), Some(uplink)) = (player, self.uplink()) {
            let hub = lock(&self.media_target.0)
                .followed
                .as_ref()
                .filter(|f| f.player == target)
                .and_then(|f| f.hub.clone())
                .ok_or_else(|| {
                    RpcError::new(
                        ErrorCode::Unavailable,
                        "the player followed is not connected",
                    )
                })?;
            uplink.call_on(&hub, M::NAME, encoded)?
        } else {
            let caller = Caller {
                client: None,
                grant: SessionGrant::for_role(TokenRole::Guest),
            };
            let session = Session::linked(0, caller, None);
            session.greet();
            self.call(&session, M::NAME, Some(encoded))?
        };
        serde_json::from_value(answer).map_err(internal)
    }
}

enum Feed {
    Local,
    Hub(Option<EventReceiver>),
}

enum Next {
    Event(Event),
    Resync,
    Lost,
}

struct Following {
    id: u64,
    player: Id,
    /// The revision of the state last shown: `None` while there is none.
    revision: Option<u64>,
    local: broadcast::Receiver<Event>,
    feed: Feed,
    /// [`Uplink::losses`](crate::uplink::Uplink::losses) as `feed` was opened.
    losses: u64,
}

impl Following {
    async fn run(mut self, core: Weak<Core>, stop: oneshot::Receiver<()>) {
        tokio::select! {
            biased;
            _ = stop => {}
            () = self.drive(core) => {}
        }
    }

    async fn next_event(&mut self) -> Option<Next> {
        let Feed::Hub(stream) = &mut self.feed else {
            return match self.local.recv().await {
                Ok(event) => Some(Next::Event(event)),
                Err(RecvError::Lagged(_)) => Some(Next::Resync),
                Err(RecvError::Closed) => None,
            };
        };
        loop {
            tokio::select! {
                res = self.local.recv() => match res {
                    Ok(Event::Players) | Err(RecvError::Lagged(_)) => {
                        return Some(Next::Event(Event::Players));
                    }
                    Ok(_) => {}
                    Err(RecvError::Closed) => return None,
                },
                res = async {
                    match stream.as_mut() {
                        Some(events) => events.recv().await,
                        None => std::future::pending().await,
                    }
                } => match res {
                    Some(Ok(event)) => return Some(Next::Event(event)),
                    Some(Err(_)) => return Some(Next::Resync),
                    None => {
                        *stream = None;
                        return Some(Next::Lost);
                    }
                }
            }
        }
    }

    async fn drive(&mut self, core: Weak<Core>) {
        let Some(first) = core.upgrade() else { return };
        self.read(&first).await;
        drop(first);
        let mut retry_at = None;
        loop {
            let poll = self.revision.is_none() || matches!(self.feed, Feed::Hub(None));
            let deadline = poll
                .then(|| *retry_at.get_or_insert_with(|| tokio::time::Instant::now() + ASK_AGAIN));
            if !poll {
                retry_at = None;
            }
            tokio::select! {
                next = self.next_event() => {
                    let (Some(core), Some(next)) = (core.upgrade(), next) else { return };
                    match next {
                        Next::Event(event) => self.take_event(&core, event).await,
                        Next::Resync => self.read(&core).await,
                        Next::Lost => self.look(&core).await,
                    }
                }
                () = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)),
                    if deadline.is_some() =>
                {
                    retry_at = None;
                    let Some(core) = core.upgrade() else { return };
                    self.look(&core).await;
                }
            }
        }
    }

    async fn ensure_hub(&mut self, core: &Arc<Core>) -> bool {
        if let Feed::Hub(slot @ None) = &mut self.feed {
            core.set_media_hub(self.id, None);
            let Some(uplink) = core.uplink() else {
                return false;
            };
            self.losses = uplink.losses();
            let Some((client, events)) = uplink.subscribe_media(self.player).await else {
                return false;
            };
            if !core.set_media_hub(self.id, Some(client)) {
                return false;
            }
            *slot = Some(events);
        }
        true
    }

    async fn take_event(&mut self, core: &Arc<Core>, event: Event) {
        match event {
            Event::Playback(playback)
                if playback
                    .player_id
                    .or_else(|| (core.uplink().map(|u| u.hub())).map(Into::into))
                    == Some(self.player.into()) =>
            {
                if playback.state.status == PlaybackStatus::Stopped
                    || self.revision.is_some_and(|r| playback.state.revision < r)
                {
                    self.read(core).await;
                } else {
                    self.show(core, Some(playback.state), 0);
                }
            }
            Event::Players => self.look(core).await,
            _ => {}
        }
    }

    /// Re-subscribes on a satellite before checking reachability so recovery
    /// reuses one hub connection instead of opening the server's own uplink,
    /// without waking the hub (`events.subscribe` and `players.list` are not
    /// activity). When the hub was lost since the follower's socket was opened,
    /// drops it, though the hub may answer again by now.
    async fn look(&mut self, core: &Arc<Core>) {
        let (player, plays) = (self.player, core.media_plays(self.id));
        let uplink = core.uplink();
        let away = uplink.as_ref().is_some_and(|uplink| uplink.away());
        let lost = uplink.is_some_and(|uplink| uplink.losses() != self.losses);
        if lost && let Feed::Hub(stream) = &mut self.feed {
            *stream = None;
            core.set_media_hub(self.id, None);
        }
        let reconnected = matches!(self.feed, Feed::Hub(None));
        let reachable = if !away && self.ensure_hub(core).await {
            core.run_in_flight(move |core| core.is_reachable(player))
                .await
                .unwrap_or(false)
        } else {
            false
        };
        if (reachable && (self.revision.is_none() || reconnected))
            || (!reachable && self.show(core, None, plays))
        {
            self.read(core).await;
        }
    }

    /// Subscribes to the hub event stream (on a satellite) before reading
    /// state. If subscribing fails, clears shown state without calling
    /// `playback.get`, preserving subscribe-before-read and avoiding hub wake
    /// activity when hub event sessions are unavailable.
    async fn read(&mut self, core: &Arc<Core>) {
        let params = PlaybackGetParams {
            player_id: Some(self.player.into()),
        };
        loop {
            let (player, plays) = (self.player, core.media_plays(self.id));
            let state = if self.ensure_hub(core).await {
                core.run_in_flight(move |core| {
                    core.ask::<PlaybackGet>(Some(player), &params)
                        .inspect_err(|e| debug!(error = %e, "a player followed could not be read"))
                        .ok()
                })
                .await
                .flatten()
            } else {
                None
            };
            if !self.show(core, state, plays) {
                return;
            }
        }
    }

    fn show(&mut self, core: &Core, state: Option<PlaybackState>, plays: u64) -> bool {
        self.revision = state.as_ref().map(|state| state.revision);
        core.media_heard(self.id, state, plays)
    }
}

#[cfg(test)]
mod tests;
