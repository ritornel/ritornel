//! Resolves a controller's query before a request leaves its hub via
//! `player.loadTracks`. See "Routing playback and queue calls" in
//! docs/internals/contract.md.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ritornel_contract::methods::{Method, PlaybackPlay, PlayerLoadTracks, QueueEdit};
use ritornel_contract::{
    ErrorCode, Frame, Id, LoadTracksAction, PlayContext, PlaySource, PlayerLoadTracksParams,
    QueueEditParams, Request, RequestId, RpcError,
};
use ritornel_engine::{Fingerprint, ListError, playback::Catalog};
use serde_json::Value;

use super::lists::list_error;
use super::playback::{MAX_QUERY_FROM_HUB, PLAYBACK_QUERY_SESSION_CLOSED_REASON, refused};
use super::{Core, MAX_MESSAGE_BYTES, fingerprint, lock, read_params};

const REWRITE_TTL: Duration = Duration::from_secs(3 * 60);
const MAX_REWRITES: usize = 32;
const REWRITE_BYTES: usize = 2 * MAX_MESSAGE_BYTES;

#[derive(Debug)]
struct Rewrite {
    player: Id,
    key: Id,
    original: Fingerprint,
    method: &'static str,
    params: Box<str>,
    created: Instant,
}

/// A hub caches its rewritten hub-to-satellite calls across session reconnects
/// so retries return the exact resolved `player.loadTracks` payload without
/// drift. Only the written params are kept, with bounds on both their total
/// bytes and entry count.
#[derive(Debug, Default)]
pub(crate) struct Rewrites(VecDeque<Rewrite>);

impl Rewrites {
    fn get(
        &mut self,
        player: Id,
        key: Id,
        original: Fingerprint,
        now: Instant,
    ) -> Result<Option<(&'static str, Value)>, RpcError> {
        self.0
            .retain(|r| now.duration_since(r.created) < REWRITE_TTL);
        let Some(saved) = self.0.iter().find(|r| r.player == player && r.key == key) else {
            return Ok(None);
        };
        if saved.original != original {
            return Err(RpcError::new(
                ErrorCode::IdempotencyMismatch,
                "this idempotency key was used before with other params",
            ));
        }
        serde_json::from_str(&saved.params)
            .map(|value| Some((saved.method, value)))
            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))
    }

    fn insert(&mut self, rewrite: Rewrite) {
        let mut bytes = rewrite.params.len() + self.0.iter().map(|r| r.params.len()).sum::<usize>();
        while self.0.len() >= MAX_REWRITES || bytes > REWRITE_BYTES {
            let Some(oldest) = self.0.pop_front() else {
                break;
            };
            bytes -= oldest.params.len();
        }
        self.0.push_back(rewrite);
    }
}

/// Reserve room for the whole JSON-RPC envelope, including the longest
/// request ID the presence session can assign after the rewrite.
fn written_params(method: &str, params: &Value) -> Result<Box<str>, RpcError> {
    let envelope = Frame::Request(Request {
        id: RequestId::Number(i64::MAX),
        method: method.into(),
        params: Some(Value::Null),
    })
    .encode();
    let written = params.to_string().into_boxed_str();
    if written.len() + envelope.len() - "null".len() > MAX_MESSAGE_BYTES {
        return Err(RpcError::new(
            ErrorCode::Invalid,
            "the routed player call exceeds the message size limit",
        ));
    }
    Ok(written)
}

