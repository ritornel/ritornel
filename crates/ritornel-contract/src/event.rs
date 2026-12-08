//! Events and subscriptions. See "Events and subscriptions" in
//! docs/internals/contract.md.
//!
//! An event is a notification whose method is [`EVENT_METHOD`] and whose
//! params are an [`Event`]: a `topic`, and what that topic carries. It
//! never carries a delta. It is a full copy of one small resource stamped
//! with its revision, so missing one, or seeing two out of order, is
//! harmless. There is no replay.

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

use crate::PlayerId;
use crate::{
    DevicesEvent, Id, Job, Permission, PlaybackEvent, ProgressEvent, QueueEvent, ServerInfo,
};

/// The method of every event notification.
pub const EVENT_METHOD: &str = "event";

/// What a client can subscribe to.
///
/// The set is open where a server writes it: a client passes over a topic a
/// newer server adds. A server refuses one it does not know in params.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    /// One server's full status, whenever it changes.
    Servers,
    /// A place to play changed. Read `players.list` again.
    Players,
    /// One job's full summary, whenever it changes: at most four times a
    /// second for one job. Subscribing requires `status:read`.
    Jobs,
    /// The library changed: a hint to read again what is on screen.
    Library,
    /// The player's state, whole, whenever it changes.
    Playback,
    /// Where the playing entry is, about once a second.
    Progress,
    /// A hint that the queue changed, with its revision.
    Queue,
    /// A portable player or a synced folder changed: a hint to read it
    /// again.
    Devices,
    /// A topic this side does not know, from a newer server. It is read and
    /// never written.
    #[serde(other, skip_serializing)]
    #[cfg_attr(test, schemars(skip), ts(skip))]
    Unrecognized,
}

impl Topic {
    /// Whether this topic can be followed for a particular player.
    pub const fn is_per_player(self) -> bool {
        matches!(self, Self::Playback | Self::Progress | Self::Queue)
    }

    /// Every topic.
    pub const ALL: &[Self] = &[
        Self::Servers,
        Self::Players,
        Self::Jobs,
        Self::Library,
        Self::Playback,
        Self::Progress,
        Self::Queue,
        Self::Devices,
    ];

    /// Whether a session with `permissions` may subscribe to this topic.
    pub const fn any_permission(self) -> &'static [Permission] {
        match self {
            Self::Servers => &[Permission::StatusRead, Permission::LibraryRead],
            Self::Players => &[
                Permission::LibraryRead,
                Permission::PlaybackControl,
                Permission::StatusRead,
            ],
            Self::Jobs => &[Permission::StatusRead],
            Self::Library | Self::Devices => &[Permission::LibraryRead],
            Self::Playback | Self::Progress | Self::Queue => &[Permission::PlaybackControl],
            Self::Unrecognized => &[],
        }
    }

    /// The topic as it is written on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Servers => "servers",
            Self::Players => "players",
            Self::Jobs => "jobs",
            Self::Library => "library",
            Self::Playback => "playback",
            Self::Progress => "progress",
            Self::Queue => "queue",
            Self::Devices => "devices",
            Self::Unrecognized => "unrecognized",
        }
    }
}

/// The params of an event notification: the topic, and what it carries.
///
/// The set is open, as the topics are where a server writes them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[cfg_attr(test, schemars(extend("x-ritornel-enum-class" = "open")))]
#[serde(tag = "topic", rename_all = "snake_case")]
pub enum Event {
    /// One server's status changed.
    Servers(ServersEvent),
    /// A hint to read the places to play again.
    Players,
    /// One job changed.
    Jobs(Box<JobsEvent>),
    /// The library changed.
    Library(LibraryEvent),
    /// The player's state changed.
    Playback(Box<PlaybackEvent>),
    /// Where the playing entry is.
    Progress(ProgressEvent),
    /// The queue changed.
    Queue(QueueEvent),
    /// A portable player or a synced folder changed.
    Devices(Box<DevicesEvent>),
    /// An event on a topic this side does not know, from a newer server. It
    /// is read and never written.
    #[serde(other, skip_serializing)]
    #[cfg_attr(test, ts(skip))]
    Unrecognized,
}

impl Event {
    /// The player named on this event, or none for a local or unscoped event.
    pub fn player(&self) -> Option<Id> {
        match self {
            Self::Playback(e) => e.player_id.map(Id::from),
            Self::Progress(e) => e.player_id.map(Id::from),
            Self::Queue(e) => e.player_id.map(Id::from),
            _ => None,
        }
    }

    /// Expresses a player event relative to the server delivering it.
    pub fn set_player(&mut self, player: Option<Id>) {
        match self {
            Self::Playback(e) => e.player_id = player.map(PlayerId::from),
            Self::Progress(e) => e.player_id = player.map(PlayerId::from),
            Self::Queue(e) => e.player_id = player.map(PlayerId::from),
            _ => {}
        }
    }

    /// The topic the event is on.
    pub const fn topic(&self) -> Topic {
        match self {
            Self::Players => Topic::Players,
            Self::Servers(_) => Topic::Servers,
            Self::Jobs(_) => Topic::Jobs,
            Self::Library(_) => Topic::Library,
            Self::Playback(_) => Topic::Playback,
            Self::Progress(_) => Topic::Progress,
            Self::Queue(_) => Topic::Queue,
            Self::Devices(_) => Topic::Devices,
            Self::Unrecognized => Topic::Unrecognized,
        }
    }
}

/// What kind of change a library write made, for a client deciding what to
/// read again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum LibraryChange {
    /// Something was added or taken away.
    Membership,
    /// What something says changed: a title, a year, a cover.
    Metadata,
    /// Counts changed, such as plays.
    Stats,
    /// What the listener says of a song changed: its stars.
    Ratings,
}

