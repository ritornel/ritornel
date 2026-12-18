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

    /// Stops and joins the media-key worker while leaving the platform session
    /// thread alone (used on macOS, where the session thread waits on the main
    /// run loop).
    pub(crate) fn stop_media_keys(&self) {
        if let Some(session) = self.media_session() {
            session.stop_keys();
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
            if let Some(path) = self.covers.cached_path(art, COVER_SIZE) {
                return Some(path);
            }
            self.covers
                .render(library, server, art, COVER_SIZE)
                .map_err(|error| warn!(%error, "no cover for Now Playing"))
                .ok()?;
            self.covers.cached_path(art, COVER_SIZE)
        });
        made.unwrap_or_else(|| self.covers.cached_path(track.art?, COVER_SIZE))
    }

    /// On a satellite, has the hub send a cover for Now Playing. Says
    /// whether it is there.
    pub(crate) async fn now_playing_cover_from_hub(&self, uplink: &Arc<Uplink>, art: Id) -> bool {
        let Ok(_) = self.cover_from_hub(uplink, art, COVER_SIZE).await else {
            return false;
        };
        tokio::fs::read(self.covers.path(art, COVER_SIZE))
            .await
            .is_ok_and(|bytes| ritornel_engine::covers::Covers::is_complete_jpeg(&bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_playing_cover_rejects_truncated_cached_file_without_library() {
        let (core, _scratch) = crate::testing::core();
        let art = Id::from_bytes([7; 16]);
        let path = core.covers.path(art, COVER_SIZE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut track = TrackDisplay::new(Id::from_bytes([1; 16]));
        track.art = Some(art);

        std::fs::write(&path, b"\xff\xd8truncated").unwrap();
        assert_eq!(core.now_playing_cover(&track), None);

        std::fs::write(&path, b"\xff\xd8complete\xff\xd9").unwrap();
        assert_eq!(core.now_playing_cover(&track), Some(path));
    }

    #[test]
    fn now_playing_cover_rerenders_truncated_cached_file_with_library() {
        use ritornel_engine::{
            LibraryStore, OsEntropy, ServerStore, SystemClock, WriteRequest,
            invent::{self, Plan},
        };
        let scratch = crate::testing::Scratch::new();
        let dir = crate::data_dir::DataDir::prepare(scratch.path().join("data")).unwrap();
        let clock: Arc<dyn ritornel_engine::Clock> = Arc::new(SystemClock);
        let entropy: Arc<dyn ritornel_engine::Entropy> = Arc::new(OsEntropy);
        let servers =
            ServerStore::open_in_memory(Arc::clone(&clock), Arc::clone(&entropy)).unwrap();
        let (identity, issued) = servers.ensure_identity("hub").unwrap();
        let (_, verifier) = crate::credential::ensure(&servers, &dir.credential(), issued).unwrap();
        let request = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (library, _) = LibraryStore::create(
            &dir.private_library_db().unwrap(),
            &identity,
            request,
            |_| String::new(),
            Arc::clone(&clock),
            Arc::clone(&entropy),
        )
        .unwrap();
        servers.claim_library(library.library_id()).unwrap();
        let identity = servers.identity().unwrap().unwrap();
        let plan = Plan {
            albums: 2,
            seed: 1,
            root: scratch.path().join("invented"),
            now_ms: clock.now_ms(),
            cover_sides: (128, 128),
        };
        invent::seed(&library, &servers, &plan, |_, _| {}).unwrap();
        let core = crate::dispatch::Core::new(
            crate::dispatch::OpenedStores::new(servers, Some(library)),
            &identity,
            &dir,
            verifier,
            clock,
            entropy,
            crate::dispatch::CoreServices::default(),
        )
        .unwrap();

        let (appearance, art) = core
            .with_library(|_, library| {
                library
                    .read(|conn| {
                        let (app, img): ([u8; 16], [u8; 16]) = conn.query_row(
                            "SELECT ta.public_uuid, p.public_uuid
                             FROM track ta
                             JOIN release r ON r.id = ta.release_id
                             JOIN image p ON p.id = r.display_image_id
                             LIMIT 1",
                            [],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )?;
                        Ok((Id::from_bytes(app), Id::from_bytes(img)))
                    })
                    .unwrap()
            })
            .unwrap();

        let path = core.covers.path(art, COVER_SIZE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"\xff\xd8truncated").unwrap();

        let track = TrackDisplay::new(appearance);
        let returned = core.now_playing_cover(&track).expect("re-rendered cover");
        assert_eq!(returned, path);
        let bytes = std::fs::read(&returned).unwrap();
        assert!(ritornel_engine::covers::Covers::is_complete_jpeg(&bytes));
    }
}