impl Core {
    pub(super) fn prepare_player_call(
        &self,
        target: Id,
        method: &'static str,
        params: Option<Value>,
    ) -> Result<(&'static str, Option<Value>, Option<RpcError>), RpcError> {
        let (key, source, context, action, original) = match method {
            PlaybackPlay::NAME => {
                self.require_online_player(target)?;
                let p = read_params::<PlaybackPlay>(params.clone())?;
                let original = fingerprint::<PlaybackPlay>(&p)?;
                (
                    p.command_id,
                    p.source,
                    p.context,
                    LoadTracksAction::Play {
                        start: p.start,
                        shuffle: p.shuffle,
                    },
                    original,
                )
            }
            QueueEdit::NAME => {
                let edit = read_params::<QueueEdit>(params.clone())?;
                let QueueEditParams::Add(p) = &edit else {
                    return Ok((method, params, None));
                };
                self.require_online_player(target)?;
                let original = fingerprint::<QueueEdit>(&edit)?;
                (
                    p.command_id,
                    p.source.clone(),
                    p.context,
                    LoadTracksAction::Add {
                        place: p.place,
                        expected_revision: p.expected_revision,
                        play_if_empty: p.play_if_empty,
                    },
                    original,
                )
            }
            _ => return Ok((method, params, None)),
        };
        if let Some((saved_method, saved)) =
            lock(&self.rewrites).get(target, key.into(), original, Instant::now())?
        {
            return Ok((saved_method, Some(saved), None));
        }
        let fingerprint_hex = ritornel_contract::hex::encode(original.as_bytes());
        let prepared = match source {
            PlaySource::Query {
                collection,
                sort,
                filter,
                text,
                start_track_id,
            } => {
                if let LoadTracksAction::Play { start: Some(_), .. } = action
                    && start_track_id.is_some()
                {
                    return Err(RpcError::new(
                        ErrorCode::Invalid,
                        "specify either start or startTrackId, not both",
                    ));
                }
                let resolved = self
                    .with_stores(|stores| {
                        let library =
                            stores.library_read().as_ref().cloned().ok_or_else(|| {
                                list_error(ritornel_engine::Error::NoLibrary.into())
                            })?;
                        Ok::<_, RpcError>(library.resolve_playback_query(
                            collection,
                            sort,
                            filter.as_ref(),
                            text.as_deref(),
                            start_track_id,
                        ))
                    })
                    .ok_or_else(|| {
                        RpcError::new(ErrorCode::Unavailable, "the server is stopping")
                    })??;
                match resolved {
                    Ok((tracks, _)) if tracks.len() > MAX_QUERY_FROM_HUB => {
                        let too_many = RpcError::new(
                            ErrorCode::Invalid,
                            format!("a remote player accepts at most {MAX_QUERY_FROM_HUB} tracks"),
                        );
                        return Ok((method, params, Some(too_many)));
                    }
                    Ok((tracks, query_start)) => {
                        let track_ids = tracks.into_iter().map(Into::into).collect();
                        let load_action = match action {
                            LoadTracksAction::Play { start, shuffle } => LoadTracksAction::Play {
                                start: query_start
                                    .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
                                    .or(start),
                                shuffle,
                            },
                            add @ LoadTracksAction::Add { .. } => add,
                        };
                        let load_params = PlayerLoadTracksParams {
                            command_id: key,
                            track_ids,
                            context: context.unwrap_or(PlayContext::Query),
                            action: load_action,
                            command_fingerprint: Some(fingerprint_hex),
                        };
                        let value = serde_json::to_value(&load_params)
                            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
                        (
                            PlayerLoadTracks::NAME,
                            Some(value.clone()),
                            Some(written_params(PlayerLoadTracks::NAME, &value)?),
                        )
                    }
                    // On `NotFound` or `HistoryRebuilding` after cache eviction
                    // (e.g. `startTrackId` retired or history rebuild started),
                    // let the satellite check its stored receipt first before
                    // returning the hub error.
                    Err(
                        err @ (ListError::NotFound(_)
                        | ListError::Engine(ritornel_engine::Error::HistoryRebuilding)),
                    ) => {
                        return Ok((method, params, Some(list_error(err))));
                    }
                    Err(error) => return Err(list_error(error)),
                }
            }
            PlaySource::Tracks { track_ids } => {
                let ids: Vec<Id> = track_ids.iter().map(|&id| id.into()).collect();
                // If all tracks exist in the hub library, pre-certify via `player.loadTracks`.
                let all_known = self
                    .with_library(|_, library| library.unknown_appearance(&ids))
                    .transpose()
                    .map_err(refused)?
                    == Some(None);
                if all_known {
                    let load_params = PlayerLoadTracksParams {
                        command_id: key,
                        track_ids,
                        context: context.unwrap_or(PlayContext::Manual),
                        action,
                        command_fingerprint: Some(fingerprint_hex),
                    };
                    let value = serde_json::to_value(&load_params)
                        .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
                    (
                        PlayerLoadTracks::NAME,
                        Some(value.clone()),
                        Some(written_params(PlayerLoadTracks::NAME, &value)?),
                    )
                } else {
                    let cached = params
                        .as_ref()
                        .map(|value| written_params(method, value))
                        .transpose()?;
                    (method, params, cached)
                }
            }
            PlaySource::Release { .. } => return Ok((method, params, None)),
        };
        let (routed_method, routed_params, to_cache) = prepared;
        if let Some(encoded) = to_cache {
            let mut rewrites = lock(&self.rewrites);
            if let Some((saved_method, saved)) =
                rewrites.get(target, key.into(), original, Instant::now())?
            {
                return Ok((saved_method, Some(saved), None));
            }
            rewrites.insert(Rewrite {
                player: target,
                key: key.into(),
                original,
                method: routed_method,
                params: encoded,
                created: Instant::now(),
            });
        }
        Ok((routed_method, routed_params, None))
    }
}

