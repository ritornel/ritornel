//! Moving an existing queue and listen between players.

use crate::{CommandId, HandoffId, ListenerId, ObservationId, PlayerId, QueueEntryId, TrackId};
use crate::{PlayContext, Repeat};
use serde::{Deserialize, Serialize};

/// A move of one current queue entry between two places from `players.list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlaybackMoveParams {
    /// Retry this move using the same key.
    pub command_id: CommandId,
    /// Player currently holding the queue.
    pub from_player_id: PlayerId,
    /// Player that should receive the queue.
    pub to_player_id: PlayerId,
    /// Stable ID of the current entry.
    pub entry_id: QueueEntryId,
}

/// An entry in queue order. Shuffle positions preserve the separate play order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HandoffEntry {
    /// Stable ID of the current entry.
    pub entry_id: QueueEntryId,
    /// Track to play.
    pub track_id: TrackId,
    /// How this track was queued.
    pub context: PlayContext,
    /// Position in the shuffled play order, when enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shuffle_position: Option<i64>,
}

/// The source at the instant it paused. The listen key follows the music.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct HandoffSnapshot {
    /// All entries in ordinary queue order.
    pub entries: Vec<HandoffEntry>,
    /// Stable ID of the current entry.
    pub entry_id: QueueEntryId,
    /// Playback position within the current entry.
    pub position_ms: u64,
    /// Whether to start playback when the queue arrives.
    pub playing: bool,
    /// Whether to use the stored shuffle positions.
    pub shuffle: bool,
    /// Repeat mode to carry with the queue.
    pub repeat: Repeat,
    /// Source listen to continue when audio starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<ObservationId>,
    /// Library listener for the continued listen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listener_id: Option<ListenerId>,
    /// Source revision used to guard a delayed release.
    pub queue_revision: u64,
}

/// A request on the player's authenticated connection to its hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum LinkHandoffParams {
    Take {
        movement: PlaybackMoveParams,
    },
    /// A probe without a snapshot returns the load receipt or retires this attempt.
    Load {
        movement: PlaybackMoveParams,
        #[serde(rename = "handoffId")]
        handoff_id: HandoffId,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "strict_handoff_snapshot_opt"
        )]
        #[cfg_attr(test, ts(optional = nullable))]
        snapshot: Option<HandoffSnapshot>,
    },
    Release {
        movement: PlaybackMoveParams,
    },
}

/// The durable outcome of a step, or a load whose receipt is still absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HandoffResult {
    /// The source is paused and still owns the queue.
    Taken { snapshot: HandoffSnapshot },
    /// The destination committed its queue and receipt.
    Loaded,
    /// The destination retired this load attempt without accepting it.
    NotLoaded,
    /// The source handled the release.
    Released,
}

fn strict_handoff_snapshot_opt<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<HandoffSnapshot>, D::Error> {
    crate::list::strict_opt_with(d, |val| {
        crate::list::check_fields(
            val,
            &[
                "entries",
                "entryId",
                "positionMs",
                "playing",
                "shuffle",
                "repeat",
                "observationId",
                "listenerId",
                "queueRevision",
            ],
        )?;
        if let Some(entries) = val.get("entries").and_then(serde_json::Value::as_array) {
            for e in entries {
                crate::list::check_fields(
                    e,
                    &["entryId", "trackId", "context", "shufflePosition"],
                )?;
                e.get("context")
                    .map_or(Ok(()), crate::playback::check_strict_play_context)?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Id;
    use serde_json::json;

    #[test]
    fn taken_response_tolerates_additive_play_context_fields() {
        let id = |b: u8| Id::from_bytes([b; 16]);
        let wire = json!({
            "type": "taken",
            "snapshot": {
                "entries": [{
                    "entryId": QueueEntryId::from(id(1)),
                    "trackId": TrackId::from(id(2)),
                    "context": {
                        "type": "query",
                        "futureNote": "v17",
                    },
                    "shufflePosition": null,
                }],
                "entryId": QueueEntryId::from(id(1)),
                "positionMs": 12_000,
                "playing": true,
                "shuffle": false,
                "repeat": "off",
                "observationId": null,
                "listenerId": null,
                "queueRevision": 3,
            }
        });
        let taken: HandoffResult = serde_json::from_value(wire).unwrap();
        match taken {
            HandoffResult::Taken { snapshot } => {
                assert_eq!(snapshot.entries[0].context, PlayContext::Query);
            }
            other => panic!("expected Taken, got {other:?}"),
        }
    }

    #[test]
    fn load_params_rejects_unknown_fields_in_snapshot_entry_context() {
        let id = |b: u8| Id::from_bytes([b; 16]);
        let wire = json!({
            "type": "load",
            "movement": {
                "commandId": CommandId::from(id(1)),
                "fromPlayerId": PlayerId::from(id(2)),
                "toPlayerId": PlayerId::from(id(3)),
                "entryId": QueueEntryId::from(id(4)),
            },
            "handoffId": HandoffId::from(id(5)),
            "snapshot": {
                "entries": [{
                    "entryId": QueueEntryId::from(id(4)),
                    "trackId": TrackId::from(id(6)),
                    "context": {
                        "type": "query",
                        "futureNote": "v17",
                    },
                    "shufflePosition": null,
                }],
                "entryId": QueueEntryId::from(id(4)),
                "positionMs": 12_000,
                "playing": true,
                "shuffle": false,
                "repeat": "off",
                "observationId": null,
                "listenerId": null,
                "queueRevision": 3,
            }
        });
        let err = serde_json::from_value::<LinkHandoffParams>(wire).unwrap_err();
        assert!(err.to_string().contains("futureNote"), "{err}");
    }

    #[test]
    fn load_params_accepts_omitted_and_null_snapshot() {
        let id = |b: u8| Id::from_bytes([b; 16]);
        let movement = json!({
            "commandId": CommandId::from(id(1)),
            "fromPlayerId": PlayerId::from(id(2)),
            "toPlayerId": PlayerId::from(id(3)),
            "entryId": QueueEntryId::from(id(4)),
        });
        for wire in [
            json!({
                "type": "load",
                "movement": movement,
                "handoffId": HandoffId::from(id(5)),
            }),
            json!({
                "type": "load",
                "movement": movement,
                "handoffId": HandoffId::from(id(5)),
                "snapshot": null,
            }),
        ] {
            let decoded: LinkHandoffParams = serde_json::from_value(wire).unwrap();
            assert!(matches!(
                decoded,
                LinkHandoffParams::Load { snapshot: None, .. }
            ));
        }
    }
}
