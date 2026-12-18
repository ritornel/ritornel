//! macOS Dock integration: the right-click Dock menu showing what is playing
//! and letting the listener control playback and star ratings without opening
//! the window, and the optional album-cover Dock icon.
//!
//! Menu construction, action dispatch, cover selection, and icon shaping live
//! here as plain Rust so every state, rating checkmark, action, and icon mask
//! is tested directly without touching the real Dock. AppKit wiring lives in
//! `platform/mac.rs` and `platform/mac_menu.rs`; other systems ignore it.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{App, Entity, Task};
use ritornel_contract::{Id, PlaybackState, PlaybackStatus, SkipDirection};
use unicode_segmentation::UnicodeSegmentation;

use crate::link::{Link, LinkEvent};
use crate::menu::rating_choices;
use crate::platform::{self, DockIconRgba, MenuItem};
use crate::player::Player;

/// Whether the Dock icon keeps the album cover while playback is paused.
/// Flip to `false` to restore the app icon on pause.
pub(crate) const SHOW_COVER_WHILE_PAUSED: bool = true;

/// Output canvas size for the macOS Dock icon (2x 256 pt / 512 px).
const ICON_SIZE: u32 = 512;
/// Outer transparent margin matching Apple's macOS icon grid (100 / 1024) and
/// Ritornel's own `bundle/icon.icns` (50 / 512).
const ICON_INSET: u32 = 50;
/// Artwork square size inside the margin (412 / 512, matching 824 / 1024).
const ICON_BODY: u32 = ICON_SIZE - 2 * ICON_INSET;
/// Corner radius on the 412 px body (22.45%, matching `bundle/icon.icns`).
const ICON_RADIUS: f32 = 92.5;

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
    if let Some(track) = &state.track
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
            player.rate(recording, rating, cx);
            true
        }
    })
}

/// Which cover image the Dock icon should display for the current playback
/// state, or `None` to show the normal app icon.
pub(crate) fn dock_cover_image(enabled: bool, state: Option<&PlaybackState>) -> Option<Id> {
    if !enabled {
        return None;
    }
    let state = state?;
    state.entry_id?;
    let show = match state.status {
        PlaybackStatus::Playing | PlaybackStatus::Buffering => true,
        PlaybackStatus::Paused => SHOW_COVER_WHILE_PAUSED,
        PlaybackStatus::Stopped => false,
    };
    if !show {
        return None;
    }
    state.track.as_ref()?.image_id.map(Into::into)
}

/// Signed distance in pixels from the rounded-rect icon body (negative inside).
fn icon_sdf(x: f32, y: f32) -> f32 {
    let center = ICON_SIZE as f32 * 0.5;
    let half = ICON_BODY as f32 * 0.5;
    let inner = half - ICON_RADIUS;
    let dx = (x - center).abs() - inner;
    let dy = (y - center).abs() - inner;
    let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
    let inside = dx.max(dy).min(0.0);
    outside + inside - ICON_RADIUS
}

/// Average perceived luminance along the outer perimeter of `art`, used to pick
/// one uniform subtle inner hairline (light on dark covers, dark on light ones)
/// without per-pixel edge speckle.
fn border_luma(art: &image::RgbaImage) -> f32 {
    let (w, h) = art.dimensions();
    let (mut sum, mut count) = (0.0f64, 0u64);
    let mut sample = |x: u32, y: u32| {
        let [r, g, b, _] = art.get_pixel(x, y).0;
        sum += 0.299 * f64::from(r) + 0.587 * f64::from(g) + 0.114 * f64::from(b);
        count += 1;
    };
    for x in 0..w {
        sample(x, 0);
        sample(x, h.saturating_sub(1));
    }
    for y in 1..h.saturating_sub(1) {
        sample(0, y);
        sample(w.saturating_sub(1), y);
    }
    if count == 0 {
        128.0
    } else {
        (sum / count as f64) as f32
    }
}

