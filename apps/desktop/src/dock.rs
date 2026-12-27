//! macOS Dock integration: the right-click Dock menu showing what is playing
//! and letting the listener control playback and star ratings without opening
//! the window.
//!
//! Menu construction and action dispatch live here as plain Rust over
//! [`crate::platform::MenuItem`] so every state, rating checkmark, and action
//! is tested directly without touching the real Dock. AppKit wiring lives in
//! `platform/mac.rs` and `platform/mac_menu.rs`; other systems ignore the hook.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{App, Entity};
use ritornel_contract::{Id, SkipDirection};
use unicode_segmentation::UnicodeSegmentation;

use crate::menu::rating_choices;
use crate::platform::{self, MenuItem};
use crate::player::Player;

/// Maximum graphemes for a disabled Now Playing line so long tags stay compact.
const MAX_LINE_GRAPHEMES: usize = 60;

/// What is playing, as the Dock menu reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DockTrack {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub recording: Option<Id>,
    /// The listener's own rating (0..=100), including optimistic edits.
    pub rating: Option<u32>,
    pub loved: bool,
}

/// Snapshot of playback state kept in sync with [`Player`] so AppKit's
/// `applicationDockMenu:` builds a fresh menu on demand without borrowing GPUI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DockState {
    pub entry: Option<Id>,
    pub generation: u64,
    pub playing: bool,
    pub reachable: bool,
    pub can_rate: bool,
    pub track: Option<DockTrack>,
}

impl DockState {
    /// Captures the player's current state for the Dock menu. Matches
    /// [`Player::on`] so an entry retained after end-of-queue still offers Play.
    pub(crate) fn from_player(player: &Player) -> Self {
        let Some(state) = player.state.as_ref() else {
            return Self::default();
        };
        let Some(entry) = state.entry_id.map(Into::into) else {
            return Self::default();
        };
        let track = state.track.as_ref().map(|track| {
            let recording = track.recording_id.map(Into::into);
            let rating = recording
                .map(|id| player.own(id, track.rating, None))
                .unwrap_or(track.rating);
            DockTrack {
                title: track.title.clone(),
                artist: track.artist.clone(),
                recording,
                rating,
                loved: track.loved,
            }
        });
        Self {
            entry: Some(entry),
            generation: player.generation(),
            playing: player.playing(),
            reachable: !player.out_of_reach,
            can_rate: player.can_rate(),
            track,
        }
    }
}

/// What choosing a Dock menu item asks of [`Player`]. Transport choices capture
/// the intended Play/Pause operation alongside the displayed entry and player
/// generation so a stale menu cannot invert state or skip a different track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DockAction {
    Play { entry: Id, generation: u64 },
    Pause { entry: Id, generation: u64 },
    Next { entry: Id, generation: u64 },
    Previous { entry: Id, generation: u64 },
    Rate { recording: Id, rating: Option<u32> },
}

/// Collapses control characters and excess whitespace into single spaces and
/// truncates at [`MAX_LINE_GRAPHEMES`] on a grapheme boundary.
fn display_line(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut graphemes = collapsed.graphemes(true);
    let prefix: String = graphemes.by_ref().take(MAX_LINE_GRAPHEMES - 1).collect();
    let Some(last) = graphemes.next() else {
        return Some(prefix);
    };
    if graphemes.next().is_none() {
        let mut exact = prefix;
        exact.push_str(last);
        Some(exact)
    } else {
        let mut trimmed = prefix.trim_end().to_owned();
        trimmed.push('…');
        Some(trimmed)
    }
}

