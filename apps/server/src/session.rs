//! One client's session on one transport: what it may do, whether it has
//! said hello, what it is subscribed to, and what is waiting to be sent to
//! it. See "Events and subscriptions" in docs/internals/contract.md.
//!
//! Everything a session is sent goes through its queue, in order: the
//! response to each call, and events. A response is never dropped. Of
//! events the queue keeps at most one unsent per topic and key, and merges
//! a newer one into it, so a client that reads slowly cannot build a
//! backlog.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ritornel_contract::{
    CONTRACT_VERSION, EVENT_METHOD, Event, Frame, Id, LibrarySubject, Notification, Permission,
    PermissionSet, TokenRole, Topic,
};
use ritornel_engine::Client;
use tokio::sync::{Notify, watch};
use tracing::error;

/// What a verified credential or socket ticket grants a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionGrant {
    pub(crate) role: Option<TokenRole>,
    pub(crate) permissions: PermissionSet,
}

impl SessionGrant {
    /// Full local-owner access (every permission, role `owner`).
    pub(crate) const OWNER: Self = Self {
        role: Some(TokenRole::Owner),
        permissions: PermissionSet::ALL,
    };

    /// Grants the exact permission set of a named role.
    pub(crate) fn for_role(role: TokenRole) -> Self {
        Self {
            permissions: PermissionSet::for_role(&role),
            role: Some(role),
        }
    }

    /// Grants a custom permission set with an optional origin role.
    pub(crate) const fn custom(role: Option<TokenRole>, permissions: PermissionSet) -> Self {
        Self { role, permissions }
    }

    /// The named role when `permissions` still match it exactly.
    pub(crate) fn effective_role(&self) -> Option<TokenRole> {
        self.permissions.exact_role(self.role.as_ref())
    }
}

/// Who a verified credential or socket ticket belongs to, and what it
/// grants them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Caller {
    /// The session the credential is, by its public ID, and what kind of
    /// thing holds it. Every write made through it is attributed to this.
    /// `None` when this server issued no session for it, as for what a hub
    /// asks of a satellite's player: never the local owner's in its place.
    pub(crate) client: Option<Client>,
    pub(crate) grant: SessionGrant,
}

/// One client's session on one transport.
#[derive(Debug)]
pub(crate) struct Session {
    id: u64,
    caller: Caller,
    /// On a hub, the satellite this session is the link of.
    peer: Option<Id>,
    state: Mutex<State>,
    /// Wakes the one task that sends this session's frames.
    wake: Notify,
    /// Whether the session has closed, for whoever is waiting on something
    /// else and must stop when it does.
    shut: watch::Sender<bool>,
    /// Last input on a presence connection, or None on any other session.
    last_heard: watch::Sender<Option<tokio::time::Instant>>,
    /// Only the uplink takes this lock, to order connection and subscription changes for this session.
    pub(crate) upstream: tokio::sync::Mutex<()>,
}

#[derive(Debug, Default)]
struct State {
    /// Whether `server.hello` has succeeded.
    greeted: bool,
    /// The contract that its client said hello with.
    contract_version: Option<u32>,
    topics: BTreeMap<Option<Id>, BTreeSet<Topic>>,
    /// What is waiting to be sent, oldest first.
    queue: VecDeque<Queued>,
    /// The unsent event behind each [`Queued::Event`].
    events: HashMap<(Option<Id>, Topic, String), Event>,
    closed: bool,
    /// On a satellite, the subject of the last `focus` that this client made, for a new
    /// connection to the hub, which knows nothing of the one before.
    focus: Option<LibrarySubject>,
    next_request: i64,
    pending: HashMap<i64, tokio::sync::oneshot::Sender<PlayerAnswer>>,
}

type PlayerAnswer = Result<serde_json::Value, ritornel_contract::RpcError>;