/// Decodes a JPEG album cover and shapes it onto a 512x512 transparent canvas
/// matching current macOS icon proportions (412x412 rounded square centered
/// with a 50 px margin and a subtle 1 px uniform inner hairline), in
/// premultiplied sRGB RGBA ready for AppKit's `NSBitmapImageRep`.
pub(crate) fn render_dock_icon(jpeg: &[u8]) -> Option<DockIconRgba> {
    let decoded = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).ok()?;
    let squared = crate::covers::squared(decoded, crate::covers::TILE_DOWN);
    let art = squared
        .resize_exact(
            ICON_BODY,
            ICON_BODY,
            image::imageops::FilterType::CatmullRom,
        )
        .into_rgba8();
    let rim_target = if border_luma(&art) < 128.0 {
        255.0
    } else {
        0.0
    };
    let mut rgba = vec![0u8; (ICON_SIZE * ICON_SIZE * 4) as usize];
    for y in 0..ICON_BODY {
        let cy = ICON_INSET + y;
        let py = cy as f32 + 0.5;
        for x in 0..ICON_BODY {
            let cx = ICON_INSET + x;
            let px = cx as f32 + 0.5;
            let sd = icon_sdf(px, py);
            let coverage = (0.5 - sd).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }
            let [sr, sg, sb, _] = art.get_pixel(x, y).0;
            let mut r = f32::from(sr);
            let mut g = f32::from(sg);
            let mut b = f32::from(sb);
            // Subtle 1 px uniform inner edge so all-black and all-white covers
            // keep crisp definition against both dark and light Docks.
            if sd > -1.0 {
                let rim = (sd + 1.0).clamp(0.0, 1.0) * 0.12;
                r += (rim_target - r) * rim;
                g += (rim_target - g) * rim;
                b += (rim_target - b) * rim;
            }
            let offset = ((cy * ICON_SIZE + cx) * 4) as usize;
            if let Some(dst) = rgba.get_mut(offset..offset + 4)
                && let Ok(dst) = <&mut [u8; 4]>::try_from(dst)
            {
                let alpha = (255.0 * coverage).round().clamp(0.0, 255.0) as u8;
                let scale = f32::from(alpha) / 255.0;
                *dst = [
                    (r * scale).round().clamp(0.0, f32::from(alpha)) as u8,
                    (g * scale).round().clamp(0.0, f32::from(alpha)) as u8,
                    (b * scale).round().clamp(0.0, f32::from(alpha)) as u8,
                    alpha,
                ];
            }
        }
    }
    Some(DockIconRgba {
        width: ICON_SIZE,
        height: ICON_SIZE,
        rgba,
    })
}

/// Next action for the Dock icon controller given the wanted, currently
/// applied, failed, and in-flight cover IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IconStep {
    Keep,
    Restore,
    Fetch(Id),
}

fn next_icon_step(
    wanted: Option<Id>,
    applied: Option<Id>,
    failed: Option<Id>,
    fetching: Option<Id>,
) -> IconStep {
    let Some(art) = wanted else {
        return if applied.is_some() {
            IconStep::Restore
        } else {
            IconStep::Keep
        };
    };
    if applied == Some(art) || fetching == Some(art) {
        return IconStep::Keep;
    }
    if failed == Some(art) {
        return if applied.is_some() {
            IconStep::Restore
        } else {
            IconStep::Keep
        };
    }
    IconStep::Fetch(art)
}

type ApplyIcon = Rc<dyn Fn(Option<&DockIconRgba>)>;

struct DockIcon {
    wanted: Option<Id>,
    applied: Option<Id>,
    missing: Option<Id>,
    /// Queue entry where a transient network error occurred; cleared when the
    /// entry changes so the next track on the same album retries automatically.
    failed_entry: Option<Id>,
    fetching: Option<(Id, Task<()>)>,
    apply: ApplyIcon,
}

impl DockIcon {
    fn new(apply: impl Fn(Option<&DockIconRgba>) + 'static) -> Self {
        Self {
            wanted: None,
            applied: None,
            missing: None,
            failed_entry: None,
            fetching: None,
            apply: Rc::new(apply),
        }
    }