/// Builds the Dock menu items and the parallel action table indexed by
/// [`MenuItem::Action`] tag order. Returns empty vectors when nothing is loaded
/// so macOS shows only its standard Dock items.
pub(crate) fn build_menu(state: &DockState) -> (Vec<MenuItem>, Vec<Option<DockAction>>) {
    let Some(entry) = state.entry else {
        return (Vec::new(), Vec::new());
    };
    let generation = state.generation;
    let mut items = Vec::new();
    let mut actions = Vec::new();
    if let Some(track) = &state.track {
        let title = display_line(track.title.as_deref()).unwrap_or_else(|| "Untitled".to_owned());
        items.push(MenuItem::Action {
            title,
            enabled: false,
            checked: false,
        });
        actions.push(None);
        if let Some(artist) = display_line(track.artist.as_deref()) {
            items.push(MenuItem::Action {
                title: artist,
                enabled: false,
                checked: false,
            });
            actions.push(None);
        }
        items.push(MenuItem::Separator);
    }
    let (play_label, transport_action) = if state.playing {
        ("Pause", DockAction::Pause { entry, generation })
    } else {
        ("Play", DockAction::Play { entry, generation })
    };
    items.push(MenuItem::Action {
        title: play_label.to_owned(),
        enabled: state.reachable,
        checked: false,
    });
    actions.push(Some(transport_action));
    items.push(MenuItem::Action {
        title: "Next".to_owned(),
        enabled: state.reachable,
        checked: false,
    });
    actions.push(Some(DockAction::Next { entry, generation }));
    items.push(MenuItem::Action {
        title: "Previous".to_owned(),
        enabled: state.reachable,
        checked: false,
    });
    actions.push(Some(DockAction::Previous { entry, generation }));
    if state.can_rate
        && let Some(track) = &state.track
        && let Some(recording) = track.recording
    {
        let [stars @ .., none] = rating_choices(track.rating, track.loved);
        let mut rating_items = Vec::with_capacity(7);
        for (title, rating, checked) in stars {
            rating_items.push(MenuItem::Action {
                title: title.to_owned(),
                enabled: true,
                checked,
            });
            actions.push(Some(DockAction::Rate { recording, rating }));
        }
        rating_items.push(MenuItem::Separator);
        let (title, rating, checked) = none;
        rating_items.push(MenuItem::Action {
            title: title.to_owned(),
            enabled: true,
            checked,
        });
        actions.push(Some(DockAction::Rate { recording, rating }));
        items.push(MenuItem::Separator);
        items.push(MenuItem::Submenu {
            title: "Rating".to_owned(),
            items: rating_items,
        });
    }
    (items, actions)
}

/// Whether a transport action captured from an open Dock menu still targets the
/// same player generation and entry, and the place is reachable.
fn transport_matches(player: &Player, entry: Id, generation: u64) -> bool {
    let current = player
        .state
        .as_ref()
        .and_then(|state| state.entry_id)
        .map(Id::from);
    !player.out_of_reach && player.generation() == generation && current == Some(entry)
}

/// Applies a Dock menu choice to [`Player`]. Transport calls verify that the
/// displayed entry, player generation, reachability, and Play/Pause direction
/// still match; ratings go through [`Player::rate`], the same path as the
/// player bar's stars. Returns `true` when the action was dispatched.
pub(crate) fn apply_action(action: DockAction, player: &Entity<Player>, cx: &mut App) -> bool {
    player.update(cx, |player, cx| match action {
        DockAction::Play { entry, generation } => {
            if transport_matches(player, entry, generation) && !player.playing() {
                player.toggle(cx);
                true
            } else {
                false
            }
        }
        DockAction::Pause { entry, generation } => {
            if transport_matches(player, entry, generation) && player.playing() {
                player.toggle(cx);
                true
            } else {
                false
            }
        }
        DockAction::Next { entry, generation } => {
            if transport_matches(player, entry, generation) {
                player.skip(SkipDirection::Next, cx);
                true
            } else {
                false
            }
        }
        DockAction::Previous { entry, generation } => {
            if transport_matches(player, entry, generation) {
                player.skip(SkipDirection::Previous, cx);
                true
            } else {
                false
            }
        }
        DockAction::Rate { recording, rating } => {
            if player.can_rate() {
                player.rate(recording, rating, cx);
                true
            } else {
                false
            }
        }
    })
}