/// A request to the connected player. Dropping it cancels the reply slot and
/// any request still waiting to be sent.
pub(crate) struct PlayerCall {
    session: Arc<Session>,
    id: i64,
    response: tokio::sync::oneshot::Receiver<PlayerAnswer>,
}

impl PlayerCall {
    pub(crate) async fn answer_within(
        mut self,
        within: std::time::Duration,
    ) -> Option<PlayerAnswer> {
        tokio::time::timeout(within, &mut self.response)
            .await
            .ok()?
            .ok()
    }
}

impl Drop for PlayerCall {
    fn drop(&mut self) {
        let mut state = self.session.state();
        if state.pending.remove(&self.id).is_some() {
            let id = ritornel_contract::RequestId::Number(self.id);
            state.queue.retain(|queued| match queued {
                Queued::Frame(Frame::Request(request)) => request.id != id,
                _ => true,
            });
        }
    }
}

#[derive(Debug)]
enum Queued {
    Frame(Frame),
    /// The unsent event with this topic and key. It keeps the place in the
    /// queue of the first event it was merged from.
    Event(Option<Id>, Topic, String),
}

/// What tells one resource of a topic from another: the key the queue keeps
/// one unsent event for.
fn key(event: &Event) -> String {
    match event {
        Event::Servers(event) => event.server.server_id.to_string(),
        Event::Jobs(event) => event.job.job_id.to_string(),
        // The library, the player and the queue are one resource each.
        Event::Players
        | Event::Providers
        | Event::Library(_)
        | Event::Playback(_)
        | Event::Progress(_)
        | Event::Queue(_)
        | Event::Unrecognized => String::new(),
        Event::Devices(event) => event.device_id.to_string(),
    }
}

/// Merges a newer event into the unsent one for the same topic and key.
///
/// A server's status and a job are full copies, so that is keeping the
/// newer copy. A library or list event is a hint: the merged one has the
/// highest revision, `reorder` if either had it, and every kind of change
/// either had, so a `reorder` is never lost behind a later change that
/// would not have reordered.
fn merge(unsent: &mut Event, newer: Event) {
    match (&mut *unsent, newer) {
        (Event::Servers(held), Event::Servers(new)) => {
            if new.server.revision > held.server.revision {
                *held = new;
            }
        }
        (Event::Jobs(held), Event::Jobs(new)) => *held = new,
        (Event::Playback(held), Event::Playback(new)) => {
            if new.state.revision >= held.state.revision {
                *held = new;
            }
        }
        (Event::Progress(held), Event::Progress(new)) => *held = new,
        (Event::Queue(held), Event::Queue(new)) => {
            held.queue_revision = held.queue_revision.max(new.queue_revision);
        }
        (Event::Library(held), Event::Library(new)) => {
            held.library_revision = held.library_revision.max(new.library_revision);
            held.catalog_revision = held.catalog_revision.max(new.catalog_revision);
            held.changed.extend(new.changed);
            held.changed.sort_unstable();
            held.changed.dedup();
        }
        // Each says every kind of change the ones before it did.
        (Event::Devices(held), Event::Devices(mut new)) => {
            new.changed.append(&mut held.changed);
            new.changed.sort_unstable();
            new.changed.dedup();
            if new.device_revision >= held.device_revision {
                *held = new;
            } else {
                held.changed = new.changed;
            }
        }
        // The key is per topic, so the two are always of one topic.
        _ => {}
    }
}

impl Session {
    #[cfg(test)]
    pub(crate) fn new(id: u64, grant: SessionGrant) -> Self {
        let client = None;
        Self::linked(id, Caller { client, grant }, None)
    }

    /// A session that is the link of the satellite `peer`, if there is one.
    pub(crate) fn linked(id: u64, caller: Caller, peer: Option<Id>) -> Self {
        Self {
            last_heard: watch::Sender::new(None),
            id,
            caller,
            peer,
            state: Mutex::default(),
            wake: Notify::new(),
            shut: watch::Sender::new(false),
            upstream: tokio::sync::Mutex::new(()),
        }
    }

