//! Local and linked players visible to the picker.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use ritornel_contract::LinkPlayerEvent;
use ritornel_contract::{
    ClientKind, ErrorCode, ErrorReason, Event, HelloParams, Id, MediaTarget, PlaybackState,
    PlaybackStatus, PlayerInfo, PlayerKind, PlayerSummary, PlayersList, PresenceHello, RpcError,
    SetMediaTargetParams,
};
use serde_json::Value;
use tokio::sync::{broadcast, watch};
use tracing::error;

use super::routed_source::{Fallback, is_query_session_closed_fallback};
use super::{Core, Stores, link::untrusted_name, lock};
use crate::session::Session;

#[derive(Debug)]
pub(super) struct Players {
    started_ms: i64,
    /// Live player reports, including each track start. Offline reports are not replayed.
    events: broadcast::Sender<(Id, LinkPlayerEvent)>,
    local: watch::Sender<Option<(u64, PlayerSummary)>>,
    peers: Mutex<BTreeMap<Id, PeerPlayer>>,
    /// Orders the durable membership change and registration of two hellos.
    registering: Mutex<()>,
}

#[derive(Debug)]
struct PeerPlayer {
    name: String,
    has_player: bool,
    since_ms: i64,
    last_seen_at_ms: Option<i64>,
    version: Option<String>,
    audio_problem: Option<String>,
    newest_session: u64,
    #[cfg(feature = "lastfm")]
    sends_now_playing: bool,
    online: Option<Arc<Session>>,
    contract: u32,
    summary: Option<PlayerSummary>,
}

/// Fleet health snapshot for one linked satellite peer on a hub.
#[derive(Debug, Clone, Default)]
pub(super) struct PeerHealth {
    pub(super) reachable: bool,
    pub(super) last_seen_at_ms: Option<i64>,
    pub(super) version: Option<String>,
    pub(super) audio_problem: Option<String>,
}

impl PeerPlayer {
    fn is_current(&self, session: &Session) -> bool {
        self.has_player
            && self
                .online
                .as_ref()
                .is_some_and(|s| s.id() == session.id() && !s.is_closed())
    }

    fn effective_audio_problem(&self) -> Option<String> {
        self.summary
            .as_ref()
            .and_then(|s| s.output.as_ref())
            .and_then(|o| o.problem.as_ref())
            .map(|p| p.detail.clone())
            .or_else(|| self.audio_problem.clone())
    }

    fn health(&self) -> PeerHealth {
        PeerHealth {
            reachable: self.online.is_some(),
            last_seen_at_ms: self.last_seen_at_ms,
            version: self.version.clone(),
            audio_problem: self.effective_audio_problem(),
        }
    }

    fn away(name: String, has_player: bool, since_ms: i64) -> Self {
        Self {
            name,
            has_player,
            since_ms,
            last_seen_at_ms: None,
            version: None,
            audio_problem: None,
            newest_session: 0,
            #[cfg(feature = "lastfm")]
            sends_now_playing: false,
            online: None,
            contract: 0,
            summary: None,
        }
    }
}

impl Players {
    pub(super) fn new(started_ms: i64, sessions: &[ritornel_engine::LinkSession]) -> Self {
        Self {
            started_ms,
            events: broadcast::Sender::new(64),
            local: watch::Sender::new(None),
            peers: Mutex::new(
                sessions
                    .iter()
                    .map(|s| {
                        (
                            s.peer,
                            PeerPlayer::away(s.label.clone(), s.has_player, started_ms),
                        )
                    })
                    .collect(),
            ),
            registering: Mutex::default(),
        }
    }
}

fn row(
    id: Id,
    name: String,
    local: bool,
    reachable: bool,
    since_ms: i64,
    state: Option<&PlayerSummary>,
) -> PlayerInfo {
    PlayerInfo {
        player_id: id.into(),
        kind: PlayerKind::Server,
        server_id: id.into(),
        name,
        is_local: local,
        reachable,
        since_at_ms: since_ms,
        status: state.map(|s| s.status),
        output: state.and_then(|s| s.output.clone()),
        title: state.and_then(|s| s.title.clone()),
        fixed_volume: false,
        external_source: None,
    }
}

pub(super) fn unreachable(name: &str, since: i64, problem: &str) -> RpcError {
    RpcError::new(ErrorCode::Unavailable, format!("{name} {problem}"))
        .with_reason(ErrorReason::PlayerUnreachable)
        .with_detail("name", name.to_owned())
        .with_detail("sinceAtMs", since)
}

fn server_unreachable(name: &str, since: i64, problem: &str) -> RpcError {
    RpcError::new(ErrorCode::Unavailable, format!("{name} {problem}"))
        .with_reason(ErrorReason::ServerUnreachable)
        .with_detail("name", name.to_owned())
        .with_detail("sinceAtMs", since)
}