    fn sync(slot: &Rc<RefCell<Self>>, link: &Entity<Link>, player: &Entity<Player>, cx: &mut App) {
        let enabled = crate::remember::looks(cx).dock_cover;
        let quitting = link.read(cx).quitting.get();
        let playback = player.read(cx).state.as_ref();
        let entry = playback.and_then(|s| s.entry_id.map(Into::into));
        let wanted = if quitting {
            None
        } else {
            dock_cover_image(enabled, playback)
        };
        let (step, apply) = {
            let mut state = slot.borrow_mut();
            if state.wanted != wanted {
                state.wanted = wanted;
                state.missing = None;
                state.failed_entry = None;
                state.fetching = None;
            } else if state.failed_entry.is_some() && state.failed_entry != entry {
                state.failed_entry = None;
            }
            let failed = if state.missing == state.wanted
                || (entry.is_some() && state.failed_entry == entry)
            {
                state.wanted
            } else {
                None
            };
            let fetching_id = state.fetching.as_ref().map(|(id, _)| *id);
            let step = next_icon_step(state.wanted, state.applied, failed, fetching_id);
            (step, Rc::clone(&state.apply))
        };
        match step {
            IconStep::Keep => {}
            IconStep::Restore => {
                let mut state = slot.borrow_mut();
                state.fetching = None;
                state.applied = None;
                drop(state);
                apply(None);
            }
            IconStep::Fetch(art) => {
                let Some(net) = link.read(cx).net() else {
                    let mut state = slot.borrow_mut();
                    state.fetching = None;
                    if state.applied.take().is_some() {
                        drop(state);
                        apply(None);
                    }
                    return;
                };
                let http = Arc::clone(&net.art);
                let sizes = net.image_sizes.clone();
                let job = crate::covers::AbortOnDrop::new(net.rt().spawn(async move {
                    let bytes =
                        crate::covers::fetch_square_bytes(&http, &sizes, art, ICON_BODY).await?;
                    crate::covers::decode(move || render_dock_icon(&bytes))
                        .await
                        .ok_or(crate::net::NoArt::Missing)
                }));
                let done_slot = Rc::clone(slot);
                let done_link = link.clone();
                let task = cx.spawn(async move |cx| {
                    let outcome = match job.await {
                        Ok(result) => result,
                        Err(_) => Err(crate::net::NoArt::Failed),
                    };
                    cx.update(|cx| {
                        let quitting = done_link.read(cx).quitting.get();
                        let mut state = done_slot.borrow_mut();
                        if state.fetching.as_ref().is_some_and(|(id, _)| *id == art) {
                            state.fetching = None;
                        }
                        if quitting || state.wanted != Some(art) {
                            return;
                        }
                        let apply = Rc::clone(&state.apply);
                        match outcome {
                            Ok(pixels) => {
                                state.applied = Some(art);
                                drop(state);
                                apply(Some(&pixels));
                            }
                            Err(reason) => {
                                match reason {
                                    crate::net::NoArt::Missing => state.missing = Some(art),
                                    crate::net::NoArt::Failed => state.failed_entry = entry,
                                }
                                if state.applied.take().is_some() {
                                    drop(state);
                                    apply(None);
                                }
                            }
                        }
                    });
                });
                slot.borrow_mut().fetching = Some((art, task));
            }
        }
    }
}