pub(super) fn is_query_session_closed_fallback(err: &RpcError) -> bool {
    err.data.code == ErrorCode::Unavailable
        && err.data.details.get("reason").and_then(Value::as_str)
            == Some(PLAYBACK_QUERY_SESSION_CLOSED_REASON)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ritornel_contract::TrackId;

    fn id(byte: u8) -> Id {
        Id::from_bytes([byte; 16])
    }

    #[test]
    fn rewrites_expire_and_evict_the_oldest_at_either_bound() {
        let now = Instant::now();
        let original = Fingerprint::of("queue.edit", b"query");
        let rewrite = |key, size| Rewrite {
            player: id(1),
            key: id(key),
            original,
            method: PlayerLoadTracks::NAME,
            params: serde_json::json!("a".repeat(size)).to_string().into(),
            created: now,
        };
        let mut saved = Rewrites::default();
        for key in 0..=MAX_REWRITES {
            saved.insert(rewrite(key as u8, 1));
        }
        assert_eq!(saved.get(id(1), id(0), original, now).unwrap(), None);
        assert_eq!(
            saved.get(id(1), id(1), original, now).unwrap(),
            Some((PlayerLoadTracks::NAME, serde_json::json!("a")))
        );
        assert_eq!(saved.get(id(2), id(1), original, now).unwrap(), None);

        for key in [40, 41, 42] {
            saved.insert(rewrite(key, MAX_MESSAGE_BYTES - 100));
        }
        assert_eq!(saved.0.len(), 2);
        assert_eq!(saved.get(id(1), id(40), original, now).unwrap(), None);
        assert_eq!(
            saved
                .get(id(1), id(41), original, now + REWRITE_TTL)
                .unwrap(),
            None
        );
        assert!(saved.0.is_empty());
    }

    #[test]
    fn twenty_thousand_ids_fit_and_the_envelope_counts_toward_the_limit() {
        let params = serde_json::to_value(PlayerLoadTracksParams {
            command_id: id(1).into(),
            track_ids: vec![TrackId::from(id(2)); MAX_QUERY_FROM_HUB],
            context: PlayContext::Query,
            action: LoadTracksAction::Play {
                start: None,
                shuffle: None,
            },
            command_fingerprint: None,
        })
        .unwrap();
        assert!(written_params(PlayerLoadTracks::NAME, &params).is_ok());
        let mut params = serde_json::json!({"extra":""});
        let envelope = |params: Value| {
            Frame::Request(Request {
                id: RequestId::Number(i64::MAX),
                method: QueueEdit::NAME.into(),
                params: Some(params),
            })
            .encode()
            .len()
        };
        let padding = MAX_MESSAGE_BYTES - envelope(params.clone());
        params["extra"] = serde_json::json!("x".repeat(padding));
        assert!(written_params(QueueEdit::NAME, &params).is_ok());
        params["extra"] = serde_json::json!("x".repeat(padding + 1));
        assert_eq!(
            written_params(QueueEdit::NAME, &params).unwrap_err().kind(),
            ErrorCode::Invalid
        );
    }
}