fn online_player(
    peers: &BTreeMap<Id, PeerPlayer>,
    target: Id,
) -> Result<(&str, &Arc<Session>, u32), RpcError> {
    let peer = peers.get(&target).filter(|p| p.has_player).ok_or_else(|| {
        RpcError::new(
            ErrorCode::Unsupported,
            "no such player is linked to this hub or found on its network",
        )
        .with_reason(ErrorReason::NoPlayer)
    })?;
    let session = peer
        .online
        .as_ref()
        .ok_or_else(|| unreachable(&peer.name, peer.since_ms, "cannot be reached"))?;
    Ok((&peer.name, session, peer.contract))
}

fn online_satellite(
    peers: &BTreeMap<Id, PeerPlayer>,
    target: Id,
) -> Result<(&str, &Arc<Session>), RpcError> {
    let peer = peers.get(&target).ok_or_else(|| {
        RpcError::new(ErrorCode::NotFound, "no such server is linked to this hub")
            .with_reason(ErrorReason::UnknownServer)
    })?;
    let session = peer
        .online
        .as_ref()
        .ok_or_else(|| server_unreachable(&peer.name, peer.since_ms, "cannot be reached"))?;
    Ok((&peer.name, session))
}

/// What the list of players says of one in this state.
pub(super) fn summary_of(playback: &PlaybackState) -> PlayerSummary {
    PlayerSummary {
        status: playback.status,
        title: playback
            .track
            .as_ref()
            .and_then(|track| track.title.clone())
            .filter(|_| playback.status != PlaybackStatus::Stopped),
        output: (playback.output.sample_rate_hz > 0 || playback.output.problem.is_some())
            .then(|| playback.output.clone()),
    }
}