    /// What names the session in the log.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// What a write made through this session is attributed to.
    pub(crate) fn client(&self) -> Option<Client> {
        self.caller.client
    }

    /// The public ID of the `server.db` session behind this one, if there is
    /// one.
    pub(crate) fn public_id(&self) -> Option<Id> {
        self.caller.client.map(|client| client.session)
    }

    pub(crate) const fn grant(&self) -> &SessionGrant {
        &self.caller.grant
    }

    pub(crate) fn permissions(&self) -> PermissionSet {
        self.caller.grant.permissions
    }

    pub(crate) fn has(&self, permission: &Permission) -> bool {
        self.caller.grant.permissions.contains(permission)
    }

    pub(crate) fn has_all(&self, required: &[Permission]) -> bool {
        self.caller.grant.permissions.contains_all(required)
    }

    pub(crate) fn has_any(&self, candidates: &[Permission]) -> bool {
        self.caller.grant.permissions.contains_any(candidates)
    }

    /// The satellite this session is the link of: `None` for a client's.
    pub(crate) fn peer(&self) -> Option<Id> {
        self.peer
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing here can leave the state half changed.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the silence deadline on a satellite presence connection.
    pub(crate) fn enable_heartbeat(&self) {
        self.last_heard
            .send_replace(Some(tokio::time::Instant::now()));
    }

    /// Extends the silence deadline when a transport receives a frame.
    pub(crate) fn heard(&self) {
        self.last_heard.send_if_modified(|last| {
            if last.is_none() {
                return false;
            }
            *last = Some(tokio::time::Instant::now());
            true
        });
    }

    /// Follows the silence deadline from the transport loop.
    pub(crate) fn heartbeat(&self) -> watch::Receiver<Option<tokio::time::Instant>> {
        self.last_heard.subscribe()
    }

    /// Records that the client has said hello.
    pub(crate) fn greet(&self) {
        self.state().greeted = true;
    }

    /// Notes which contract the client speaks.
    pub(crate) fn speaks(&self, contract_version: u32) {
        self.state().contract_version = Some(contract_version);
    }

    /// The contract to answer the client by: what it speaks, or this server's own where
    /// that is older or the client has not said.
    pub(crate) fn contract(&self) -> u32 {
        let spoken = self.state().contract_version;
        spoken.map_or(CONTRACT_VERSION, |spoken| spoken.min(CONTRACT_VERSION))
    }

    /// Whether the client knows what this contract added. One that has not said hello is
    /// the server's own.
    pub(crate) fn knows(&self, contract_version: u32) -> bool {
        let spoken = self.state().contract_version;
        spoken.is_none_or(|spoken| spoken >= contract_version)
    }

    pub(crate) fn greeted(&self) -> bool {
        self.state().greeted
    }

    /// Adds or removes only the subscriptions in the requested scope.
    pub(crate) fn change_topics(
        &self,
        player: Option<Id>,
        topics: &[Topic],
        add: bool,
    ) -> Result<Vec<Topic>, ritornel_contract::RpcError> {
        let mut state = self.state();
        if state.closed {
            return Err(ritornel_contract::RpcError::new(
                ritornel_contract::ErrorCode::Unavailable,
                "the session has closed",
            ));
        }
        if add {
            // Bound the number of distinct targets even when the hub is offline.
            if !topics.is_empty() {
                if player.is_some()
                    && !state.topics.contains_key(&player)
                    && state.topics.keys().flatten().count() >= crate::bounds::MAX_FOLLOWED_PLAYERS
                {
                    return Err(ritornel_contract::RpcError::new(
                        ritornel_contract::ErrorCode::Invalid,
                        "too many players followed on this session",
                    ));
                }
                let held = state.topics.entry(player).or_default();
                held.extend(topics.iter().cloned());
            }
        } else {
            if let Some(held) = state.topics.get_mut(&player) {
                held.retain(|t| !topics.contains(t));
                if held.is_empty() {
                    state.topics.remove(&player);
                }
            }
            state
                .events
                .retain(|(p, t, _), _| *p != player || !topics.contains(t));
            state.queue.retain(
                |q| !matches!(q, Queued::Event(p,t,_) if *p == player && topics.contains(t)),
            );
        }
        Ok(state
            .topics
            .get(&player)
            .into_iter()
            .flatten()
            .cloned()
            .collect())
    }

    /// Notes what this client last said that it has on screen.
    pub(crate) fn note_focus(&self, subject: Option<LibrarySubject>) {
        self.state().focus = subject;
    }

    pub(crate) fn focus(&self) -> Option<LibrarySubject> {
        self.state().focus
    }

    pub(crate) fn subscriptions(&self) -> BTreeMap<Option<Id>, BTreeSet<Topic>> {
        self.state().topics.clone()
    }

    #[cfg(test)]
    pub(crate) fn subscribe(&self, topics: &[Topic]) -> Vec<Topic> {
        self.change_topics(None, topics, true).unwrap()
    }

    #[cfg(test)]
    pub(crate) fn unsubscribe(&self, topics: &[Topic]) -> Vec<Topic> {
        self.change_topics(None, topics, false).unwrap()
    }

    /// Queues an event, if the session is subscribed to its topic.
    pub(crate) fn publish(&self, event: Event) {
        let mut state = self.state();
        let topic = event.topic();
        let player = event.player();
        if state.closed
            || !state
                .topics
                .get(&player)
                .is_some_and(|topics| topics.contains(&topic))
        {
            return;
        }
        let at = (player, topic, key(&event));
        match state.events.get_mut(&at) {
            Some(unsent) => merge(unsent, event),
            None => {
                state.events.insert(at.clone(), event);
                state.queue.push_back(Queued::Event(at.0, at.1, at.2));
            }
        }
        drop(state);
        self.wake.notify_one();
    }

    /// Queues a hub request on this player's session, alongside ordinary responses.
    pub(crate) fn queue_player_call(
        self: &Arc<Self>,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Option<PlayerCall> {
        use ritornel_contract::{Request, RequestId};
        let mut state = self.state();
        if state.closed {
            return None;
        }
        state.next_request += 1;
        let id = state.next_request;
        let (send, response) = tokio::sync::oneshot::channel();
        state.pending.insert(id, send);
        state.queue.push_back(Queued::Frame(Frame::Request(Request {
            id: RequestId::Number(id),
            method: method.to_owned(),
            params,
        })));
        drop(state);
        self.wake.notify_one();
        Some(PlayerCall {
            session: Arc::clone(self),
            id,
            response,
        })
    }

    /// Resolves only a call issued on this session. Late replies have no slot.
    pub(crate) fn answered(&self, response: ritornel_contract::Response) {
        if let Some(ritornel_contract::RequestId::Number(id)) = response.id
            && let Some(send) = self.state().pending.remove(&id)
        {
            let _ = send.send(response.outcome);
        }
    }

    /// Queues the response to a call.
    pub(crate) fn reply(&self, frame: Frame) {
        let mut state = self.state();
        if state.closed {
            return;
        }
        state.queue.push_back(Queued::Frame(frame));
        drop(state);
        self.wake.notify_one();
    }

    /// Ends the session: what is unsent is dropped, and [`next`](Self::next)
    /// says so.
    pub(crate) fn close(&self) {
        let mut state = self.state();
        state.closed = true;
        state.topics.clear();
        state.queue.clear();
        state.events.clear();
        state.pending.clear();
        drop(state);
        self.wake.notify_one();
        self.shut.send_replace(true);
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state().closed
    }

    /// Resolves once the session has closed. A transport waits on this
    /// beside whatever else it is waiting on, a write to a client that has
    /// stopped reading above all, so that closing the session ends it.
    pub(crate) async fn closed(&self) {
        // The sender is this session's own, so the channel cannot close
        // first.
        let _ = self.shut.subscribe().wait_for(|closed| *closed).await;
    }

    /// How many frames are queued and not yet taken to be sent.
    #[cfg(test)]
    pub(crate) fn unsent(&self) -> usize {
        self.state().queue.len()
    }

    /// Everything waiting to be sent, taken, for a test elsewhere in the
    /// server.
    #[cfg(test)]
    pub(crate) fn drain(&self) -> Vec<Frame> {
        std::iter::from_fn(|| self.take().ok().flatten()).collect()
    }

    /// Takes the next frame to send without waiting. `Err` when the session
    /// has closed.
    fn take(&self) -> Result<Option<Frame>, Closed> {
        let mut state = self.state();
        if state.closed {
            return Err(Closed);
        }
        while let Some(queued) = state.queue.pop_front() {
            match queued {
                Queued::Frame(frame) => return Ok(Some(frame)),
                Queued::Event(player, topic, key) => {
                    if let Some(event) = state.events.remove(&(player, topic, key)) {
                        match serde_json::to_value(&event) {
                            Ok(params) => {
                                return Ok(Some(Frame::Notification(Notification {
                                    method: EVENT_METHOD.to_owned(),
                                    params: Some(params),
                                })));
                            }
                            Err(error) => error!(%error, "an event could not be written"),
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// The next frame to send, waiting until there is one. `None` when the
    /// session has closed. Only one task may wait at a time.
    pub(crate) async fn next(&self) -> Option<Frame> {
        loop {
            match self.take() {
                Ok(Some(frame)) => return Some(frame),
                Ok(None) => self.wake.notified().await,
                Err(Closed) => return None,
            }
        }
    }
}

#[derive(Debug)]
struct Closed;

#[cfg(test)]
mod tests {
    use ritornel_contract::{Id, RequestId, Response, ServerInfo, ServerRole, ServersEvent};
    use serde_json::json;

    use super::*;

    fn status(server: u8, name: &str, revision: u64) -> Event {
        Event::Servers(ServersEvent {
            server: ServerInfo {
                server_id: (Id::from_bytes([server; 16])).into(),
                name: name.to_owned(),
                role: ServerRole::Unassigned,
                is_this_server: server == 1,
                reachable: true,
                revision,
            },
            capabilities: Vec::new(),
            hub_permissions: None,
            hub_contract_version: None,
            hub_min_contract_version: None,
            hub_capabilities: None,
        })
    }

    fn reply(id: i64) -> Frame {
        Frame::Response(Response {
            id: Some(RequestId::Number(id)),
            outcome: Ok(json!({})),
        })
    }

    fn subscribed() -> Session {
        let session = Session::new(1, SessionGrant::OWNER);
        assert_eq!(session.subscribe(&[Topic::Servers]), [Topic::Servers]);
        session
    }

    /// Everything waiting to be sent, in order.
    fn drain(session: &Session) -> Vec<Frame> {
        std::iter::from_fn(|| session.take().unwrap()).collect()
    }

    /// The name and revision an event frame carries.
    fn carried(frame: &Frame) -> (String, u64) {
        let Frame::Notification(Notification { method, params }) = frame else {
            panic!("{frame:?}");
        };
        assert_eq!(method, "event");
        let Event::Servers(event) = serde_json::from_value(params.clone().unwrap()).unwrap() else {
            panic!("an event on another topic");
        };
        (event.server.name, event.server.revision)
    }

    #[test]
    fn frames_are_sent_in_the_order_they_were_queued() {
        let session = subscribed();
        session.reply(reply(1));
        session.publish(status(1, "desk", 2));
        session.reply(reply(2));

        let sent = drain(&session);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0], reply(1));
        assert_eq!(carried(&sent[1]), ("desk".to_owned(), 2));
        assert_eq!(sent[2], reply(2));
    }

    #[test]
    fn at_most_one_unsent_event_is_kept_per_topic_and_key() {
        let session = subscribed();
        session.publish(status(1, "desk", 2));
        session.reply(reply(1));
        session.publish(status(1, "attic", 3));
        session.publish(status(1, "cellar", 4));

        // One event, holding the newest copy, in the first one's place.
        let sent = drain(&session);
        assert_eq!(sent.len(), 2);
        assert_eq!(carried(&sent[0]), ("cellar".to_owned(), 4));
        assert_eq!(sent[1], reply(1));

        // Once it is sent, the next change is a new event.
        session.publish(status(1, "loft", 5));
        assert_eq!(drain(&session).len(), 1);
    }

    #[test]
    fn merging_keeps_the_higher_revision_whichever_came_last() {
        let session = subscribed();
        session.publish(status(1, "newer", 7));
        session.publish(status(1, "older", 6));
        let sent = drain(&session);
        assert_eq!(sent.len(), 1);
        assert_eq!(carried(&sent[0]), ("newer".to_owned(), 7));
    }

    #[test]
    fn unsent_player_events_coalesce_and_unsubscribe_within_one_player_only() {
        use ritornel_contract::QueueEvent;
        let session = Session::new(1, SessionGrant::for_role(TokenRole::Satellite));
        let remote = Some(Id::from_bytes([5; 16]));
        let another = Some(Id::from_bytes([6; 16]));
        for player in [None, remote, another] {
            session
                .change_topics(player, &[Topic::Queue], true)
                .unwrap();
            for queue_revision in [3, 5, 2] {
                session.publish(Event::Queue(QueueEvent {
                    player_id: player.map(Into::into),
                    queue_revision,
                }));
            }
        }
        assert_eq!(session.unsent(), 3);
        session
            .change_topics(remote, &[Topic::Queue], false)
            .unwrap();
        let events = drain(&session);
        assert_eq!(events.len(), 2);
        for (frame, player) in events.iter().zip([None, another]) {
            let Frame::Notification(note) = frame else {
                panic!("expected an event")
            };
            let event: Event = serde_json::from_value(note.params.clone().unwrap()).unwrap();
            assert_eq!(
                event,
                Event::Queue(QueueEvent {
                    player_id: player.map(Into::into),
                    queue_revision: 5
                })
            );
        }
    }

    #[test]
    fn another_key_is_another_event() {
        let session = subscribed();
        session.publish(status(1, "desk", 2));
        session.publish(status(2, "attic", 9));
        session.publish(status(1, "desk again", 3));
        let sent: Vec<_> = drain(&session).iter().map(carried).collect();
        assert_eq!(
            sent,
            [("desk again".to_owned(), 3), ("attic".to_owned(), 9)]
        );
    }

    #[test]
    fn unsubscribing_drops_the_unsent_events_and_keeps_the_responses() {
        let session = subscribed();
        session.publish(status(1, "desk", 2));
        session.reply(reply(1));
        assert_eq!(session.unsubscribe(&[Topic::Servers]), []);
        session.publish(status(1, "desk", 3));
        assert_eq!(drain(&session), [reply(1)]);
        // Subscribing again starts from what happens next.
        session.subscribe(&[Topic::Servers]);
        session.publish(status(1, "desk", 4));
        assert_eq!(drain(&session).len(), 1);
    }

    #[test]
    fn subscribing_twice_and_unsubscribing_what_is_not_there_change_nothing() {
        let session = subscribed();
        assert_eq!(
            session.subscribe(&[Topic::Servers, Topic::Servers]),
            [Topic::Servers]
        );
        assert_eq!(session.unsubscribe(&[]), [Topic::Servers]);
        assert_eq!(session.unsubscribe(&[Topic::Servers]), []);
        assert_eq!(session.unsubscribe(&[Topic::Servers]), []);
    }

    #[test]
    fn a_closed_session_drops_what_was_unsent_and_takes_nothing_more() {
        let session = subscribed();
        session.reply(reply(1));
        session.publish(status(1, "desk", 2));
        session.close();
        assert!(session.take().is_err());
        session.reply(reply(2));
        session.publish(status(1, "desk", 3));
        assert!(session.take().is_err());
    }

    #[tokio::test]
    async fn waiting_for_a_frame_ends_when_one_is_queued_or_the_session_closes() {
        let session = std::sync::Arc::new(subscribed());
        let waiting = tokio::spawn({
            let session = session.clone();
            async move { (session.next().await, session.next().await) }
        });
        session.reply(reply(1));
        session.close();
        // Whichever of the two the waiter saw first, it ends, and it never
        // sees a frame after the close.
        let (first, second) = waiting.await.unwrap();
        assert!(first == Some(reply(1)) || first.is_none());
        assert_eq!(second, None);
    }

    #[tokio::test]
    async fn waiting_for_the_close_ends_when_the_session_closes_and_not_before() {
        let session = std::sync::Arc::new(subscribed());
        let waiting = tokio::spawn({
            let session = session.clone();
            async move { session.closed().await }
        });
        // Frames come and go, and it is still waiting.
        session.reply(reply(1));
        assert_eq!(session.next().await, Some(reply(1)));
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        session.close();
        waiting.await.unwrap();
        // Whoever asks afterwards is told at once.
        session.closed().await;
    }

    fn library(
        revision: u64,
        catalog_revision: u64,
        changed: &[ritornel_contract::LibraryChange],
    ) -> Event {
        Event::Library(ritornel_contract::LibraryEvent {
            library_revision: revision,
            catalog_revision,
            changed: changed.to_vec(),
        })
    }

    fn params(frame: &Frame) -> Event {
        let Frame::Notification(Notification { params, .. }) = frame else {
            panic!("{frame:?}");
        };
        serde_json::from_value(params.clone().unwrap()).unwrap()
    }

    #[test]
    fn library_events_merge_into_the_highest_revision_and_every_kind_of_change() {
        use ritornel_contract::LibraryChange::{Membership, Metadata, Stats};
        let session = Session::new(1, SessionGrant::OWNER);
        // Not subscribed: nothing.
        session.publish(library(2, 1, &[Metadata]));
        assert_eq!(drain(&session), []);
        session.subscribe(&[Topic::Library]);
        session.publish(library(3, 1, &[Stats]));
        session.publish(library(5, 3, &[Metadata]));
        session.publish(library(4, 2, &[Membership]));
        let sent = drain(&session);
        assert_eq!(sent.len(), 1);
        assert_eq!(
            params(&sent[0]),
            library(5, 3, &[Membership, Metadata, Stats])
        );
    }

    fn device(id: u8, revision: u64, changed: &[ritornel_contract::DeviceChange]) -> Event {
        Event::Devices(Box::new(ritornel_contract::DevicesEvent {
            device_id: (Id::from_bytes([id; 16])).into(),
            device_revision: revision,
            changed: changed.to_vec(),
            run: None,
        }))
    }

    #[test]
    fn device_events_merge_by_device_and_keep_every_kind_of_change() {
        use ritornel_contract::DeviceChange::{Actions, Plan, State};
        let session = Session::new(1, SessionGrant::OWNER);
        session.publish(device(1, 1, &[State]));
        assert_eq!(drain(&session), []);
        session.subscribe(&[Topic::Devices]);
        session.publish(device(1, 4, &[Plan]));
        session.publish(device(2, 9, &[State]));
        session.publish(device(1, 6, &[Actions]));
        session.publish(device(1, 5, &[State]));
        let sent: Vec<Event> = drain(&session).iter().map(params).collect();
        assert_eq!(
            sent,
            [
                device(1, 6, &[State, Plan, Actions]),
                device(2, 9, &[State])
            ]
        );
    }
}
