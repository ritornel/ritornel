//! What the system's media session asks of the player and shows of it.
//! A key takes the path a contract call takes, with a command ID of its
//! own, and goes to the player the session shows (`media_target`). See "OS
//! integration" in docs/internals/playback.md.

use std::path::PathBuf;
use std::sync::Arc;

use ritornel_contract::methods::{
    PlaybackGet, PlaybackPause, PlaybackResume, PlaybackSeek, PlaybackSet, PlaybackSkip,
};
use ritornel_contract::{
    Id, PlaybackCommandParams, PlaybackGetParams, PlaybackSeekParams, PlaybackSetParams,
    PlaybackSkipParams, PlaybackStatus, RpcError, SkipDirection,
};
use ritornel_playback::{TrackDisplay, track_art};
use tracing::warn;

use super::{Core, lock};
use crate::media_session::{Key, MediaSession};
use crate::uplink::Uplink;

/// The size of the cover Now Playing is given.
const COVER_SIZE: u32 = 512;

impl Core {
    /// Shows the player's state in `session` from now on.
    pub(crate) fn attach_media_session(&self, session: MediaSession) {
        lock(&self.media_session).get_or_insert_with(|| Arc::new(session));
    }

    /// Returns the attached media session handle, if any.
    pub(super) fn media_session(&self) -> Option<Arc<MediaSession>> {
        lock(&self.media_session).clone()
    }

    /// Takes the media session off the system, if the server has one.
    pub(crate) fn stop_media_session(&self) {
        let session = lock(&self.media_session).take();
        if let Some(session) = session {
            session.stop();
        }
    }

    /// Shows or clears the local player's state, if the server has a media session.
    pub(super) fn show_in_media_session(&self, state: Option<&ritornel_playback::PlayerState>) {
        if let Some(session) = self.media_session() {
            session.show(state);
        }
    }

    /// Carries out a media key on the player the session shows. Play and
    /// pause name nothing, so a toggle becomes whichever the player's state
    /// asks for; the others act on the entry the player is on, but for a
    /// seek or a next that names its own, which the player ignores once it
    /// has moved on from it.
    pub(crate) fn media_key(&self, key: Key) {
        let _guard = self.enter_in_flight();
        let Some(player) = self.media_key_target() else {
            return;
        };
        if let Err(error) = self.press(key, player) {
            warn!(?key, %error, "a media key could not be carried out");
        }
    }

    fn press(&self, key: Key, player: Option<Id>) -> Result<(), RpcError> {
        let state = self.ask::<PlaybackGet>(
            player,
            &PlaybackGetParams {
                player_id: player.map(Into::into),
            },
        )?;
        if self.is_stopping() {
            return Ok(());
        }
        let idempotency_key = ritornel_engine::new_id(self.clock.now_ms(), &*self.entropy)
            .map_err(super::playback::refused)?;
        let command = PlaybackCommandParams {
            player_id: player.map(Into::into),
            command_id: idempotency_key.into(),
        };
        // Buffering is about to play, so the toggle pauses it.
        let playing = matches!(
            state.status,
            PlaybackStatus::Playing | PlaybackStatus::Buffering
        );
        match (key, state.entry_id.map(Id::from)) {
            (Key::Toggle, _) if playing => self.ask::<PlaybackPause>(player, &command),
            (Key::Toggle | Key::Play, _) => self.ask::<PlaybackResume>(player, &command),
            (Key::Pause, _) => self.ask::<PlaybackPause>(player, &command),
            (Key::Volume(volume), _) => self.ask::<PlaybackSet>(
                player,
                &PlaybackSetParams {
                    player_id: player.map(Into::into),
                    command_id: idempotency_key.into(),
                    volume: Some(volume),
                    muted: Some(false),
                    shuffle: None,
                    repeat: None,
                },
            ),
            (Key::NextFrom(from_entry_id), _)
            | (Key::Next | Key::Previous, Some(from_entry_id)) => self.ask::<PlaybackSkip>(
                player,
                &PlaybackSkipParams {
                    player_id: player.map(Into::into),
                    command_id: idempotency_key.into(),
                    from_entry_id: from_entry_id.into(),
                    direction: if key == Key::Previous {
                        SkipDirection::Previous
                    } else {
                        SkipDirection::Next
                    },
                },
            ),
            (Key::Seek(position_ms), Some(entry_id))
            | (
                Key::SeekIn {
                    entry: entry_id,
                    position_ms,
                },
                _,
            ) => self.ask::<PlaybackSeek>(
                player,
                &PlaybackSeekParams {
                    player_id: player.map(Into::into),
                    command_id: idempotency_key.into(),
                    entry_id: entry_id.into(),
                    position_ms,
                },
            ),
            (_, None) => return Ok(()),
        }
        .map(|_| ())
    }

    /// The cover of the release a track is on, as a file for Now Playing,
    /// made in the cover cache if it is not there yet. A satellite has only
    /// those its hub has sent.
    pub(crate) fn now_playing_cover(&self, track: &TrackDisplay) -> Option<PathBuf> {
        let made = self.with_library(|server, library| {
            let art = track_art(library, track.appearance).ok()??;
            let path = self.covers.path(art, COVER_SIZE);
            if !path.exists() {
                self.covers
                    .render(library, server, art, COVER_SIZE)
                    .map_err(|error| warn!(%error, "no cover for Now Playing"))
                    .ok()?;
            }
            Some(path)
        });
        made.unwrap_or_else(|| {
            let path = self.covers.path(track.art?, COVER_SIZE);
            path.exists().then_some(path)
        })
    }

    /// On a satellite, has the hub send a cover for Now Playing. Says
    /// whether it is there.
    pub(crate) async fn now_playing_cover_from_hub(&self, uplink: &Arc<Uplink>, art: Id) -> bool {
        self.cover_from_hub(uplink, art, COVER_SIZE).await.is_ok()
            && self.covers.path(art, COVER_SIZE).exists()
    }
}