/// Connects the platform's Dock menu hook to `player` for the app's lifetime.
pub(crate) fn install(player: Entity<Player>, cx: &mut App) {
    if !platform::HAS_DOCK {
        return;
    }
    let state = Rc::new(RefCell::new(DockState::from_player(player.read(cx))));
    let observed = Rc::clone(&state);
    cx.observe(&player, move |player, cx| {
        *observed.borrow_mut() = DockState::from_player(player.read(cx));
    })
    .detach();

    let active_actions: Rc<RefCell<Vec<Option<DockAction>>>> = Rc::default();
    let build_actions = Rc::clone(&active_actions);
    let choose_actions = Rc::clone(&active_actions);
    let async_app = cx.to_async();
    platform::install_dock_menu(
        move || {
            let (items, actions) = build_menu(&state.borrow());
            *build_actions.borrow_mut() = actions;
            items
        },
        move |index| {
            let action = choose_actions.borrow().get(index).copied().flatten();
            let Some(action) = action else {
                return;
            };
            let player = player.clone();
            async_app
                .spawn(async move |cx| {
                    cx.update(|cx| {
                        apply_action(action, &player, cx);
                    });
                })
                .detach();
        },
    );
}

#[cfg(test)]
mod tests {
    use gpui::AppContext as _;
    use ritornel_contract::{
        Event, PlaybackEvent, PlaybackState, PlaybackStatus, QueueEntryId, RecordingId, TrackId,
        TrackSummary,
    };

    use super::*;
    use crate::link::LinkEvent;

    fn sample_id(byte: u8) -> Id {
        Id::from_bytes([byte; 16])
    }

    fn playing_state(rating: Option<u32>, loved: bool) -> DockState {
        DockState {
            entry: Some(sample_id(5)),
            generation: 2,
            playing: true,
            reachable: true,
            can_rate: true,
            track: Some(DockTrack {
                title: Some("Quiet Harbor".to_owned()),
                artist: Some("The Paper Boats".to_owned()),
                recording: Some(sample_id(7)),
                rating,
                loved,
            }),
        }
    }

    fn rating_items(items: &[MenuItem]) -> Option<&[MenuItem]> {
        items.iter().find_map(|item| match item {
            MenuItem::Submenu { title, items } if title == "Rating" => Some(items.as_slice()),
            _ => None,
        })
    }

    fn checked_ratings(items: &[MenuItem]) -> Vec<String> {
        rating_items(items)
            .into_iter()
            .flatten()
            .filter_map(|item| match item {
                MenuItem::Action {
                    title,
                    checked: true,
                    ..
                } => Some(title.clone()),
                _ => None,
            })
            .collect()
    }

    fn flattened_actions(items: &[MenuItem]) -> Vec<(String, bool, bool)> {
        let mut out = Vec::new();
        for item in items {
            match item {
                MenuItem::Separator => {}
                MenuItem::Action {
                    title,
                    enabled,
                    checked,
                } => out.push((title.clone(), *enabled, *checked)),
                MenuItem::Submenu { items, .. } => out.extend(flattened_actions(items)),
            }
        }
        out
    }

    #[test]
    fn empty_state_produces_no_dock_menu() {
        let (items, actions) = build_menu(&DockState::default());
        assert!(items.is_empty());
        assert!(actions.is_empty());
    }