impl Core {
    /// `playback.setMediaTarget`: for a client on this machine alone, as
    /// the keys are this machine's. The same calls are refused whether this
    /// server has a media session or not.
    pub(super) fn set_media_target(
        &self,
        session: &Session,
        params: SetMediaTargetParams,
    ) -> Result<MediaTarget, RpcError> {
        if !self.is_local_client(session) {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                "only a client on this machine points its media keys",
            ));
        }
        let player = params
            .player_id
            .filter(|player| *player != self.server_id.into());
        // Only a hub knows its players: a satellite is told by its own.
        if let Some(player) = player
            && self.uplink().is_none()
            && !self.is_linked_player(player.into())
            && !self.is_external(player.into())
        {
            return Err(RpcError::new(
                ErrorCode::NotFound,
                "no such player is linked to this hub or found on its network",
            ));
        }
        #[cfg(feature = "media-session")]
        let player = match player {
            Some(player) => self.follow(player.into(), Some(session))?.then_some(player),
            None => {
                self.unfollow();
                None
            }
        };
        // Built with no media session, it has no keys to point.
        #[cfg(not(feature = "media-session"))]
        let player = player.and(None);
        Ok(MediaTarget { player_id: player })
    }

    /// Whether `player` is one this hub's links have announced, reachable
    /// or not.
    fn is_linked_player(&self, player: Id) -> bool {
        lock(&self.players.peers)
            .get(&player)
            .is_some_and(|peer| peer.has_player)
    }

    /// Refuse an absent target before doing library work. Sending the call
    /// checks the current presence session again after the resolution.
    pub(super) fn require_online_player(&self, target: Id) -> Result<(), RpcError> {
        online_player(&lock(&self.players.peers), target).map(|_| ())
    }

    pub(super) async fn call_satellite(
        &self,
        target: Id,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        let sent_at = self.clock.now_ms();
        let (name, call) = {
            let peers = lock(&self.players.peers);
            let (name, session) = online_satellite(&peers, target)?;
            let call = session
                .queue_player_call(method, params)
                .ok_or_else(|| server_unreachable(name, sent_at, "cannot be reached"))?;
            (name.to_owned(), call)
        };
        call.answer_within(crate::bounds::PLAYER_CALL_WAIT)
            .await
            .unwrap_or_else(|| {
                let peers = lock(&self.players.peers);
                if let Some(away) = peers.get(&target).filter(|p| p.online.is_none()) {
                    Err(server_unreachable(
                        &away.name,
                        away.since_ms,
                        "cannot be reached",
                    ))
                } else {
                    Err(server_unreachable(
                        &name,
                        sent_at,
                        "did not answer the call",
                    ))
                }
            })
    }

    pub(super) async fn call_player(
        &self,
        target: Id,
        method: &str,
        params: Option<Value>,
        fallback: Option<Fallback>,
    ) -> Result<Value, RpcError> {
        self.call_player_within(
            target,
            method,
            params,
            crate::bounds::PLAYER_CALL_WAIT,
            fallback,
        )
        .await
    }

    pub(super) async fn call_player_within(
        &self,
        target: Id,
        method: &str,
        params: Option<Value>,
        within: std::time::Duration,
        fallback: Option<Fallback>,
    ) -> Result<Value, RpcError> {
        let sent_at = self.clock.now_ms();
        let (name, call) = {
            let peers = lock(&self.players.peers);
            let (name, session, version) = online_player(&peers, target)?;
            // A v18 player cannot parse the original request to check its receipt.
            // Check the actual session being sent to, including after a reconnect.
            if version < 19
                && let Some(Fallback {
                    error,
                    needs_v19: true,
                }) = fallback
            {
                return Err(error);
            }
            let call = session
                .queue_player_call(method, params)
                .ok_or_else(|| unreachable(name, sent_at, "cannot be reached"))?;
            (name.to_owned(), call)
        };
        let answer = call.answer_within(within).await.unwrap_or_else(|| {
            let peers = lock(&self.players.peers);
            if let Some(away) = peers.get(&target).filter(|p| p.online.is_none()) {
                Err(unreachable(&away.name, away.since_ms, "cannot be reached"))
            } else {
                Err(unreachable(&name, sent_at, "did not answer the call"))
            }
        });
        match (answer, fallback) {
            (Err(error), Some(fallback)) if is_query_session_closed_fallback(&error) => {
                Err(fallback.error)
            }
            (answer, _) => answer,
        }
    }

    /// Answers a request received on this satellite's verified hub connection.
    pub(crate) fn answer_hub_call(
        &self,
        session: &Session,
        request: ritornel_contract::Request,
    ) -> ritornel_contract::Response {
        use ritornel_contract::methods::{
            LinkHandoff, MethodId, OpsLogsCall, OpsRuntime, PlayerLoadTracks,
        };
        let has_field = |field: &str| {
            request
                .params
                .as_ref()
                .is_some_and(|p| p.get(field).is_some())
        };
        let outcome = match MethodId::from_name(&request.method)
            .filter(|id| id.info().link_access.allows_hub_to_satellite())
        {
            Some(id) if id.info().player_routed => {
                if has_field("playerId") {
                    Err(RpcError::new(
                        ErrorCode::Invalid,
                        "a forwarded call cannot name another player",
                    ))
                } else {
                    self.call(session, &request.method, request.params)
                }
            }
            Some(MethodId::PlayerLoadTracks) => {
                super::run::<PlayerLoadTracks>(request.params, |p| {
                    let (handles, slot) = self.player_target(None)?;
                    self.player_load_tracks(&handles, &slot, session, &p)
                })
            }
            Some(MethodId::LinkHandoff) => super::run::<LinkHandoff>(request.params, |p| {
                self.local_handoff(self.server_id, p, &AtomicBool::new(false))
            }),
            Some(id @ (MethodId::OpsRuntime | MethodId::OpsLogsCall)) => {
                if has_field("serverId") {
                    Err(RpcError::new(
                        ErrorCode::Invalid,
                        "a forwarded call cannot name another server",
                    ))
                } else if id == MethodId::OpsRuntime {
                    super::run::<OpsRuntime>(request.params, |_| self.inspect_runtime())
                } else {
                    super::run::<OpsLogsCall>(request.params, |p| self.server_logs(&p))
                }
            }
            _ => Err(RpcError::new(
                ErrorCode::Forbidden,
                "the hub may only call this player, its queue, or diagnostics",
            )),
        };
        ritornel_contract::Response {
            id: Some(request.id),
            outcome,
        }
    }

    pub(crate) fn player_events(&self) -> broadcast::Receiver<(Id, LinkPlayerEvent)> {
        self.players.events.subscribe()
    }

    /// Publishes a report with the player's identity from this server or the authenticated session.
    pub(super) fn publish_player_event(&self, player: Option<Id>, mut report: LinkPlayerEvent) {
        let event = match &mut report {
            LinkPlayerEvent::Playback(e) => {
                e.player_id = player.map(Into::into);
                Some(Event::Playback(e.clone()))
            }
            LinkPlayerEvent::Progress(e) => {
                e.player_id = player.map(Into::into);
                Some(Event::Progress(*e))
            }
            LinkPlayerEvent::Queue(e) => {
                e.player_id = player.map(Into::into);
                Some(Event::Queue(*e))
            }
            LinkPlayerEvent::Began { .. } => None,
        };
        if let Some(event) = event {
            self.publish(&event);
        }
        let _ = self
            .players
            .events
            .send((player.unwrap_or(self.server_id), report));
    }

    pub(super) fn link_event(
        &self,
        session: &Session,
        report: LinkPlayerEvent,
    ) -> Result<ritornel_contract::Acknowledged, RpcError> {
        let peer = session.peer().ok_or_else(|| {
            RpcError::new(ErrorCode::Forbidden, "link.event needs a satellite link")
        })?;
        let peers = lock(&self.players.peers);
        #[cfg_attr(not(feature = "lastfm"), allow(unused_variables))]
        let presence = peers
            .get(&peer)
            .filter(|p| p.is_current(session))
            .ok_or_else(stale)?;
        #[cfg(feature = "lastfm")]
        if !presence.sends_now_playing {
            self.observe_now_playing(peer, &report);
        }
        // Order publication against replacement so a stale socket cannot publish after its successor.
        self.publish_player_event(Some(peer), report);
        Ok(ritornel_contract::Acknowledged {})
    }

    pub(crate) fn player_updates(&self) -> watch::Receiver<Option<(u64, PlayerSummary)>> {
        self.players.local.subscribe()
    }

    pub(super) fn idle_summary() -> PlayerSummary {
        PlayerSummary {
            status: PlaybackStatus::Stopped,
            title: None,
            output: None,
        }
    }

    pub(super) fn clear_local_summary(&self) {
        if self.players.local.send_if_modified(|c| c.take().is_some()) {
            self.publish(&Event::Players);
        }
    }

    pub(super) fn player_state_changed(&self, playback: &PlaybackState) {
        let summary = summary_of(playback);
        if self.players.local.send_if_modified(|current| {
            if let Some((rev, held)) = current {
                if *rev > playback.revision {
                    return false;
                }
                *rev = playback.revision;
                if *held == summary {
                    return false;
                }
            }
            *current = Some((playback.revision, summary));
            true
        }) {
            self.publish(&Event::Players);
        }
    }

    fn local_players_list(&self, include_peers: bool) -> PlayersList {
        let mut players = Vec::new();
        if include_peers {
            players.extend(
                lock(&self.players.peers)
                    .iter()
                    .filter(|(_, p)| p.has_player)
                    .map(|(&id, p)| {
                        row(
                            id,
                            p.name.clone(),
                            false,
                            p.online.is_some(),
                            p.since_ms,
                            p.summary.as_ref(),
                        )
                    }),
            );
        }
        if let Some((_, state)) = &*self.players.local.borrow() {
            players.insert(
                0,
                row(
                    self.server_id,
                    self.name(),
                    true,
                    true,
                    self.players.started_ms,
                    Some(state),
                ),
            );
        }
        players.extend(self.external_rows());
        PlayersList { players }
    }

    pub(super) async fn players_list_async(&self) -> Result<PlayersList, RpcError> {
        let Some(up) = self.uplink() else {
            return Ok(self.local_players_list(true));
        };
        if !up.away() {
            match up.call_async("players.list", serde_json::json!({})).await {
                Ok(answer) => {
                    let mut list: PlayersList = serde_json::from_value(answer)
                        .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
                    for p in &mut list.players {
                        p.is_local = p.player_id == self.server_id.into();
                    }
                    return Ok(list);
                }
                Err(error) if error.known_kind() == ErrorCode::Unavailable => {}
                Err(error) => return Err(error),
            }
        }
        Ok(self.local_players_list(false))
    }

    pub(super) fn players_list(&self) -> Result<PlayersList, RpcError> {
        if self.uplink().is_some() {
            return Err(RpcError::new(
                ErrorCode::Internal,
                "async RPC method requires dispatch_request_async",
            ));
        }
        Ok(self.local_players_list(true))
    }

    pub(super) fn player_connected(
        &self,
        stores: &Stores,
        session: &Session,
        hello: &HelloParams,
        presence: &PresenceHello,
    ) -> Result<(), RpcError> {
        let peer = session
            .peer()
            .filter(|_| hello.kind == ClientKind::Server)
            .ok_or_else(|| {
                RpcError::new(ErrorCode::Forbidden, "presence needs a satellite link")
            })?;
        if presence.has_player != presence.player.is_some() {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "a player hello includes its current state",
            ));
        }
        let shared = self.shared(session).ok_or_else(stale)?;
        let _registering = lock(&self.players.registering);
        let known = {
            let peers = lock(&self.players.peers);
            if peers
                .get(&peer)
                .is_some_and(|p| p.newest_session >= session.id())
                || session.is_closed()
            {
                return Err(stale());
            }
            peers.get(&peer).is_some_and(|p| p.has_player)
        };
        if known != presence.has_player {
            stores
                .server
                .set_peer_player(peer, presence.has_player)
                .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
        }
        self.satellite_named(stores, session, peer, &hello.name);
        let name = untrusted_name(&hello.name);
        let now = self.clock.now_ms();
        let mut peers = lock(&self.players.peers);
        let p = peers
            .entry(peer)
            .or_insert_with(|| PeerPlayer::away(name.clone(), false, now));
        let was_reachable = p.online.is_some();
        if let Some(old) = p.online.take() {
            old.close();
        }
        #[cfg(feature = "lastfm")]
        {
            p.sends_now_playing = presence.sends_now_playing;
            if let Some(lastfm) = self.lastfm() {
                lastfm.cancel_now_playing(peer);
            }
        }
        p.newest_session = session.id();
        p.contract = hello.contract_version;
        p.name = name;
        p.has_player = presence.has_player;
        p.last_seen_at_ms = Some(now);
        p.version = clean_optional_text(&hello.version);
        p.audio_problem = presence
            .audio_problem
            .as_deref()
            .and_then(clean_optional_text);
        p.summary = None;
        if !session.is_closed() {
            p.summary = presence.player.clone().map(clean);
            session.enable_heartbeat();
            p.online = Some(shared);
        }
        if was_reachable != p.online.is_some() || known != p.has_player {
            p.since_ms = now;
        }
        drop(peers);
        self.moves.player_available();
        if known || presence.has_player {
            self.publish(&Event::Players);
        }
        Ok(())
    }

    pub(super) fn player_disconnected(&self, session: &Session) {
        let Some(peer) = session.peer() else { return };
        let mut peers = lock(&self.players.peers);
        if let Some(p) = peers.get_mut(&peer)
            && p.newest_session == session.id()
            && p.online.take().is_some()
        {
            #[cfg(feature = "lastfm")]
            if let Some(lastfm) = self.lastfm() {
                lastfm.cancel_now_playing(peer);
            }
            p.since_ms = self.clock.now_ms();
            p.summary = None;
            p.audio_problem = None;
            if p.has_player {
                drop(peers);
                self.publish(&Event::Players);
            }
        }
    }

    /// Forgets the player of the satellite `peer`, which is no longer linked:
    /// its presence, and that it announced a player. One that has been linked
    /// again meanwhile is left as it is.
    pub(super) fn player_unlinked(&self, stores: &Stores, peer: Id) {
        {
            // A hello under way has registered by now, and one after this
            // finds its session closed.
            let _registering = lock(&self.players.registering);
            if self.link_sessions.of(peer) > 0 {
                return;
            }
            if let Err(error) = stores.server.set_peer_player(peer, false) {
                error!(%error, satellite = %peer, "an unlinked satellite's player could not be forgotten");
            }
            lock(&self.players.peers).remove(&peer);
        }
        #[cfg(feature = "lastfm")]
        if let Some(lastfm) = self.lastfm() {
            lastfm.cancel_now_playing(peer);
        }
        #[cfg(feature = "media-session")]
        self.media_player_unlinked(peer);
        // A move to or from it ends.
        self.moves.player_available();
        self.publish(&Event::Players);
    }

    pub(super) fn peer_hello(&self, peer: Id, name: &str, version: &str) {
        let now = self.clock.now_ms();
        let name = untrusted_name(name);
        let version = clean_optional_text(version);
        let mut peers = lock(&self.players.peers);
        let p = peers
            .entry(peer)
            .or_insert_with(|| PeerPlayer::away(name.clone(), false, now));
        p.last_seen_at_ms = Some(now);
        if p.version != version {
            p.version = version;
        }
    }

    pub(super) fn peer_seen(&self, peer: Id) {
        let now = self.clock.now_ms();
        let mut peers = lock(&self.players.peers);
        if let Some(p) = peers.get_mut(&peer) {
            p.last_seen_at_ms = Some(now);
        }
    }

    pub(super) fn peer_pinged(&self, peer: Id, session: &Session, audio_problem: Option<String>) {
        let now = self.clock.now_ms();
        let cleaned = audio_problem.as_deref().and_then(clean_optional_text);
        let mut peers = lock(&self.players.peers);
        if let Some(p) = peers.get_mut(&peer) {
            p.last_seen_at_ms = Some(now);
            if p.newest_session == session.id() && p.audio_problem != cleaned {
                p.audio_problem = cleaned;
            }
        }
    }

    pub(super) fn peer_health(&self, peer: Id) -> PeerHealth {
        lock(&self.players.peers)
            .get(&peer)
            .map_or_else(PeerHealth::default, PeerPlayer::health)
    }

    pub(super) fn local_output_problem(&self) -> Option<String> {
        self.players
            .local
            .borrow()
            .as_ref()
            .and_then(|(_, summary)| summary.output.as_ref())
            .and_then(|output| output.problem.as_ref())
            .map(|problem| problem.detail.clone())
    }

    pub(super) fn player_renamed(&self, peer: Id, name: &str) {
        let mut peers = lock(&self.players.peers);
        if let Some(p) = peers.get_mut(&peer)
            && p.name != name
        {
            p.name = name.to_owned();
            if p.has_player {
                drop(peers);
                self.publish(&Event::Players);
            }
        }
    }

    pub(super) fn player_reported(
        &self,
        peer: Id,
        session: &Session,
        summary: PlayerSummary,
    ) -> Result<(), RpcError> {
        let mut peers = lock(&self.players.peers);
        let p = peers
            .get_mut(&peer)
            .filter(|p| p.is_current(session))
            .ok_or_else(stale)?;
        let summary = clean(summary);
        if p.summary.as_ref() != Some(&summary) {
            p.summary = Some(summary);
            drop(peers);
            self.publish(&Event::Players);
        }
        Ok(())
    }
}