/// Connects the platform's Dock menu and optional album-cover icon to `link`
/// and `player` for the app's lifetime.
pub(crate) fn install(link: Entity<Link>, player: Entity<Player>, cx: &mut App) {
    if !platform::HAS_DOCK {
        return;
    }
    let state = Rc::new(RefCell::new(DockState::from_player(player.read(cx))));
    let icon = Rc::new(RefCell::new(DockIcon::new(platform::set_dock_icon)));
    observe_icon(&icon, &link, &player, cx);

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

fn observe_icon(
    icon: &Rc<RefCell<DockIcon>>,
    link: &Entity<Link>,
    player: &Entity<Player>,
    cx: &mut App,
) {
    DockIcon::sync(icon, link, player, cx);

    let icon_player = Rc::clone(icon);
    let link_for_player = link.clone();
    cx.observe(player, move |player, cx| {
        DockIcon::sync(&icon_player, &link_for_player, &player, cx);
    })
    .detach();

    let icon_looks = Rc::clone(icon);
    let link_for_looks = link.clone();
    let player_for_looks = player.clone();
    cx.observe_global::<crate::remember::Looks>(move |cx| {
        DockIcon::sync(&icon_looks, &link_for_looks, &player_for_looks, cx);
    })
    .detach();

    let icon_link = Rc::clone(icon);
    let player_for_link = player.clone();
    cx.subscribe(link, move |link, event: &LinkEvent, cx| match event {
        LinkEvent::Connected(_) | LinkEvent::Restated(_) => {
            let mut state = icon_link.borrow_mut();
            state.missing = None;
            state.failed_entry = None;
            drop(state);
            DockIcon::sync(&icon_link, &link, &player_for_link, cx);
        }
        LinkEvent::Away => {
            DockIcon::sync(&icon_link, &link, &player_for_link, cx);
        }
        LinkEvent::Server(_) => {}
    })
    .detach();
}

/// Installs only the Dock icon observer with a custom sink for integration
/// tests so live cover fetches can be verified without touching AppKit.
#[cfg(test)]
pub(crate) fn observe_icon_with(
    link: &Entity<Link>,
    player: &Entity<Player>,
    apply: impl Fn(Option<&DockIconRgba>) + 'static,
    cx: &mut App,
) {
    let icon = Rc::new(RefCell::new(DockIcon::new(apply)));
    observe_icon(&icon, link, player, cx);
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
        let link = cx.update(crate::link::unlinked);
        let player = cx.new(|cx| Player::unheard(&link, cx));
        let entry = sample_id(10);
        let recording = sample_id(11);

        // Initial disconnected state is unloaded.
        let initial = player.read_with(cx, |p, _| DockState::from_player(p));
        assert!(initial.entry.is_none());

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
        assert!(state.entry == Some(entry) && state.playing && state.reachable);
        let (items, _) = build_menu(&state);
        assert_eq!(checked_ratings(&items), vec!["★★★★★"]);

        // Applying a rating action optimistically updates Player::own, then rolls
        // back to the saved rating when the unlinked write fails.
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
        cx.run_until_parked();
        let rolled_back = player.read_with(cx, |p, _| DockState::from_player(p));
        assert_eq!(checked_ratings(&build_menu(&rolled_back).0), vec!["★★★★★"]);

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

    fn encode_jpeg(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let mut img = image::RgbImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                img.put_pixel(x, y, image::Rgb(pixel(x, y)));
            }
        }
        let mut out = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95);
        assert!(img.write_with_encoder(encoder).is_ok());
        out
    }

    #[test]
    fn dock_cover_image_follows_setting_playback_state_and_pause_policy() {
        let entry = sample_id(40);
        let rec = sample_id(41);
        let art = sample_id(42);
        let with_art = || {
            let mut t = summary(rec, None, false);
            t.image_id = Some(art.into());
            t
        };

        // Disabled setting never shows a cover.
        let playing = playback_state(1, PlaybackStatus::Playing, Some(entry), Some(with_art()));
        assert_eq!(dock_cover_image(false, Some(&playing)), None);
        assert_eq!(dock_cover_image(true, None), None);

        // Playing and buffering show the cover; paused follows SHOW_COVER_WHILE_PAUSED.
        assert_eq!(dock_cover_image(true, Some(&playing)), Some(art));
        let buffering = playback_state(2, PlaybackStatus::Buffering, Some(entry), Some(with_art()));
        assert_eq!(dock_cover_image(true, Some(&buffering)), Some(art));
        let paused = playback_state(3, PlaybackStatus::Paused, Some(entry), Some(with_art()));
        assert_eq!(
            dock_cover_image(true, Some(&paused)),
            SHOW_COVER_WHILE_PAUSED.then_some(art)
        );

        // Stopped restores the normal app icon even if an entry is retained.
        let stopped_retained =
            playback_state(4, PlaybackStatus::Stopped, Some(entry), Some(with_art()));
        assert_eq!(dock_cover_image(true, Some(&stopped_retained)), None);
        let stopped_empty = playback_state(5, PlaybackStatus::Stopped, None, None);
        assert_eq!(dock_cover_image(true, Some(&stopped_empty)), None);

        // Playing without an entry or without cover art restores the normal app icon.
        let no_art = playback_state(
            6,
            PlaybackStatus::Playing,
            Some(entry),
            Some(summary(rec, None, false)),
        );
        assert_eq!(dock_cover_image(true, Some(&no_art)), None);
        let no_entry = playback_state(7, PlaybackStatus::Playing, None, Some(with_art()));
        assert_eq!(dock_cover_image(true, Some(&no_entry)), None);
    }

    #[test]
    fn icon_step_transitions_avoid_redundant_fetches_and_restore_cleanly() {
        let art_a = sample_id(50);
        let art_b = sample_id(51);

        // Nothing wanted: Keep if already default, Restore if custom icon was applied.
        assert_eq!(next_icon_step(None, None, None, None), IconStep::Keep);
        assert_eq!(
            next_icon_step(None, Some(art_a), None, None),
            IconStep::Restore
        );

        // Same cover already applied or in flight: Keep (no flicker across tracks/pause).
        assert_eq!(
            next_icon_step(Some(art_a), Some(art_a), None, None),
            IconStep::Keep
        );
        assert_eq!(
            next_icon_step(Some(art_a), None, None, Some(art_a)),
            IconStep::Keep
        );

        // New cover wanted: Fetch it.
        assert_eq!(
            next_icon_step(Some(art_b), Some(art_a), None, None),
            IconStep::Fetch(art_b)
        );

        // Failed cover restores any stale previous cover and does not retry in a loop.
        assert_eq!(
            next_icon_step(Some(art_b), Some(art_a), Some(art_b), None),
            IconStep::Restore
        );
        assert_eq!(
            next_icon_step(Some(art_b), None, Some(art_b), None),
            IconStep::Keep
        );
    }

    #[test]
    fn render_dock_icon_shapes_macos_rounded_icon_with_transparent_margin_and_corners() {
        let jpeg = encode_jpeg(256, 256, |_, _| [200, 80, 40]);
        let icon = render_dock_icon(&jpeg).unwrap_or_else(|| unreachable!("valid jpeg renders"));
        assert_eq!((icon.width, icon.height), (ICON_SIZE, ICON_SIZE));
        assert_eq!(icon.rgba.len(), (ICON_SIZE * ICON_SIZE * 4) as usize);

        let px = |x: u32, y: u32| -> [u8; 4] {
            let i = ((y * icon.width + x) * 4) as usize;
            let slice = icon
                .rgba
                .get(i..i + 4)
                .unwrap_or_else(|| unreachable!("pixel in bounds"));
            <[u8; 4]>::try_from(slice).unwrap_or_else(|_| unreachable!("4-byte pixel"))
        };

        // Outer macOS icon grid margin is fully transparent.
        for (x, y) in [
            (0, 0),
            (49, 256),
            (256, 49),
            (462, 256),
            (256, 462),
            (511, 511),
        ] {
            assert_eq!(
                px(x, y)[3],
                0,
                "margin pixel ({x}, {y}) must be transparent"
            );
        }
        // Rounded corners inside the 412x412 bounding box are clipped transparent.
        for (x, y) in [(55, 55), (456, 55), (55, 456), (456, 456)] {
            assert_eq!(
                px(x, y)[3],
                0,
                "corner pixel ({x}, {y}) must be transparent"
            );
        }
        // Center is opaque and matches the cover colour.
        let [cr, cg, cb, ca] = px(256, 256);
        assert_eq!(ca, 255);
        assert!((i32::from(cr) - 200).abs() <= 4);
        assert!((i32::from(cg) - 80).abs() <= 4);
        assert!((i32::from(cb) - 40).abs() <= 4);

        // Every pixel obeys premultiplied alpha invariants.
        for &[r, g, b, a] in icon.rgba.as_chunks::<4>().0 {
            assert!(r <= a && g <= a && b <= a);
        }

        // Non-square landscape artwork is center-cropped without stretching.
        let wide = encode_jpeg(400, 200, |x, _| {
            if (100..300).contains(&x) {
                [30, 180, 90]
            } else {
                [220, 20, 20]
            }
        });
        let wide_icon =
            render_dock_icon(&wide).unwrap_or_else(|| unreachable!("wide jpeg renders"));
        let mid = ((256 * wide_icon.width + 256) * 4) as usize;
        let mid_slice = wide_icon
            .rgba
            .get(mid..mid + 4)
            .unwrap_or_else(|| unreachable!("center pixel"));
        let [mr, mg, mb, ma] =
            <[u8; 4]>::try_from(mid_slice).unwrap_or_else(|_| unreachable!("4-byte pixel"));
        assert_eq!(ma, 255);
        assert!(mg > mr && mg > mb);

        // Unreadable bytes return None cleanly.
        assert!(render_dock_icon(b"not a jpeg").is_none());
    }

    #[gpui::test]
    fn dock_icon_observer_restores_on_setting_off_stop_missing_art_and_away(
        cx: &mut gpui::TestAppContext,
    ) {
        let link = cx.update(crate::link::unlinked);
        let player = cx.new(|cx| Player::unheard(&link, cx));
        let restores = Rc::new(std::cell::Cell::new(0usize));
        let counter = Rc::clone(&restores);
        let icon = Rc::new(RefCell::new(DockIcon::new(move |pixels| {
            if pixels.is_none() {
                counter.set(counter.get() + 1);
            }
        })));
        cx.update(|cx| observe_icon(&icon, &link, &player, cx));

        let entry = sample_id(60);
        let rec = sample_id(61);
        let art = sample_id(62);
        let with_art = || {
            let mut t = summary(rec, None, false);
            t.image_id = Some(art.into());
            t
        };

        // Turn the setting on and simulate an already-applied cover.
        cx.update(|cx| crate::remember::set_dock_cover(true, cx));
        emit_playback(
            &link,
            1,
            PlaybackStatus::Playing,
            Some(entry),
            Some(with_art()),
            cx,
        );
        icon.borrow_mut().applied = Some(art);
        restores.set(0);

        // Pausing keeps the cover when SHOW_COVER_WHILE_PAUSED is true.
        emit_playback(
            &link,
            2,
            PlaybackStatus::Paused,
            Some(entry),
            Some(with_art()),
            cx,
        );
        assert_eq!(restores.get(), usize::from(!SHOW_COVER_WHILE_PAUSED));
        assert_eq!(
            icon.borrow().applied,
            SHOW_COVER_WHILE_PAUSED.then_some(art)
        );

        // Turning the setting off restores the normal app icon immediately.
        cx.update(|cx| crate::remember::set_dock_cover(false, cx));
        cx.run_until_parked();
        assert_eq!(restores.get(), 1);
        assert_eq!(icon.borrow().applied, None);

        // Turning it back on, then stopping, restores the app icon.
        cx.update(|cx| crate::remember::set_dock_cover(true, cx));
        icon.borrow_mut().applied = Some(art);
        restores.set(0);
        emit_playback(
            &link,
            3,
            PlaybackStatus::Stopped,
            Some(entry),
            Some(with_art()),
            cx,
        );
        assert_eq!(restores.get(), 1);
        assert_eq!(icon.borrow().applied, None);

        // Switching to a track without cover art restores the app icon.
        emit_playback(
            &link,
            4,
            PlaybackStatus::Playing,
            Some(entry),
            Some(with_art()),
            cx,
        );
        icon.borrow_mut().applied = Some(art);
        restores.set(0);
        emit_playback(
            &link,
            5,
            PlaybackStatus::Playing,
            Some(entry),
            Some(summary(rec, None, false)),
            cx,
        );
        assert_eq!(restores.get(), 1);
        assert_eq!(icon.borrow().applied, None);

        // Losing the server restores the app icon.
        emit_playback(
            &link,
            6,
            PlaybackStatus::Playing,
            Some(entry),
            Some(with_art()),
            cx,
        );
        icon.borrow_mut().applied = Some(art);
        restores.set(0);
        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        cx.run_until_parked();
        assert_eq!(restores.get(), 1);
        assert_eq!(icon.borrow().applied, None);

        // Quitting suppresses any new cover and restores an applied one.
        emit_playback(
            &link,
            7,
            PlaybackStatus::Playing,
            Some(entry),
            Some(with_art()),
            cx,
        );
        icon.borrow_mut().applied = Some(art);
        restores.set(0);
        link.read_with(cx, |link, _| link.quitting.set(true));
        cx.update(|cx| DockIcon::sync(&icon, &link, &player, cx));
        assert_eq!(restores.get(), 1);
        assert_eq!(icon.borrow().applied, None);
    }
}