impl LibraryChange {
    /// Every kind of change, in order.
    pub const ALL: &[Self] = &[Self::Membership, Self::Metadata, Self::Stats, Self::Ratings];
}

/// What an event on the `library` topic carries. Events that were not yet
/// sent are merged: the highest revisions, and every kind of change either
/// had.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LibraryEvent {
    /// The library revision after the change. A client that has read
    /// something at this revision or a later one may keep it.
    pub library_revision: u64,
    /// The projected catalog revision after the change. A client reading
    /// stateless catalog list pages stamped with `catalogRevision` may keep
    /// pages read at this revision or later.
    pub catalog_revision: u64,
    /// What kind of change it was, in order and each once.
    pub changed: Vec<LibraryChange>,
}

/// What an event on the `servers` topic carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ServersEvent {
    /// The server's status, whole. The client replaces its copy if this
    /// one's revision is higher.
    pub server: ServerInfo,
    /// The capability flags this server currently advertises.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// On a satellite whose hub is reachable, the permissions its hub link holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_permissions: Option<Vec<Permission>>,
    /// On a satellite whose hub is reachable, the contract version its hub speaks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_contract_version: Option<u32>,
    /// On a satellite whose hub is reachable, the minimum contract version its hub accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_min_contract_version: Option<u32>,
    /// On a satellite whose hub is reachable, the capability flags its hub advertises.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_capabilities: Option<Vec<String>>,
}

/// What an event on the `jobs` topic carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct JobsEvent {
    /// The job, whole, with its target. The client replaces its copy.
    pub job: Job,
}

/// The params of `events.subscribe` and `events.unsubscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TopicsParams {
    /// The selected player. Omitted for this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The topics to add or to remove. Naming one twice, adding one the
    /// session has, or removing one it has not, changes nothing.
    #[serde(deserialize_with = "known_topics")]
    pub topics: Vec<Topic>,
}

/// Topics as params name them: a server refuses one it does not know.
fn known_topics<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Topic>, D::Error> {
    let topics = Vec::<Topic>::deserialize(deserializer)?;
    if topics.contains(&Topic::Unrecognized) {
        return Err(D::Error::custom("unknown topic"));
    }
    Ok(topics)
}

/// The result of `events.subscribe` and `events.unsubscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Subscriptions {
    /// The player ID from the request, if supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_id: Option<PlayerId>,
    /// Topics held for the requested player, or local topics when the request omitted the player.
    #[cfg_attr(test, ts(type = "Array<Topic | (string & {})>"))]
    pub topics: Vec<Topic>,
    /// Current server and hub snapshot returned when subscribing to the local
    /// `servers` topic, closing any gap between `server.hello` and subscription.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServersEvent>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{Id, ServerRole};

    #[test]
    fn an_event_is_its_topic_and_a_full_copy_of_what_changed() {
        let event = Event::Servers(ServersEvent {
            server: ServerInfo {
                server_id: (Id::from_bytes([0x11; 16])).into(),
                name: "desk".to_owned(),
                role: ServerRole::Unassigned,
                is_this_server: true,
                reachable: true,
                revision: 3,
            },
            capabilities: Vec::new(),
            hub_permissions: None,
            hub_contract_version: None,
            hub_min_contract_version: None,
            hub_capabilities: None,
        });
        let wire = json!({
            "topic": "servers",
            "server": {
                "serverId": "server_11111111111111111111111111111111",
                "name": "desk",
                "role": "unassigned",
                "isThisServer": true,
                "reachable": true,
                "revision": 3,
            },
            "capabilities": [],
        });
        assert_eq!(serde_json::to_value(&event).unwrap(), wire);
        assert_eq!(serde_json::from_value::<Event>(wire).unwrap(), event);
        assert_eq!(event.topic(), Topic::Servers);
    }

    #[test]
    fn topics_are_written_in_snake_case() {
        for topic in Topic::ALL {
            assert_eq!(serde_json::to_value(topic).unwrap(), topic.as_str());
        }
        let params = TopicsParams {
            player_id: None,
            topics: vec![Topic::Servers],
        };
        assert_eq!(
            serde_json::to_value(&params).unwrap(),
            json!({ "topics": ["servers"] })
        );
        assert!(serde_json::from_value::<TopicsParams>(json!({ "topics": ["weather"] })).is_err());
    }

    #[test]
    fn event_on_an_unknown_topic_is_read_whatever_it_carries_and_never_written() {
        let wire = json!({ "topic": "weather", "temp": 72, "nested": { "x": [1, 2, null] } });
        let event = serde_json::from_value::<Event>(wire).unwrap();
        assert_eq!(event, Event::Unrecognized);
        assert_eq!(event.topic(), Topic::Unrecognized);
        assert!(serde_json::to_value(&event).is_err());
    }

    #[test]
    fn subscriptions_read_a_topic_they_do_not_know() {
        let wire = json!({ "topics": ["servers", "weather"] });
        let subscriptions = serde_json::from_value::<Subscriptions>(wire).unwrap();
        assert_eq!(subscriptions.topics, [Topic::Servers, Topic::Unrecognized]);
        assert!(serde_json::to_value(Topic::Unrecognized).is_err());
    }

    #[test]
    fn library_event_serializes_changes() {
        let library = Event::Library(LibraryEvent {
            library_revision: 4711,
            catalog_revision: 4200,
            changed: vec![LibraryChange::Membership, LibraryChange::Metadata],
        });
        assert_eq!(
            serde_json::to_value(&library).unwrap(),
            json!({
                "topic": "library",
                "libraryRevision": 4711,
                "catalogRevision": 4200,
                "changed": ["membership", "metadata"],
            })
        );
        assert_eq!(library.topic(), Topic::Library);
    }
}