fn stale() -> RpcError {
    RpcError::new(
        ErrorCode::Unavailable,
        "this connection does not hold the player's presence",
    )
}

pub(super) fn clean_optional_text(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(512)
        .collect::<String>()
        .trim()
        .to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn clean(mut summary: PlayerSummary) -> PlayerSummary {
    let display = |text: &str| clean_optional_text(text).unwrap_or_default();
    summary.title = summary
        .title
        .filter(|_| summary.status != PlaybackStatus::Stopped)
        .map(|t| display(&t));
    if let Some(output) = &mut summary.output {
        output.name = display(&output.name);
        if let Some(problem) = &mut output.problem {
            problem.detail = display(&problem.detail);
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionGrant;
    use ritornel_contract::{OutputInfo, OutputMode, TokenRole, Topic};
    use ritornel_contract::{PlayerId, ServerId};

    fn peer_session(core: &Core, peer: Id) -> Arc<Session> {
        core.open_link(peer, SessionGrant::for_role(TokenRole::Personal))
            .unwrap()
    }

    fn hello(name: &str) -> HelloParams {
        HelloParams {
            name: name.to_owned(),
            kind: ClientKind::Server,
            version: "1".into(),
            contract_version: ritornel_contract::CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
            presence: Some(PresenceHello {
                has_player: true,
                sends_now_playing: false,
                player: Some(PlayerSummary {
                    status: PlaybackStatus::Stopped,
                    output: None,
                    title: None,
                }),
                audio_problem: None,
            }),
        }
    }

    fn announce(core: &Core, session: &Session, name: &str) {
        core.with_stores(|stores| core.hello(stores, session, &hello(name)))
            .unwrap()
            .unwrap();
    }

    fn players_event(observer: &Session) {
        let frames = observer.drain();
        assert_eq!(frames.len(), 1);
        assert!(
            matches!(&frames[0], ritornel_contract::Frame::Notification(n)
            if n.params == Some(serde_json::json!({"topic":"players"})))
        );
    }

    #[test]
    fn a_delayed_or_inconsistent_hello_cannot_replace_the_current_player() {
        let (core, _scratch) = crate::testing::core();
        let peer = Id::from_bytes([8; 16]);
        let delayed = peer_session(&core, peer);
        let current = peer_session(&core, peer);
        announce(&core, &current, "Current");
        let inconsistent = peer_session(&core, peer);
        let mut invalid = hello("No player");
        invalid.presence.as_mut().unwrap().has_player = false;
        core.with_stores(|stores| {
            assert_eq!(
                core.hello(stores, &delayed, &hello("Older"))
                    .unwrap_err()
                    .kind(),
                ErrorCode::Unavailable
            );
            assert_eq!(
                core.hello(stores, &inconsistent, &invalid)
                    .unwrap_err()
                    .kind(),
                ErrorCode::Invalid
            );
        })
        .unwrap();
        assert!(!current.is_closed());
        assert_eq!(core.players_list().unwrap().players[0].name, "Current");
    }

    #[test]
    fn only_the_replacement_can_report_or_go_away() {
        let (core, _scratch) = crate::testing::core();
        let observer = core
            .open_session(SessionGrant::for_role(TokenRole::Guest))
            .unwrap();
        observer.subscribe(&[Topic::Players]);
        let peer = Id::from_bytes([7; 16]);
        let first = peer_session(&core, peer);
        announce(&core, &first, "Desk");
        players_event(&observer);
        let second = peer_session(&core, peer);
        announce(&core, &second, "New Desk");
        assert!(first.is_closed());
        players_event(&observer);
        let mut summary = PlayerSummary {
            status: PlaybackStatus::Paused,
            title: Some("Paper wings".into()),
            output: None,
        };
        assert!(core.player_reported(peer, &first, summary.clone()).is_err());
        core.close_session(&first);
        assert!(observer.drain().is_empty());
        core.player_reported(peer, &second, summary.clone())
            .unwrap();
        players_event(&observer);
        summary.output = Some(OutputInfo {
            name: "Speakers".into(),
            mode: OutputMode::Shared,
            sample_rate_hz: 44100,
            channels: 2,
            problem: None,
        });
        core.player_reported(peer, &second, summary.clone())
            .unwrap();
        players_event(&observer);
        summary.title = Some("Second song".into());
        core.player_reported(peer, &second, summary.clone())
            .unwrap();
        players_event(&observer);
        core.player_reported(peer, &second, summary.clone())
            .unwrap();
        assert!(observer.drain().is_empty());
        let visible = &core.players_list().unwrap().players[0];
        assert!(visible.reachable);
        assert_eq!(visible.name, "New Desk");
        assert_eq!(visible.status, Some(summary.status));
        assert_eq!(visible.title, summary.title);
        assert_eq!(visible.output, summary.output);
        core.close_session(&second);
        players_event(&observer);
        let away = &core.players_list().unwrap().players[0];
        assert!(!away.reachable);
        assert!(away.status.is_none());
    }

    #[test]
    fn only_the_current_presence_can_report_and_the_hub_stamps_its_player() {
        use ritornel_contract::{LinkPlayerEvent, QueueEvent};
        let (core, _scratch) = crate::testing::core();
        let id = Id::from_bytes([5; 16]);
        let local = core.open_session(SessionGrant::OWNER).unwrap();
        let report = LinkPlayerEvent::Queue(QueueEvent {
            player_id: Some(core.server_id.into()),
            queue_revision: 9,
        });
        assert_eq!(
            core.link_event(&local, report.clone()).unwrap_err().kind(),
            ErrorCode::Forbidden
        );
        let old = peer_session(&core, id);
        announce(&core, &old, "Room");
        let current = peer_session(&core, id);
        announce(&core, &current, "Room");
        assert_eq!(
            core.link_event(&old, report.clone()).unwrap_err().kind(),
            ErrorCode::Unavailable
        );
        local
            .change_topics(Some(id), &[Topic::Queue], true)
            .unwrap();
        core.link_event(&current, report).unwrap();
        let frames = local.drain();
        assert!(
            matches!(&frames[..], [ritornel_contract::Frame::Notification(n)] if
            n.params == Some(serde_json::json!({
                "topic":"queue",
                "playerId":PlayerId::from(id),
                "queueRevision":9,
            })))
        );
    }

    #[test]
    fn a_broken_output_with_zero_sample_rate_is_still_reported_in_players_list() {
        use ritornel_contract::{
            OutputInfo, OutputMode, OutputProblem, PlaybackState, PlaybackStatus, Repeat,
        };

        let (core, _scratch) = crate::testing::core();
        let make_state = |sample_rate_hz: u32, problem: Option<OutputProblem>| PlaybackState {
            revision: 1,
            status: PlaybackStatus::Paused,
            entry_id: None,
            index: None,
            track: None,
            copy: None,
            position_ms: 0,
            duration_ms: None,
            volume: 1.0,
            muted: false,
            shuffle: false,
            repeat: Repeat::Off,
            output: OutputInfo {
                name: "USB DAC".to_owned(),
                mode: OutputMode::Shared,
                sample_rate_hz,
                channels: 0,
                problem,
            },
            queue_revision: 0,
            queue_length: 0,
        };

        // Closed/unopened output with no problem is omitted.
        core.player_state_changed(&make_state(0, None));
        let listed = core.players_list().unwrap().players;
        assert_eq!(listed.len(), 1);
        assert!(listed[0].output.is_none());

        // Broken output whose sample rate is 0 must still surface its problem.
        let problem = OutputProblem {
            began_at_ms: 1_700_000_000_000,
            detail: "device unplugged".to_owned(),
            reason: None,
            source: None,
        };
        core.player_state_changed(&make_state(0, Some(problem.clone())));
        let listed = core.players_list().unwrap().players;
        assert_eq!(listed.len(), 1);
        let output = listed[0].output.as_ref().expect("broken output kept");
        assert_eq!(output.name, "USB DAC");
        assert_eq!(output.sample_rate_hz, 0);
        assert_eq!(output.problem.as_ref(), Some(&problem));
    }

    #[test]
    fn only_a_client_on_this_machine_points_its_media_keys() {
        use crate::session::Caller;
        use ritornel_engine::{Client, SubjectKind};

        let (core, _scratch) = crate::testing::core();
        let peer = Id::from_bytes([8; 16]);
        let link = peer_session(&core, peer);
        announce(&core, &link, "Kitchen");
        let target = |player| SetMediaTargetParams { player_id: player };
        // Another's session, though it may control playback, and the
        // session a hub's calls come on, which is no client's.
        let other = Client {
            session: Id::from_bytes([0x5e; 16]),
            kind: SubjectKind::Person,
        };
        for client in [Some(other), None] {
            let grant = SessionGrant::for_role(TokenRole::Personal);
            let session = core
                .open_session_as(Caller { client, grant }, None)
                .unwrap();
            for player in [Some(peer), None] {
                let refused = core
                    .set_media_target(&session, target(player.map(Into::into)))
                    .unwrap_err();
                assert_eq!(refused.kind(), ErrorCode::Forbidden);
            }
            core.close_session(&session);
        }
        let local = core
            .open_session(SessionGrant::for_role(TokenRole::Guest))
            .unwrap();
        // It has no media session, so it follows no player it is given, and
        // still knows one from none.
        for player in [Some(peer), Some(core.server_id()), None] {
            assert_eq!(
                core.set_media_target(&local, target(player.map(Into::into)))
                    .unwrap(),
                MediaTarget { player_id: None }
            );
        }
        let unknown = Some(Id::from_bytes([0x77; 16]));
        let refused = core
            .set_media_target(&local, target(unknown.map(Into::into)))
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorCode::NotFound);
    }

    #[test]
    fn the_satellite_refuses_other_methods_and_nested_player_targets() {
        use ritornel_contract::{Request, RequestId};
        use serde_json::json;

        let (core, _scratch) = crate::testing::core();
        let session = Session::new(0, SessionGrant::for_role(TokenRole::Guest));
        session.greet();
        for (method, params, code) in [
            ("server.status", json!({}), ErrorCode::Forbidden),
            ("artists.list", json!({}), ErrorCode::Forbidden),
            ("queue.unknown", json!({}), ErrorCode::Forbidden),
            ("queue.window", json!({"playerId":null}), ErrorCode::Invalid),
            (
                "playback.get",
                json!({"playerId":PlayerId::from(core.server_id)}),
                ErrorCode::Invalid,
            ),
            ("ops.runtime", json!({"serverId":null}), ErrorCode::Invalid),
            (
                "ops.runtime",
                json!({"serverId":ServerId::from(core.server_id)}),
                ErrorCode::Invalid,
            ),
            ("ops.logs", json!({"serverId":null}), ErrorCode::Invalid),
            (
                "ops.logs",
                json!({"serverId":ServerId::from(core.server_id)}),
                ErrorCode::Invalid,
            ),
        ] {
            let request = Request {
                id: RequestId::Number(1),
                method: method.into(),
                params: Some(params),
            };
            assert_eq!(
                core.answer_hub_call(&session, request)
                    .outcome
                    .unwrap_err()
                    .kind(),
                code
            );
        }
    }

    #[tokio::test]
    async fn a_replaced_player_releases_the_controller_and_only_its_successor_can_answer() {
        use ritornel_contract::{Frame, Request, RequestId, Response};
        use serde_json::json;

        let (core, _scratch) = crate::testing::core();
        let core = Arc::new(core);
        let peer = Id::from_bytes([8; 16]);
        let first = peer_session(&core, peer);
        announce(&core, &first, "Desk");
        let controller = core
            .open_session(SessionGrant::for_role(TokenRole::Guest))
            .unwrap();
        controller.greet();
        let read = || {
            let (core, controller) = (Arc::clone(&core), Arc::clone(&controller));
            tokio::task::spawn_blocking(move || {
                let request = Request {
                    id: RequestId::Number(7),
                    method: "queue.window".into(),
                    params: Some(json!({"playerId":PlayerId::from(peer)})),
                };
                let Some(Frame::Response(answer)) =
                    core.dispatch(&controller, Frame::Request(request))
                else {
                    panic!("expected the controller's answer")
                };
                answer.outcome
            })
        };

        let pending = read();
        let Some(Frame::Request(old)) = first.next().await else {
            panic!("expected a request")
        };
        assert!(
            core.stores.try_write().is_ok(),
            "the hub holds its stores while waiting"
        );
        let second = peer_session(&core, peer);
        announce(&core, &second, "Desk");
        assert_eq!(
            pending.await.unwrap().unwrap_err().data.details["reason"],
            "player_unreachable"
        );

        let pending = read();
        let Some(Frame::Request(new)) = second.next().await else {
            panic!("expected a request")
        };
        // Both sessions start their own request numbering at one.
        assert_eq!(new.id, old.id);
        assert_eq!(new.params, Some(json!({})));
        first.answered(Response {
            id: Some(old.id),
            outcome: Ok(json!("old")),
        });
        second.answered(Response {
            id: Some(new.id),
            outcome: Ok(json!("new")),
        });
        assert_eq!(pending.await.unwrap().unwrap(), "new");
    }

    #[tokio::test(start_paused = true)]
    async fn older_player_does_not_receive_an_unreadable_fallback() {
        let (core, _scratch) = crate::testing::core();
        let peer = Id::from_bytes([8; 16]);
        let session = peer_session(&core, peer);
        let mut old = hello("Older player");
        old.contract_version = 18;
        core.with_stores(|stores| core.hello(stores, &session, &old))
            .unwrap()
            .unwrap();
        let fallback = Fallback {
            error: RpcError::new(ErrorCode::NotFound, "missing track"),
            needs_v19: true,
        };
        let error = core
            .call_player(peer, "playback.play", None, Some(fallback))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorCode::NotFound);
        assert!(session.drain().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_player_has_four_seconds_to_answer_and_only_on_its_own_session() {
        use ritornel_contract::{Frame, Response};
        use serde_json::json;
        use std::time::Duration;

        let (core, _scratch) = crate::testing::core();
        let peer = Id::from_bytes([8; 16]);
        let desk = peer_session(&core, peer);
        let other = peer_session(&core, Id::from_bytes([7; 16]));
        announce(&core, &desk, "Desk");
        let start = tokio::time::Instant::now();
        let earliest = core.clock.now_ms();
        let call = core.call_player(peer, "queue.window", Some(json!({})), None);
        let read = async {
            let Some(Frame::Request(request)) = desk.next().await else {
                panic!("expected a request")
            };
            let reply = Response {
                id: Some(request.id),
                outcome: Ok(json!({})),
            };
            other.answered(reply.clone());
            reply
        };
        let (error, late) = tokio::join!(call, read);
        let error = error.unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_secs(4));
        assert_eq!(error.message, "Desk did not answer the call");
        assert_eq!(error.kind(), ErrorCode::Unavailable);
        assert_eq!(error.data.details["reason"], "player_unreachable");
        assert_eq!(error.data.details["name"], "Desk");
        assert!(
            (earliest..=core.clock.now_ms())
                .contains(&error.data.details["sinceAtMs"].as_i64().unwrap())
        );
        desk.answered(late);
        assert!(!desk.is_closed());
    }

    #[derive(Default)]
    struct SilentWire {
        pings: Vec<tokio::time::Instant>,
    }

    impl crate::transport::Wire for SilentWire {
        async fn recv(&mut self) -> Option<crate::transport::Incoming> {
            std::future::pending().await
        }
        async fn send(&mut self, _: String) -> bool {
            true
        }
        async fn close(&mut self) {}
        async fn ping(&mut self) -> bool {
            self.pings.push(tokio::time::Instant::now());
            true
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_player_is_pinged_at_five_seconds_and_away_at_fifteen() {
        use std::time::Duration;
        let (core, _scratch) = crate::testing::core();
        let core = Arc::new(core);
        let session = peer_session(&core, Id::from_bytes([7; 16]));
        announce(&core, &session, "Desk");
        let mut wire = SilentWire::default();
        let start = tokio::time::Instant::now();
        crate::transport::pump(&core, &session, &mut wire).await;
        core.close_session(&session);
        assert_eq!(start.elapsed(), Duration::from_secs(15));
        assert_eq!(wire.pings[0] - start, Duration::from_secs(5));
        assert_eq!(wire.pings[1] - start, Duration::from_secs(10));
        assert!(!core.players_list().unwrap().players[0].reachable);
    }
}