    #[test]
    fn playing_state_shows_title_artist_pause_skip_and_rating() {
        let state = playing_state(Some(80), false);
        let (items, actions) = build_menu(&state);
        assert_eq!(flattened_actions(&items).len(), actions.len());
        assert_eq!(
            items.first(),
            Some(&MenuItem::Action {
                title: "Quiet Harbor".to_owned(),
                enabled: false,
                checked: false,
            })
        );
        assert_eq!(
            items.get(1),
            Some(&MenuItem::Action {
                title: "The Paper Boats".to_owned(),
                enabled: false,
                checked: false,
            })
        );
        assert_eq!(items.get(2), Some(&MenuItem::Separator));
        assert_eq!(
            items.get(3),
            Some(&MenuItem::Action {
                title: "Pause".to_owned(),
                enabled: true,
                checked: false,
            })
        );
        assert_eq!(
            items.get(4),
            Some(&MenuItem::Action {
                title: "Next".to_owned(),
                enabled: true,
                checked: false,
            })
        );
        assert_eq!(
            items.get(5),
            Some(&MenuItem::Action {
                title: "Previous".to_owned(),
                enabled: true,
                checked: false,
            })
        );
        assert_eq!(items.get(6), Some(&MenuItem::Separator));
        assert_eq!(checked_ratings(&items), vec!["★★★★"]);

        // Action indices match flattened NSMenuItem tag order.
        let entry = sample_id(5);
        let rec = sample_id(7);
        assert_eq!(
            actions,
            vec![
                None,
                None,
                Some(DockAction::Pause {
                    entry,
                    generation: 2,
                }),
                Some(DockAction::Next {
                    entry,
                    generation: 2,
                }),
                Some(DockAction::Previous {
                    entry,
                    generation: 2,
                }),
                Some(DockAction::Rate {
                    recording: rec,
                    rating: Some(100),
                }),
                Some(DockAction::Rate {
                    recording: rec,
                    rating: Some(80),
                }),
                Some(DockAction::Rate {
                    recording: rec,
                    rating: Some(60),
                }),
                Some(DockAction::Rate {
                    recording: rec,
                    rating: Some(40),
                }),
                Some(DockAction::Rate {
                    recording: rec,
                    rating: Some(20),
                }),
                Some(DockAction::Rate {
                    recording: rec,
                    rating: None,
                }),
            ]
        );
    }

    #[test]
    fn paused_state_switches_pause_to_play() {
        let mut state = playing_state(None, false);
        state.playing = false;
        let (items, actions) = build_menu(&state);
        assert_eq!(
            items.get(3),
            Some(&MenuItem::Action {
                title: "Play".to_owned(),
                enabled: true,
                checked: false,
            })
        );
        assert_eq!(
            actions.get(2),
            Some(&Some(DockAction::Play {
                entry: sample_id(5),
                generation: 2,
            }))
        );
        assert_eq!(checked_ratings(&items), vec!["None"]);
    }

    #[test]
    fn rating_checkmarks_match_player_bar_including_lastfm_love() {
        assert_eq!(
            checked_ratings(&build_menu(&playing_state(None, false)).0),
            vec!["None"]
        );
        // A track loved on Last.fm with no rating of its own shows as five stars.
        assert_eq!(
            checked_ratings(&build_menu(&playing_state(None, true)).0),
            vec!["★★★★★"]
        );
        // An explicit 0/100 rating overrides love, matching stars_of.
        assert_eq!(
            checked_ratings(&build_menu(&playing_state(Some(0), true)).0),
            vec!["None"]
        );
        assert_eq!(
            checked_ratings(&build_menu(&playing_state(Some(20), false)).0),
            vec!["★"]
        );
        assert_eq!(
            checked_ratings(&build_menu(&playing_state(Some(40), false)).0),
            vec!["★★"]
        );
        assert_eq!(
            checked_ratings(&build_menu(&playing_state(Some(60), false)).0),
            vec!["★★★"]
        );
        assert_eq!(
            checked_ratings(&build_menu(&playing_state(Some(80), false)).0),
            vec!["★★★★"]
        );
        assert_eq!(
            checked_ratings(&build_menu(&playing_state(Some(100), false)).0),
            vec!["★★★★★"]
        );
    }

    #[test]
    fn missing_artist_and_recording_omit_blank_lines_and_rating_submenu() {
        let state = DockState {
            entry: Some(sample_id(5)),
            generation: 1,
            playing: true,
            reachable: true,
            can_rate: true,
            track: Some(DockTrack {
                title: None,
                artist: Some("   ".to_owned()),
                recording: None,
                rating: None,
                loved: false,
            }),
        };
        let (items, actions) = build_menu(&state);
        assert_eq!(flattened_actions(&items).len(), actions.len());
        assert_eq!(
            items,
            vec![
                MenuItem::Action {
                    title: "Untitled".to_owned(),
                    enabled: false,
                    checked: false,
                },
                MenuItem::Separator,
                MenuItem::Action {
                    title: "Pause".to_owned(),
                    enabled: true,
                    checked: false,
                },
                MenuItem::Action {
                    title: "Next".to_owned(),
                    enabled: true,
                    checked: false,
                },
                MenuItem::Action {
                    title: "Previous".to_owned(),
                    enabled: true,
                    checked: false,
                },
            ]
        );
    }

