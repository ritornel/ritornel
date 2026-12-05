//! What a program keeps of what the client hands it, by the rules of "Events
//! and subscriptions" in docs/internals/contract.md: a snapshot stands until
//! one as new or newer comes, whether as a reply or as an event, and nothing
//! is kept from one connection to the next.

use std::collections::BTreeMap;

use ritornel_client::contract::{
    Event, Id, OutputInfo, OutputMode, PlaybackEvent, PlaybackState, PlaybackStatus, Repeat,
    ServerInfo, ServerRole, ServersEvent,
};

use crate::server::id;

/// What is kept of one connection.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Held {
    pub(crate) playback: Option<PlaybackState>,
    pub(crate) servers: BTreeMap<Id, ServerInfo>,
}

impl Held {
    pub(crate) fn take_playback(&mut self, state: PlaybackState) {
        let newest = self.playback.as_ref();
        if newest.is_none_or(|held| state.revision >= held.revision) {
            self.playback = Some(state);
        }
    }

    pub(crate) fn take_server(&mut self, server: ServerInfo) {
        let newest = self.servers.get(&server.server_id.into());
        if newest.is_none_or(|held| server.revision >= held.revision) {
            self.servers.insert(server.server_id.into(), server);
        }
    }

    pub(crate) fn take(&mut self, event: Event) {
        match event {
            Event::Playback(event) => self.take_playback(event.state),
            Event::Servers(event) => self.take_server(event.server),
            other => panic!("no script sends {other:?}"),
        }
    }

    /// The revision of the player's state and whether it plays.
    pub(crate) fn shown(&self) -> Option<(u64, PlaybackStatus)> {
        let state = self.playback.as_ref()?;
        Some((state.revision, state.status))
    }
}

/// An invented state of a player.
pub(crate) fn playing(revision: u64, status: PlaybackStatus) -> PlaybackState {
    PlaybackState {
        revision,
        status,
        entry_id: Some(id(0xe1).into()),
        index: Some(0),
        track: None,
        copy: None,
        position_ms: 0,
        duration_ms: Some(200_000),
        volume: 1.0,
        muted: false,
        shuffle: false,
        repeat: Repeat::Off,
        output: OutputInfo {
            name: "null".to_owned(),
            mode: OutputMode::Shared,
            sample_rate_hz: 48_000,
            channels: 2,
            problem: None,
        },
        queue_revision: 1,
        queue_length: 1,
    }
}

/// The event that says it.
pub(crate) fn played(revision: u64, status: PlaybackStatus) -> Event {
    Event::Playback(Box::new(PlaybackEvent {
        player_id: None,
        state: playing(revision, status),
    }))
}

/// An invented server.
pub(crate) fn desk(revision: u64, reachable: bool) -> ServerInfo {
    ServerInfo {
        server_id: id(0x11).into(),
        name: "desk".to_owned(),
        role: ServerRole::Hub,
        is_this_server: false,
        reachable,
        revision,
    }
}

/// The event that says it.
pub(crate) fn seen(revision: u64, reachable: bool) -> Event {
    Event::Servers(ServersEvent {
        server: desk(revision, reachable),
        capabilities: Vec::new(),
        hub_permissions: None,
        hub_contract_version: None,
        hub_min_contract_version: None,
        hub_capabilities: None,
    })
}