    #[test]
    fn unreachable_player_disables_transport_but_keeps_rating() {
        let mut state = playing_state(Some(60), false);
        state.reachable = false;
        let (items, _) = build_menu(&state);
        assert_eq!(
            items.get(3),
            Some(&MenuItem::Action {
                title: "Pause".to_owned(),
                enabled: false,
                checked: false,
            })
        );
        assert_eq!(
            items.get(4),
            Some(&MenuItem::Action {
                title: "Next".to_owned(),
                enabled: false,
                checked: false,
            })
        );
        assert_eq!(
            items.get(5),
            Some(&MenuItem::Action {
                title: "Previous".to_owned(),
                enabled: false,
                checked: false,
            })
        );
        assert!(rating_items(&items).is_some());
    }

    #[test]
    fn loaded_without_track_metadata_keeps_transport_without_now_playing_lines() {
        let state = DockState {
            entry: Some(sample_id(5)),
            generation: 1,
            playing: false,
            reachable: true,
            can_rate: true,
            track: None,
        };
        let (items, actions) = build_menu(&state);
        assert_eq!(flattened_actions(&items).len(), actions.len());
        assert_eq!(
            items,
            vec![
                MenuItem::Action {
                    title: "Play".to_owned(),
                    enabled: true,
                    checked: false,
                },
                MenuItem::Action {
                    title: "Next".to_owned(),
                    enabled: true,
                    checked: false,
                },
                MenuItem::Action {
                    title: "Previous".to_owned(),
                    enabled: true,
                    checked: false,
                },
            ]
        );
    }

    #[test]
    fn long_and_multiline_titles_collapse_and_truncate_on_grapheme_boundaries() {
        assert_eq!(
            display_line(Some("  First\n\tSecond  ")),
            Some("First Second".to_owned())
        );
        let sixty = "é".repeat(60);
        assert_eq!(display_line(Some(&sixty)), Some(sixty.clone()));
        let sixty_one = "é".repeat(61);
        let truncated = display_line(Some(&sixty_one)).unwrap_or_default();
        assert_eq!(truncated.graphemes(true).count(), 60);
        assert!(truncated.ends_with('…'));
    }

    fn playback_state(
        revision: u64,
        status: PlaybackStatus,
        entry: Option<Id>,
        track: Option<TrackSummary>,
    ) -> PlaybackState {
        let status_str = match status {
            PlaybackStatus::Stopped => "stopped",
            PlaybackStatus::Playing => "playing",
            PlaybackStatus::Paused => "paused",
            PlaybackStatus::Buffering => "buffering",
        };
        let mut state: PlaybackState = serde_json::from_value(serde_json::json!({
            "revision": revision,
            "status": status_str,
            "positionMs": 0,
            "durationMs": 180_000,
            "volume": 1.0,
            "muted": false,
            "shuffle": false,
            "repeat": "off",
            "queueRevision": 1,
            "queueLength": if entry.is_some() { 1 } else { 0 },
            "entryId": entry.map(QueueEntryId::from),
            "output": {"name": "null", "mode": "shared", "sampleRateHz": 44100, "channels": 2}
        }))
        .unwrap_or_else(|err| unreachable!("invented playback state parses: {err}"));
        state.track = track;
        state
    }

    fn summary(recording: Id, rating: Option<u32>, loved: bool) -> TrackSummary {
        TrackSummary {
            track_id: TrackId::from(sample_id(1)),
            recording_id: Some(RecordingId::from(recording)),
            release_id: None,
            title: Some("Northern Wind".to_owned()),
            artist: Some("Invented Ensemble".to_owned()),
            album: Some("Winter Sketches".to_owned()),
            disc_number: None,
            track_number: None,
            duration_ms: Some(180_000),
            image_id: None,
            rating,
            loved,
        }
    }

    fn emit_playback(
        link: &Entity<crate::link::Link>,
        revision: u64,
        status: PlaybackStatus,
        entry: Option<Id>,
        track: Option<TrackSummary>,
        cx: &mut gpui::TestAppContext,
    ) {
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                PlaybackEvent {
                    player_id: None,
                    state: playback_state(revision, status, entry, track),
                },
            ))));
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn dock_state_follows_player_transitions_optimistic_rating_and_rollback(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let _runtime = crate::net::rt().enter();
        let (send, calls) = tokio::sync::mpsc::channel::<String>(4);
        let (_answers, receive) = tokio::sync::mpsc::channel::<String>(4);
        drop(calls);
        let client = std::sync::Arc::new(ritornel_client::Client::over_memory(send, receive));
        let net = std::sync::Arc::new(crate::net::Net::test_session(
            client,
            ritornel_contract::ServerRole::Hub,
        ));
        let link = cx.update(crate::link::unlinked);
        let player = cx.new(|cx| Player::unheard(&link, cx));
        let entry = sample_id(10);
        let recording = sample_id(11);

        // Initial disconnected state is unloaded.
        let initial = player.read_with(cx, |p, _| DockState::from_player(p));
        assert!(initial.entry.is_none());

        link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(net)));

        // Playing loved track with no explicit rating shows 5 stars checked.
        emit_playback(
            &link,
            1,
            PlaybackStatus::Playing,
            Some(entry),
            Some(summary(recording, None, true)),
            cx,
        );
        let state = player.read_with(cx, |p, _| DockState::from_player(p));
        assert!(state.entry == Some(entry) && state.playing && state.reachable && state.can_rate);
        let (items, _) = build_menu(&state);
        assert_eq!(checked_ratings(&items), vec!["★★★★★"]);

        // Applying a rating action optimistically updates Player::own, then rolls
        // back to the saved rating when the closed-transport write fails.
        cx.update(|cx| {
            assert!(apply_action(
                DockAction::Rate {
                    recording,
                    rating: Some(60),
                },
                &player,
                cx,
            ));
            let optimistic = DockState::from_player(player.read(cx));
            assert_eq!(checked_ratings(&build_menu(&optimistic).0), vec!["★★★"]);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            let rolled_back = player.read_with(cx, |p, _| DockState::from_player(p));
            if checked_ratings(&build_menu(&rolled_back).0) == vec!["★★★★★"] {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "optimistic rating never rolled back"
            );
            std::thread::yield_now();
        }

        // Read-only session omits the Rating submenu and rejects Rate actions.
        let (ro_send, mut ro_calls) = tokio::sync::mpsc::channel::<String>(4);
        let (_ro_answers, ro_receive) = tokio::sync::mpsc::channel::<String>(4);
        let ro_client =
            std::sync::Arc::new(ritornel_client::Client::over_memory(ro_send, ro_receive));
        let mut ro_net =
            crate::net::Net::test_session(ro_client, ritornel_contract::ServerRole::Hub);
        ro_net.changes_library = false;
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Restated(std::sync::Arc::new(ro_net)));
        });
        let ro_state = player.read_with(cx, |p, _| DockState::from_player(p));
        assert!(!ro_state.can_rate);
        assert!(rating_items(&build_menu(&ro_state).0).is_none());
        cx.update(|cx| {
            assert!(!apply_action(
                DockAction::Rate {
                    recording,
                    rating: Some(60),
                },
                &player,
                cx,
            ));
        });
        cx.run_until_parked();
        assert!(ro_calls.try_recv().is_err());

        // Buffering still displays Pause.
        emit_playback(
            &link,
            2,
            PlaybackStatus::Buffering,
            Some(entry),
            Some(summary(recording, Some(60), false)),
            cx,
        );
        let buffering = player.read_with(cx, |p, _| DockState::from_player(p));
        assert!(buffering.entry == Some(entry) && buffering.playing);

        // Stopped with a retained entry still offers Play, matching the bar.
        emit_playback(
            &link,
            3,
            PlaybackStatus::Stopped,
            Some(entry),
            Some(summary(recording, Some(60), false)),
            cx,
        );
        let retained = player.read_with(cx, |p, _| DockState::from_player(p));
        assert!(retained.entry == Some(entry) && !retained.playing);
        assert!(build_menu(&retained).0.iter().any(
            |item| matches!(item, MenuItem::Action { title, enabled: true, .. } if title == "Play")
        ));

        // Stopped with no entry clears the Dock menu.
        emit_playback(&link, 4, PlaybackStatus::Stopped, None, None, cx);
        let stopped = player.read_with(cx, |p, _| DockState::from_player(p));
        assert!(stopped.entry.is_none());
        assert!(build_menu(&stopped).0.is_empty());
    }

    #[gpui::test]
    fn stale_transport_actions_do_not_invert_state_or_skip_another_track(
        cx: &mut gpui::TestAppContext,
    ) {
        let link = cx.update(crate::link::unlinked);
        let player = cx.new(|cx| Player::unheard(&link, cx));
        let entry_a = sample_id(20);
        let entry_b = sample_id(21);
        let rec_a = sample_id(22);

        // Open menu while entry_a is playing -> captures Pause and Next for entry_a.
        emit_playback(
            &link,
            1,
            PlaybackStatus::Playing,
            Some(entry_a),
            Some(summary(rec_a, None, false)),
            cx,
        );
        let playing_snap = player.read_with(cx, |p, _| DockState::from_player(p));
        let (_, playing_actions) = build_menu(&playing_snap);
        let pause_action = playing_actions
            .get(2)
            .copied()
            .flatten()
            .unwrap_or_else(|| unreachable!("Pause action present"));
        let next_action = playing_actions
            .get(3)
            .copied()
            .flatten()
            .unwrap_or_else(|| unreachable!("Next action present"));

        // Track finishes and server stops while retaining entry_a: stale Pause
        // must NOT restart playback.
        emit_playback(
            &link,
            2,
            PlaybackStatus::Stopped,
            Some(entry_a),
            Some(summary(rec_a, None, false)),
            cx,
        );
        assert!(!cx.update(|cx| apply_action(pause_action, &player, cx)));

        // Media key paused entry_a: stale Pause still does nothing, while a fresh
        // Play action matches when paused and stops matching once playback resumes.
        emit_playback(
            &link,
            3,
            PlaybackStatus::Paused,
            Some(entry_a),
            Some(summary(rec_a, None, false)),
            cx,
        );
        assert!(!cx.update(|cx| apply_action(pause_action, &player, cx)));
        let paused_snap = player.read_with(cx, |p, _| DockState::from_player(p));
        let play_action = build_menu(&paused_snap)
            .1
            .get(2)
            .copied()
            .flatten()
            .unwrap_or_else(|| unreachable!("Play action present"));
        emit_playback(
            &link,
            4,
            PlaybackStatus::Playing,
            Some(entry_a),
            Some(summary(rec_a, None, false)),
            cx,
        );
        assert!(!cx.update(|cx| apply_action(play_action, &player, cx)));

        // Track advances to entry_b: stale Next from entry_a is rejected.
        emit_playback(
            &link,
            5,
            PlaybackStatus::Playing,
            Some(entry_b),
            Some(summary(rec_a, None, false)),
            cx,
        );
        assert!(!cx.update(|cx| apply_action(next_action, &player, cx)));

        // Retargeting to another player bumps generation: stale action is rejected.
        let fresh_snap = player.read_with(cx, |p, _| DockState::from_player(p));
        let fresh_next = build_menu(&fresh_snap)
            .1
            .get(3)
            .copied()
            .flatten()
            .unwrap_or_else(|| unreachable!("Next action present"));
        player.update(cx, |p, cx| p.retarget(Some(sample_id(30)), cx));
        assert!(!cx.update(|cx| apply_action(fresh_next, &player, cx)));
    }
}
