//! The player bar: what is playing and its rating, the transport and the
//! seek bar, where it plays and how loud (`speaker.rs`), Up next and Lean
//! back ("Frame and navigation" in docs/internals/desktop.md).
//!
//! A new song's cover settles into place. The seek bar follows the pointer
//! while it is held, anywhere in the window, and the song moves when it is
//! let go.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AppContext, Bounds, Context, Entity, FontWeight, HitboxBehavior, InteractiveElement,
    IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels,
    Render, StatefulInteractiveElement, Styled, Subscription, Task, Window, canvas, div,
    prelude::FluentBuilder, px,
};
use ritornel_contract::{Event, Id, OutputProblem, Repeat, SkipDirection};
use ritornel_ui::InteractiveExt as _;

use crate::button::{IconShape, IconSize, IconVariant, icon_button};
use crate::link::{Link, LinkEvent};
use crate::notices::Notice;
use crate::places::Places;
use crate::player::{Player, PlayerProgress, stars_of};
use crate::settings::words::{Clock, Style, when};
use crate::speaker::Speaker;
use crate::theme::{self, Status};
use crate::wall::PLAYER_BAR;
use crate::words::clock;

/// The least each side of the bar keeps: the song playing at its left, and
/// at its right the speaker, Up next and Lean back.
const SIDE: f32 = 240.;
/// How wide the transport is when there is room: narrower windows take
/// from it, down to its buttons' width.
const TRANSPORT: f32 = 440.;
/// Minimum fill-step redraw interval inside `ScrubBar`.
const SCRUB_TICK: Duration = Duration::from_millis(250);
/// Small slack added to quantized wake delays so timer jitter does not wake
/// just before a clock or fill-pixel boundary.
const SCRUB_SLACK_MS: u64 = 5;

/// Delay until the next visible change of the seek bar (clock second or
/// snapped fill pixel), never faster than `SCRUB_TICK` for pixel steps and
/// coalescing pixel steps within `SCRUB_TICK` of the next clock tick. With
/// `clock_alone` the fill is not asked, whatever is known of it.
fn next_scrub_delay(
    position_ms: u64,
    duration_ms: u64,
    track_px: Option<f32>,
    clock_alone: bool,
) -> Duration {
    if duration_ms > 0 && position_ms >= duration_ms {
        return Duration::from_secs(1);
    }
    let tick_ms = SCRUB_TICK.as_millis() as u64;
    let next_clock = ((position_ms + 500) / 1000 + 1) * 1000 - 500;
    let clock_wait = if duration_ms > 0 && next_clock > duration_ms {
        duration_ms.saturating_sub(position_ms).max(tick_ms)
    } else {
        next_clock.saturating_sub(position_ms).max(1)
    };
    let wait_ms = match track_px.filter(|&px| px >= 1. && duration_ms > 0) {
        _ if clock_alone => clock_wait,
        None => clock_wait.min(tick_ms),
        Some(px) => {
            let px = f64::from(px);
            let dur = duration_ms as f64;
            let cur = (position_ms as f64 / dur).min(1.) * px;
            let next_px_at = (((cur.round() + 0.5) / px) * dur).ceil() as u64;
            let pixel_wait = next_px_at.saturating_sub(position_ms).max(tick_ms);
            if pixel_wait < clock_wait && clock_wait - pixel_wait >= tick_ms {
                pixel_wait
            } else {
                clock_wait
            }
        }
    };
    Duration::from_millis(wait_ms.saturating_add(SCRUB_SLACK_MS))
}

/// Last drawn seek-track bounds and display scale factor.
type SeekBounds = Rc<Cell<Option<(Bounds<Pixels>, f32)>>>;

/// Snapped visible state of `ScrubBar` for change detection across steady
/// 1 Hz `PlayerProgress` ticks: `(entry, rounded_clock_seconds, snapped_fill_px)`.
fn scrub_visual(
    entry: Option<Id>,
    position_ms: u64,
    duration_ms: u64,
    track_px: Option<f32>,
) -> (Option<Id>, u64, i32) {
    let seconds = (position_ms + 500) / 1000;
    let fill_px = match track_px.filter(|&px| px >= 1. && duration_ms > 0) {
        Some(px) => {
            ((position_ms as f64 / duration_ms as f64).min(1.) * f64::from(px)).round() as i32
        }
        None => -1,
    };
    (entry, seconds, fill_px)
}

pub(crate) fn tabular() -> gpui::FontFeatures {
    gpui::FontFeatures(Arc::new(vec![("tnum".to_owned(), 1)]))
}

/// What the bar asks of the window.
pub(crate) enum BarEvent {
    /// Open the album of the song playing.
    OpenAlbum(Arc<crate::wall::TileRow>),
    /// Open Lean back, or close it.
    LeanBack,
}

/// Where the cover of the song playing rests, in a window `height` tall:
/// 50 points square, 14 in from the left, in the middle of the bar under
/// its hairline. Lean back's cover travels from it and back to it.
pub(crate) fn cover_bounds(height: f32) -> Bounds<Pixels> {
    Bounds::new(
        gpui::point(
            px(14.),
            px(height - PLAYER_BAR + 1. + (PLAYER_BAR - 1. - 50.) / 2.),
        ),
        gpui::size(px(50.), px(50.)),
    )
}

impl gpui::EventEmitter<BarEvent> for PlayerBar {}

#[derive(Clone, Copy)]
struct SeekDrag {
    entry: Id,
    duration: u64,
    fraction: f32,
}

impl SeekDrag {
    fn position(self) -> u64 {
        (self.fraction * self.duration as f32).round() as u64
    }

    fn for_entry(self, entry: Option<Id>) -> bool {
        Some(self.entry) == entry
    }
}

/// Shared slot bounds written by `PlayerBar` during prepaint so a sibling
/// overlay paints [`ScrubBar`] at the exact flex-laid-out track position while
/// keeping `Shell` and `PlayerBar` behind a cached view.
pub(crate) type ScrubSlot = Rc<Cell<Option<Bounds<Pixels>>>>;

/// Sibling element that lays out and paints [`ScrubBar`] into `slot` during
/// the same frame's prepaint pass, mirroring `PlayerBar`'s vertical centering
/// so subpixel rounding matches inline layout across all display scales.
pub(crate) fn scrub_overlay(scrub: Entity<ScrubBar>, slot: ScrubSlot) -> impl IntoElement {
    canvas(
        move |_, window, cx| {
            let bounds = slot.get()?;
            let origin = gpui::point(
                bounds.origin.x,
                window.viewport_size().height - px(PLAYER_BAR),
            );
            let size = gpui::size(bounds.size.width, px(PLAYER_BAR));
            let mut element = ritornel_ui::tab_group(
                4,
                div()
                    .w(bounds.size.width)
                    .h(px(PLAYER_BAR))
                    .border_t_1()
                    .flex()
                    .items_center()
                    .child(ritornel_ui::tab_group(
                        2,
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(div().h(px(34.)))
                            .child(scrub.clone()),
                    )),
            )
            .into_any_element();
            element.prepaint_as_root(origin, size.into(), window, cx);
            Some(element)
        },
        |_, element, window, cx| {
            if let Some(mut element) = element {
                element.paint(window, cx);
            }
        },
    )
    .absolute()
}

/// The seek track and its elapsed/duration clocks, isolated in its own entity
/// so quantized playback ticks re-render only this row.
pub(crate) struct ScrubBar {
    player: Entity<Player>,
    places: Entity<Places>,
    /// The entry and position held by the pointer.
    held: Option<SeekDrag>,
    /// Where the seek bar is, and its display scale factor, as last drawn.
    seek_bounds: SeekBounds,
    /// Last rendered `(entry, clock_seconds, fill_px)` to skip no-op progress ticks.
    last_visual: Option<(Option<Id>, u64, i32)>,
    /// Whether a frame renders the whole page and not this row alone.
    pub(crate) whole_page: bool,
    /// Wakes on the next clock second or fill-pixel boundary while playing.
    ticker: Option<Task<()>>,
    _subs: [Subscription; 3],
    #[cfg(test)]
    pub(crate) renders: usize,
}

fn place_reachable(places: &Entity<Places>, cx: &gpui::App) -> bool {
    places.read(cx).chosen(cx).is_none_or(|row| row.reachable)
}

impl ScrubBar {
    pub(crate) fn new(
        player: Entity<Player>,
        places: Entity<Places>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut bar = Self {
            _subs: [
                cx.observe(&player, |bar: &mut Self, _, cx| bar.sync(false, cx)),
                cx.subscribe(&player, |bar: &mut Self, _, _: &PlayerProgress, cx| {
                    bar.sync(true, cx);
                }),
                cx.observe(&places, |bar: &mut Self, _, cx| bar.sync(false, cx)),
            ],
            player,
            places,
            held: None,
            seek_bounds: Rc::default(),
            last_visual: None,
            whole_page: false,
            ticker: None,
            #[cfg(test)]
            renders: 0,
        };
        bar.sync(false, cx);
        bar
    }

    /// How many pixels the fill has to step through, where a step may ask for
    /// a frame: not where each would render the whole page.
    fn track_px(&self) -> Option<f32> {
        if self.whole_page {
            return None;
        }
        let (bounds, scale) = self.seek_bounds.get()?;
        let width = f32::from(bounds.size.width) * scale;
        (width >= 1.).then_some(width)
    }

    /// How long until something in the row changes that asks for a frame.
    pub(crate) fn next_tick(&self, cx: &gpui::App) -> Duration {
        let player = self.player.read(cx);
        let duration = player
            .state
            .as_ref()
            .and_then(|s| s.duration_ms)
            .unwrap_or(0);
        next_scrub_delay(
            player.position(),
            duration,
            self.track_px(),
            self.whole_page,
        )
    }

    fn sync(&mut self, progress_only: bool, cx: &mut Context<Self>) {
        let player = self.player.read(cx);
        let ticking =
            player.advancing() && !player.out_of_reach && place_reachable(&self.places, cx);
        if !ticking {
            self.ticker = None;
            cx.notify();
            return;
        }
        let unchanged = progress_only && player.buffering().is_none() && {
            let state = player.state.as_ref();
            let visual = scrub_visual(
                state.and_then(|s| s.entry_id).map(Into::into),
                player.position(),
                state.and_then(|s| s.duration_ms).unwrap_or(0),
                self.track_px(),
            );
            Some(visual) == self.last_visual
        };
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                let Ok(delay) = this.read_with(cx, Self::next_tick) else {
                    break;
                };
                cx.background_executor().timer(delay).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        }));
        if !unchanged {
            cx.notify();
        }
    }

    fn fraction_at(&self, x: Pixels) -> Option<f32> {
        let (bounds, _) = self.seek_bounds.get()?;
        let width = f32::from(bounds.size.width);
        (width > 0.).then(|| (f32::from(x - bounds.origin.x) / width).clamp(0., 1.))
    }

    #[cfg(test)]
    pub(crate) fn is_held(&self) -> bool {
        self.held.is_some()
    }

    #[cfg(test)]
    pub(crate) fn track_bounds(&self) -> Option<Bounds<Pixels>> {
        self.seek_bounds.get().map(|(bounds, _)| bounds)
    }
}

impl Render for ScrubBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        let player = self.player.read(cx);
        let state = player.state.as_ref();
        let duration = state.and_then(|state| state.duration_ms).unwrap_or(0);
        let entry = state.and_then(|state| state.entry_id);
        self.held = self
            .held
            .filter(|drag| drag.for_entry(entry.map(Into::into)));
        let shown_ms = self.held.map_or(player.position(), SeekDrag::position);
        self.last_visual = Some(scrub_visual(
            entry.map(Into::into),
            shown_ms,
            duration,
            self.track_px(),
        ));
        let fraction = if duration > 0 {
            (shown_ms as f32 / duration as f32).min(1.)
        } else {
            0.
        };
        let reachable = place_reachable(&self.places, cx);
        let on = player.on() && reachable;
        let live = on && duration > 0;
        let waited = player.buffering().filter(|_| reachable);
        let breath = waited.map_or(0., crate::player::breath);
        if waited.is_some_and(|waited| waited >= crate::player::BUFFER_QUIET) {
            window.request_animation_frame();
        }
        let clock_cell = |text: String, right: bool| {
            div()
                .min_w(px(30.))
                .flex()
                .when(right, |clock| clock.justify_end())
                .child(text)
        };
        let seek_bounds = Rc::clone(&self.seek_bounds);
        let this = cx.entity().downgrade();
        let held = self.held.is_some();
        let bar_color = if held { theme::acc() } else { theme::ink() };
        let seek_player = self.player.clone();
        let seek = div()
            .id("seek")
            .debug_selector(|| "bar-seek".into())
            .flex_1()
            .py(px(5.))
            .rounded(px(4.))
            .relative()
            .group("seek")
            .keyboard_slider(
                "Playback position",
                ritornel_ui::Slider {
                    value: shown_ms as f64,
                    range: 0.0..=duration as f64,
                    step: 5_000.,
                    big_step: 30_000.,
                    enabled: live && entry.is_some(),
                },
                theme::focus_ring(),
                move |change, _, cx| {
                    seek_player.update(cx, |p, cx| {
                        let Some((entry, dur)) = p
                            .state
                            .as_ref()
                            .and_then(|s| Some((s.entry_id?, s.duration_ms.filter(|&d| d > 0)?)))
                        else {
                            return;
                        };
                        let target = change.apply(p.position() as f64, 0.0..=dur as f64);
                        p.seek(entry.into(), target.round() as u64, cx);
                    });
                },
            )
            .child(
                div()
                    .debug_selector(|| "bar-seek-track".into())
                    .h(px(3.))
                    .rounded(px(2.))
                    .overflow_hidden()
                    .bg(theme::mix(theme::fill2(), theme::faint(), 0.5 * breath))
                    .when(live, |track| {
                        track.child(
                            div()
                                .h_full()
                                .w(gpui::relative(fraction))
                                .rounded(px(2.))
                                .bg(bar_color)
                                .group_hover("seek", |style| style.bg(theme::acc())),
                        )
                    }),
            )
            // The bar's place, and while it is held the pointer anywhere in the window.
            // A press takes it only where nothing drawn over it, such as Lean back, occludes it.
            .child(
                canvas(
                    move |bounds, window, _| {
                        seek_bounds.set(Some((bounds, window.scale_factor())));
                        window.insert_hitbox(bounds, HitboxBehavior::Normal)
                    },
                    move |_, hitbox, window, _| {
                        let down = this.clone();
                        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                            if phase.bubble()
                                && event.button == MouseButton::Left
                                && hitbox.is_hovered(window)
                            {
                                let _ = down.update(cx, |bar, cx| {
                                    if live {
                                        bar.held = entry
                                            .zip(bar.fraction_at(event.position.x))
                                            .map(|(entry, fraction)| SeekDrag {
                                                entry: entry.into(),
                                                duration,
                                                fraction,
                                            });
                                        cx.notify();
                                    }
                                });
                            }
                        });
                        if held {
                            let moved = this.clone();
                            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                                if phase.bubble() {
                                    let _ = moved.update(cx, |bar, cx| {
                                        if let Some(at) = bar.fraction_at(event.position.x)
                                            && let Some(drag) = &mut bar.held
                                        {
                                            drag.fraction = at;
                                            cx.notify();
                                        }
                                    });
                                }
                            });
                            let up = this.clone();
                            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                                if phase.bubble() && event.button == MouseButton::Left {
                                    let _ = up.update(cx, |bar, cx| {
                                        let Some(mut drag) = bar.held.take() else {
                                            return;
                                        };
                                        if let Some(at) = bar.fraction_at(event.position.x) {
                                            drag.fraction = at;
                                            bar.player.update(cx, |player, cx| {
                                                player.seek(drag.entry, drag.position(), cx)
                                            });
                                        }
                                        cx.notify();
                                    });
                                }
                            });
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            );
        div()
            .debug_selector(|| "bar-scrub".into())
            .w_full()
            .flex()
            .items_center()
            .gap(px(10.))
            .font_family(crate::platform::UI_FONT)
            .text_size(px(11.5))
            .line_height(gpui::relative(1.4))
            .text_color(theme::dim())
            .font_features(tabular())
            .child(clock_cell(
                if on {
                    clock(shown_ms)
                } else {
                    "–:––".to_owned()
                },
                true,
            ))
            .child(seek)
            .child(clock_cell(
                if live {
                    clock(duration)
                } else {
                    "–:––".to_owned()
                },
                false,
            ))
    }
}

pub(crate) struct PlayerBar {
    link: Entity<Link>,
    player: Entity<Player>,
    places: Entity<Places>,
    speaker: Entity<Speaker>,
    scrub: Entity<ScrubBar>,
    /// Slot bounds filled during prepaint when `MainWindow` hosts `ScrubBar`
    /// as a sibling overlay outside the cached `Shell`.
    scrub_slot: Option<ScrubSlot>,
    /// Renders `ScrubBar` inline inside `PlayerBar` while an overlay inside
    /// `Shell` (such as Lean back) covers the bar.
    pub inline_scrub: bool,
    /// The cover of the song playing, cached at the active display scale.
    covers: crate::covers::ImageCache,
    /// When the song playing changed, for its cover to settle into place.
    arrived: Option<(Id, Instant)>,
    /// The star the pointer is on.
    star: Option<u32>,
    /// Whether the pointer is on the album's name.
    album_hovered: bool,
    /// Whether the page behind has a colour that runs on behind the bar.
    pub washed: bool,
    /// Whether the cover is hidden while a copy of it travels (Lean back's).
    pub cover_away: bool,
    /// Launch reveal level (0 while waiting, rising to 1 across the reveal).
    pub(crate) ready_level: f32,
    #[cfg(feature = "dev-tools")]
    pub(crate) hold_disconnected: bool,
    /// How the locale writes a time, for when the output stopped working.
    style: Style,
    _player: Subscription,
    _places: Subscription,
    _link: Subscription,
    #[cfg(test)]
    pub(crate) renders: usize,
}

impl PlayerBar {
    #[cfg(test)]
    pub(crate) fn speaker(&self) -> Entity<Speaker> {
        self.speaker.clone()
    }

    #[cfg(feature = "dev-tools")]
    pub(crate) fn sync_hold_disconnected(&mut self, held: bool, cx: &mut Context<Self>) {
        self.hold_disconnected = held;
        self.speaker
            .update(cx, |speaker, _| speaker.hold_disconnected = held);
    }

    pub(crate) fn new(
        link: Entity<Link>,
        player: Entity<Player>,
        places: Entity<Places>,
        cx: &mut Context<Self>,
    ) -> Self {
        let followed = cx.observe(&player, |_, _, cx| cx.notify());
        let placed = cx.observe(&places, |_, _, cx| cx.notify());
        let speaker = cx.new(|cx| Speaker::new(places.clone(), player.clone(), cx));
        let scrub = cx.new(|cx| ScrubBar::new(player.clone(), places.clone(), cx));
        // Retry missing and outstanding covers once per session or hub return.
        let mut previous = link.read(cx).net();
        let session = cx.subscribe(&link, move |bar: &mut Self, _, event: &LinkEvent, cx| {
            match event {
                LinkEvent::Connected(net) => {
                    previous = Some(net.clone());
                    bar.covers.reset_session();
                }
                LinkEvent::Restated(net) => {
                    let before = previous.replace(net.clone());
                    if !before.is_some_and(|old| crate::away::back(&old, net)) {
                        return;
                    }
                    bar.covers.reset_session();
                }
                LinkEvent::Away => previous = None,
                LinkEvent::Server(Event::Library(event)) if crate::covers::have_changed(event) => {
                    bar.covers.retry_missing();
                }
                _ => return,
            }
            cx.notify();
        });
        cx.on_release(|bar, cx| {
            bar.covers.drain(None, cx);
        })
        .detach();
        Self {
            link,
            player,
            places,
            speaker,
            scrub,
            scrub_slot: None,
            inline_scrub: false,
            covers: crate::covers::ImageCache::prune_over(1).reject_unkept(),
            arrived: None,
            star: None,
            album_hovered: false,
            washed: false,
            cover_away: false,
            ready_level: 1.,
            #[cfg(feature = "dev-tools")]
            hold_disconnected: false,
            style: Style::of_locale(
                &crate::platform::locale().unwrap_or_else(|| "en-US".to_owned()),
            ),
            _player: followed,
            _places: placed,
            _link: session,
            #[cfg(test)]
            renders: 0,
        }
    }

    pub(crate) fn host_scrub(&mut self, slot: ScrubSlot) -> Entity<ScrubBar> {
        self.scrub_slot = Some(slot);
        self.scrub.clone()
    }

    /// Reads the cover of the song playing, at the pixels it is drawn at.
    fn want_cover(&mut self, art: Option<Id>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(art) = art else {
            self.covers.drain(Some(window), cx);
            self.covers.clear_protected();
            return;
        };
        let px = (50. * window.scale_factor()).ceil() as u32;
        self.covers.set_sizes(&[px]);
        if !self.covers.is_protected(art) {
            self.covers.cancel();
            self.covers.set_protected([art].into_iter().collect(), cx);
        }
        let Some(net) = self.link.read(cx).net() else {
            return;
        };
        self.covers.fetch(&net, art, px, cx, |bar| &mut bar.covers);
    }
}

impl PlayerBar {
    /// Up next's button: lit while the card is open. With the card closed
    /// it shows that it takes what is being carried, and a drop on it puts
    /// that at the end of Up next.
    fn up_next_button(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let open = self.player.read(cx).open;
        let carried = crate::carry::carried(cx);
        let carrying = carried.is_some() && !open;
        let takes = carried.is_some_and(|carried| !carried.entries());
        let acc = theme::acc();
        let ring = move |alpha: f32| {
            vec![
                gpui::BoxShadow::new(
                    px(0.),
                    px(0.),
                    gpui::Hsla::from(gpui::Rgba { a: alpha, ..acc }),
                )
                .spread_radius(px(1.5))
                .inset(),
            ]
        };
        let player = self.player.clone();
        let mut button = icon_button("up-next", "upNext", "Up next")
            .size(IconSize::Md)
            .tooltip_above()
            .expanded(open)
            .lit(open)
            .on_click(cx.listener(|bar, _, _, cx| {
                bar.player
                    .update(cx, |player, cx| player.toggle_card(None, cx));
            }));
        if carrying {
            button = button.icon_color(theme::ink()).hover_none();
        }
        if let Some(key) = crate::frame::shortcut(&crate::frame::ToggleUpNext, window) {
            button = button.shortcut(key);
        }
        button
            .into_div()
            .when(carrying, |button| button.shadow(ring(0.6)))
            .when(takes, |button| {
                button.drag_over::<crate::carry::Carried>(move |style, _, _, _| {
                    style.bg(gpui::Rgba { a: 0.3, ..acc }).shadow(ring(1.))
                })
            })
            .on_drop(move |carried: &crate::carry::Carried, _, cx| {
                if !carried.entries() {
                    crate::carry::drop(carried, ritornel_contract::QueuePlace::End, &player, cx);
                }
            })
    }
}

impl Render for PlayerBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        theme::flush_soft(window, cx);
        let player = self.player.read(cx);
        let state = player.state.clone();
        let track = state.as_ref().and_then(|state| state.track.clone());
        #[cfg(feature = "dev-tools")]
        let on = player.on() && !self.hold_disconnected;
        #[cfg(not(feature = "dev-tools"))]
        let on = player.on();
        let playing = player.playing();
        let shuffle = state.as_ref().is_some_and(|state| state.shuffle);
        let repeat = state.as_ref().map_or(Repeat::Off, |state| state.repeat);
        let own = track.as_ref().and_then(|track| {
            track
                .recording_id
                .map(|recording| player.own(recording.into(), track.rating, None))
        });
        let entry = state.as_ref().and_then(|state| state.entry_id);
        // Another place out of reach: the transport dims, and the clock holds.
        let there = self.places.read(cx).chosen(cx).cloned();
        let reachable = there.as_ref().is_none_or(|row| row.reachable);
        let on = on && reachable;
        // While the player waits for its audio (`Buffering`), after a while the
        // line under the title says where it is coming from (`ScrubBar` drives
        // the seek track's breathing animation on its own).
        // Out of reach, the place's wait says nothing: that it is out of reach does.
        let getting = player
            .buffering()
            .filter(|waited| reachable && *waited >= crate::player::BUFFER_SAY)
            .map(|_| crate::player::getting_from(player.hub_name()));
        // While the sound output isn't working, the words under the title
        // say so in place of the artist, or of the hint with nothing on;
        // for another place, briefly, since the widget names it. A state
        // kept through a move is the place left's: its trouble is not the
        // new place's.
        let current = state.as_ref().filter(|_| !player.stale());
        let trouble = match &there {
            Some(row) => crate::places::trouble(row, current)
                .map(|trouble| (trouble.lines(&crate::away::clock()), trouble.status())),
            None => current.and_then(|state| {
                let problem = state.output.problem.as_ref()?;
                let clock = Clock {
                    now: crate::away::now_ms(),
                    zone: jiff::tz::TimeZone::system(),
                    style: self.style,
                };
                Some((
                    output_trouble(&state.output.name, problem, on, &clock),
                    Status::Fail,
                ))
            }),
        };

        if let Some(entry) = entry
            && self
                .arrived
                .as_ref()
                .is_none_or(|(id, _)| *id != entry.into())
        {
            self.arrived = Some((entry.into(), Instant::now()));
        }
        self.want_cover(
            (track.as_ref().and_then(|track| track.image_id)).map(Into::into),
            window,
            cx,
        );
        crate::covers::flush_dropped(window, cx);
        let mut animating = false;

        // What is playing: the cover, the words, and the rating in a place
        // of its own at the end, which does not move with the length of a title.
        let now_playing = match &track {
            Some(track) => {
                let title = track.title.clone().unwrap_or_else(|| "Untitled".to_owned());
                // A new song's cover settles into place (`arrive`, 0.22 s).
                let settled = self
                    .arrived
                    .as_ref()
                    .map_or(1., |(_, at)| (at.elapsed().as_secs_f32() / 0.22).min(1.));
                animating |= settled < 1.;
                let eased = 1. - (1. - settled).powi(3);
                let side = 50. * (0.94 + 0.06 * eased);
                let mut cover = div()
                    .relative()
                    .size(px(side))
                    .rounded(px(8.))
                    .opacity(0.35 + 0.65 * eased)
                    .bg(theme::fill())
                    .border_1()
                    .border_color(theme::line());
                // The cover, or for a song with none its album's soft colours.
                let image = match track.image_id {
                    Some(wanted) => self.covers.get_any(wanted.into()),
                    None => Some(theme::soft_cached(&format!(
                        "{}{}",
                        track.album.as_deref().unwrap_or(&title),
                        track.artist.as_deref().unwrap_or("")
                    ))),
                };
                if let Some(image) = image {
                    cover = cover.child(theme::art_image(image, side, 8., 1.));
                }
                // The artist, and the album, which opens its page, as the
                // cover does.
                let artist = track
                    .artist
                    .clone()
                    .unwrap_or_else(|| "Unknown artist".to_owned());
                let mut text = artist.clone();
                let mut highlights = Vec::new();
                let mut album_at = None;
                if let Some(album) = &track.album {
                    let dot = text.len()..text.len() + " · ".len();
                    text.push_str(" · ");
                    highlights.push((
                        dot,
                        gpui::HighlightStyle {
                            color: Some(theme::faint().into()),
                            ..Default::default()
                        },
                    ));
                    let range = text.len()..text.len() + album.len();
                    text.push_str(album);
                    if self.album_hovered && track.release_id.is_some() {
                        highlights.push((
                            range.clone(),
                            gpui::HighlightStyle {
                                color: Some(theme::ink().into()),
                                underline: Some(gpui::UnderlineStyle {
                                    thickness: px(1.),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                        ));
                    }
                    album_at = Some(range);
                }
                let opens = track.release_id.map(|release| {
                    crate::menu::release_row(
                        release.into(),
                        track.album.clone(),
                        Some(ritornel_contract::Credit {
                            text: artist.clone(),
                            artist_ids: Vec::new(),
                        }),
                        track.image_id.map(Into::into),
                        None,
                    )
                });
                let this = cx.entity().downgrade();
                let mut line = gpui::InteractiveText::new(
                    "bar-line",
                    gpui::StyledText::new(text).with_highlights(highlights),
                );
                if let (Some(range), Some(row)) = (album_at.clone(), opens.clone()) {
                    let hovered = this.clone();
                    let opened = this.clone();
                    line = line
                        .on_hover(move |at, _, _, cx| {
                            let over = at.is_some_and(|at| range.contains(&at));
                            let _ = hovered.update(cx, |bar, cx| {
                                if bar.album_hovered != over {
                                    bar.album_hovered = over;
                                    cx.notify();
                                }
                            });
                        })
                        .on_click(
                            vec![album_at.clone().unwrap_or_default()],
                            move |_, _, cx| {
                                let row = Arc::clone(&row);
                                let _ =
                                    opened.update(cx, |_, cx| cx.emit(BarEvent::OpenAlbum(row)));
                            },
                        );
                }
                let recording = track.recording_id;
                let said = track.rating;
                let loved = track.loved;
                let can_rate = self.player.read(cx).can_rate();
                let stars = crate::marks::stars(
                    "bar".into(),
                    stars_of(own.flatten(), loved),
                    self.star,
                    recording.is_some() && can_rate,
                    14.,
                    cx,
                    |bar: &mut Self, star, over, _| {
                        if over {
                            bar.star = Some(star);
                        } else if bar.star == Some(star) {
                            bar.star = None;
                        }
                    },
                    move |bar: &mut Self, action, cx| {
                        let Some(recording) = recording else { return };
                        bar.player.update(cx, |player, cx| {
                            player.star(recording.into(), said, None, loved, action, cx);
                        });
                    },
                );
                // The song playing's menu: where it is from, and its stars.
                // While it is open the block wears the menu's fill, reaching
                // a little past it.
                let shown = crate::menu::mark("now", window, cx);
                let summary = track.clone();
                div()
                    .id("now-playing")
                    .debug_selector(|| "bar-now".into())
                    .flex_1()
                    .min_w(px(SIDE))
                    .flex()
                    .items_center()
                    .gap(px(13.))
                    .whitespace_nowrap()
                    .when(shown > 0., |block| {
                        block
                            .rounded(px(9.))
                            .bg(crate::menu::fill(shown))
                            .shadow(vec![
                                gpui::BoxShadow::new(
                                    px(0.),
                                    px(0.),
                                    gpui::Hsla::from(crate::menu::fill(shown)),
                                )
                                .spread_radius(px(6.)),
                            ])
                    })
                    .on_mouse_down(
                        gpui::MouseButton::Right,
                        cx.listener(move |_, event: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            let entries = crate::menu::now_menu(&summary, cx);
                            crate::menu::popup(
                                "now".to_owned(),
                                entries,
                                event.position,
                                window,
                                cx,
                            );
                        }),
                    )
                    .child(
                        div()
                            .id("bar-cover")
                            .p(px(2.))
                            .m(px(-2.))
                            .size(px(54.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(cover)
                            .when(self.cover_away, |button| button.invisible())
                            .when_some(opens, |button, row| {
                                button
                                    .rounded(px(8.))
                                    .keyboard_button("Open album", theme::focus_ring())
                                    .active(theme::pressed)
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(BarEvent::OpenAlbum(Arc::clone(&row)));
                                    }))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().truncate().font_weight(FontWeight(600.)).child(title))
                            // While it waits, the output is not yet tried
                            // again: where the audio is coming from is the truer word.
                            .map(|words| match (trouble, getting) {
                                (_, Some(getting)) => words.child(
                                    div()
                                        .truncate()
                                        .text_size(px(13.))
                                        .text_color(theme::dim())
                                        .child(getting),
                                ),
                                (Some(trouble), None) => words.children(trouble_lines(trouble)),
                                (None, None) => words.child(
                                    div()
                                        .truncate()
                                        .text_size(px(13.))
                                        .text_color(theme::dim())
                                        .child(line),
                                ),
                            }),
                    )
                    .child(div().ml(px(10.)).mr(px(4.)).child(stars))
                    .into_any_element()
            }
            None => div()
                .debug_selector(|| "bar-now".into())
                .flex_1()
                .min_w(px(SIDE))
                .pl(px(6.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .font_weight(FontWeight(600.))
                        .text_color(theme::dim())
                        .child("Nothing playing"),
                )
                .map(|words| match trouble {
                    Some(trouble) => words.children(trouble_lines(trouble)),
                    None => words.child(
                        div()
                            .text_size(px(13.))
                            .text_color(theme::faint())
                            .opacity(self.ready_level)
                            .child("Double-click a song, or press Play"),
                    ),
                })
                .into_any_element(),
        };

        // Pointed at, a control that works turns to the ink.
        let player = self.player.clone();
        let act = move |doing: fn(&mut Player, &mut Context<Player>)| {
            let player = player.clone();
            move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut gpui::App| {
                player.update(cx, doing);
            }
        };
        let transport_toggle = |id: &'static str, label: &'static str, lit: bool| {
            let mut button = icon_button(id, id, label)
                .icon_size(16.)
                .tooltip_above()
                .lit(lit)
                .disabled(!on);
            if !lit {
                button = button.icon_color(theme::faint());
            }
            button
        };
        let shuffle_button = transport_toggle("shuffle", "Shuffle", shuffle)
            .variant(IconVariant::Toggle)
            .on_click(act(|player, cx| {
                let shuffle = player.state.as_ref().is_some_and(|state| state.shuffle);
                player.set_shuffle(!shuffle, cx);
            }));
        let repeat_label = match repeat {
            Repeat::Off => "Repeat off",
            Repeat::All => "Repeat all",
            Repeat::One => "Repeat one",
        };
        let repeat_button = transport_toggle("repeat", repeat_label, repeat != Repeat::Off)
            .on_click(act(|player, cx| player.cycle_repeat(cx)))
            .into_div()
            .relative()
            .when(repeat == Repeat::One, |button| {
                button.child(
                    div()
                        .absolute()
                        .top_0()
                        .right(px(1.))
                        .text_size(px(9.))
                        .line_height(px(9.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme::acc())
                        .child("1"),
                )
            });
        // Already in the ink, a step lightens under the pointer like Play
        // (no hover pill), keeping a 28-pt hit target without changing row spacing.
        let step = |id: &'static str,
                    label: &'static str,
                    forward: bool,
                    doing: fn(&mut Player, &mut Context<Player>)| {
            icon_button(id, id, label)
                .icon_size(17.)
                .icon_color(theme::ink())
                .hover_fade()
                .tooltip_above()
                .disabled(!on)
                .shortcut(crate::frame::skip_shortcut(forward))
                .on_click(act(doing))
                .into_div()
                .mx(px(-5.5))
        };
        let previous = step("previous", "Previous track", false, |p, cx| {
            p.skip(SkipDirection::Previous, cx)
        });
        let next = step("next", "Next track", true, |p, cx| {
            p.skip(SkipDirection::Next, cx)
        });
        let play = icon_button(
            "play",
            if playing { "pause" } else { "play" },
            if playing { "Pause" } else { "Play" },
        )
        .variant(IconVariant::Solid)
        .square(34.)
        .icon_size(13.)
        .shape(IconShape::Circle)
        .tooltip_above()
        .disabled(!on)
        .shortcut("Space")
        .on_click(act(Player::toggle));

        let scrub_row = match &self.scrub_slot {
            Some(slot) if !self.inline_scrub => {
                let slot = slot.clone();
                div()
                    .w_full()
                    .relative()
                    .font_family(crate::platform::UI_FONT)
                    .text_size(px(11.5))
                    .line_height(gpui::relative(1.4))
                    .font_features(tabular())
                    .child(div().invisible().child("0:00"))
                    .child(
                        canvas(move |bounds, _, _| slot.set(Some(bounds)), |_, _, _, _| {})
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full(),
                    )
                    .into_any_element()
            }
            slot => {
                if let Some(slot) = slot {
                    slot.set(None);
                }
                self.scrub.clone().into_any_element()
            }
        };

        let mut lean_back = icon_button("lean-back", "leanBack", "Lean back")
            .size(IconSize::Md)
            .tooltip_above()
            .disabled(!on)
            .on_click(cx.listener(|_, _, _, cx| cx.emit(BarEvent::LeanBack)));
        if let Some(key) = crate::frame::shortcut(&crate::frame::LeanBack, window) {
            lean_back = lean_back.shortcut(key);
        }
        if animating {
            window.request_animation_frame();
        }
        ritornel_ui::tab_group(
            4,
            div()
                .id("player-bar")
                .role(gpui::Role::Toolbar)
                .aria_label("Playback controls")
                .h(px(PLAYER_BAR))
                .flex_none()
                .flex()
                .items_center()
                .gap(px(24.))
                .pl(px(14.))
                .pr(px(22.))
                // Over a colour the page borrows, the colour runs on behind the bar.
                // Nothing scrolls under the bar: the wash and its veil, already
                // blurred, are all there is, so no extra backdrop blur is needed.
                .bg(if self.washed {
                    gpui::Rgba {
                        a: 0.72,
                        ..theme::bar_bg()
                    }
                } else {
                    theme::bar_bg()
                })
                .border_t_1()
                .border_color(theme::line())
                .child(now_playing)
                // The transport gives way first as the window narrows, down to
                // what its buttons need, so the sides keep their room and it
                // stays in the middle.
                .child(ritornel_ui::tab_group(
                    1,
                    div()
                        .debug_selector(|| "bar-transport".into())
                        .w(px(TRANSPORT))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(22.))
                                .child(shuffle_button)
                                .child(previous)
                                .child(play)
                                .child(next)
                                .child(repeat_button),
                        )
                        .child(scrub_row),
                ))
                .child(ritornel_ui::tab_group(
                    3,
                    div()
                        .debug_selector(|| "bar-side".into())
                        .flex_1()
                        .min_w(px(SIDE))
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(6.))
                        .child(self.speaker.clone())
                        .child(self.up_next_button(window, cx))
                        .child(lean_back),
                )),
        )
    }
}

/// What the bar says while the sound output isn't working, in two lines
/// short enough for the bar: what is wrong and since when, with the
/// system's words for it last, where they can be cut short; then what to
/// do. On a song, Play tries the output again.
fn output_trouble(
    name: &str,
    problem: &OutputProblem,
    on: bool,
    clock: &Clock,
) -> (String, String) {
    let what = match name {
        "" | "default" => "Sound output",
        name => name,
    };
    let mut wrong = format!(
        "{what} isn’t working since {}",
        when(problem.began_at_ms, clock)
    );
    let detail = problem.detail.trim();
    if !detail.is_empty() {
        wrong = format!("{wrong}: {detail}");
    }
    let then = if on {
        "Check that it’s connected, then press Play"
    } else {
        "Check that it’s connected, then play a song"
    };
    (wrong, then.to_owned())
}

/// The two lines of [`output_trouble`], or of a place's trouble, set close
/// enough that with the title they stand no taller than the cover: what is
/// wrong in its status's colour, amber for a place out of reach and red for
/// an output that failed.
fn trouble_lines(((wrong, then), status): ((String, String), Status)) -> [gpui::Div; 2] {
    [
        div()
            .truncate()
            .text_size(px(13.))
            .line_height(px(16.))
            .text_color(status.text())
            .child(wrong),
        div()
            .truncate()
            .text_size(px(11.5))
            .line_height(px(14.))
            .text_color(theme::faint())
            .child(then),
    ]
}

/// How long a notice takes to come up, in seconds, and how far it comes, in
/// points.
const RISE: f32 = 0.22;
const HOP: f32 = 8.;
/// How far above the window's foot it rests, in points.
const TOAST: f32 = 92.;

/// How far a notice still has to come up, and how much of it shows, `shown`
/// seconds after it was said. With motion reduced (`still`) it only fades in.
fn risen(shown: f32, still: bool) -> (f32, f32) {
    let eased = crate::shell::bezier(0.2, 0.7, 0.2, 1., (shown / RISE).min(1.));
    (if still { 0. } else { HOP * (1. - eased) }, eased)
}

/// A notice over the player bar (`notices.rs`): a pill in the page's ink,
/// centred, after its mark if it has one, that comes up a short hop.
pub(crate) fn toast(
    notice: &Notice,
    above_tracks: bool,
    width: f32,
    still: bool,
    window: &mut Window,
) -> impl IntoElement + use<> {
    let shown = notice.since.elapsed().as_secs_f32();
    if shown < RISE {
        window.request_animation_frame();
    }
    let (hop, opacity) = risen(shown, still);
    let pill = match notice.mark {
        Some(mark) => crate::marks::said_on_ink(mark, notice.text.clone()),
        None => div()
            .flex()
            .items_center()
            .gap(px(theme::space::XL))
            .child(div().min_w_0().truncate().child(notice.text.clone()))
            .children(notice.undo.clone().map(|undo| {
                div()
                    .id("notice-undo")
                    .debug_selector(|| "notice-undo".into())
                    .flex_none()
                    .cursor_pointer()
                    .px(px(4.))
                    .rounded(px(theme::radius::SM))
                    .keyboard_button("Undo", theme::bg())
                    .hover(|s| s.underline())
                    .on_click(move |_, _, cx| undo(cx))
                    .child("Undo")
            })),
    };
    div()
        .absolute()
        .left_0()
        .w(px(width))
        .when(above_tracks, |t| t.top(px(crate::upnext::TOP + hop)))
        .when(!above_tracks, |t| t.bottom(px(TOAST - hop)))
        .flex()
        .justify_center()
        .child(
            pill.debug_selector(|| "toast".into())
                .when(notice.undo.is_some(), |pill| {
                    pill.occlude()
                        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
                })
                .max_w(px(width * 0.7))
                .px(px(16.))
                .py(px(10.))
                .rounded_full()
                .bg(theme::ink())
                .text_color(theme::bg())
                .text_size(px(theme::text::NOTICE))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .opacity(opacity)
                .shadow(theme::elevation::toast()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn undo_blocks_the_button_beneath_it(cx: &mut gpui::TestAppContext) {
        struct Page {
            under: Rc<Cell<usize>>,
            notice: Notice,
        }
        impl Render for Page {
            fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let under = Rc::clone(&self.under);
                let width = window.viewport_size().width.into();
                div()
                    .relative()
                    .size_full()
                    .child(div().id("under").size_full().on_click(move |_, _, _| {
                        under.set(under.get() + 1);
                    }))
                    .child(toast(&self.notice, false, width, true, window))
            }
        }
        let under = Rc::new(Cell::new(0));
        let undo = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view(|_, _| {
            let clicks = Rc::clone(&undo);
            Page {
                under: Rc::clone(&under),
                notice: Notice {
                    text: "Cover changed".into(),
                    mark: None,
                    hub_away: false,
                    since: Instant::now(),
                    undo: Some(Rc::new(move |_| clicks.set(clicks.get() + 1))),
                },
            }
        });
        assert!(cx.refresh().is_ok());
        let button = cx
            .debug_bounds("notice-undo")
            .unwrap_or_else(|| unreachable!());
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        assert_eq!((undo.get(), under.get()), (1, 0));
        cx.simulate_click(gpui::point(px(10.), px(10.)), gpui::Modifiers::none());
        assert_eq!((undo.get(), under.get()), (1, 1));
    }

    struct Host(Entity<PlayerBar>);

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().flex().flex_col().child(self.0.clone())
        }
    }

    #[gpui::test]
    fn hub_return_retries_the_missing_cover_once(cx: &mut gpui::TestAppContext) {
        use crate::net::{Net, NoArt};
        use crate::places::tests::{Answers, rig, scripted};

        let rig = rig(cx, None);
        let (client, _) = scripted(Answers::default(), None);
        let bar = cx.new(|cx| PlayerBar::new(rig.link.clone(), rig.player, rig.places, cx));
        let restate = |answers, cx: &mut gpui::TestAppContext| {
            let net = Net::satellite(client.clone(), answers);
            rig.link
                .update(cx, |_, cx| cx.emit(LinkEvent::Restated(Arc::new(net))));
        };
        let art = Id::from_bytes([8; 16]);
        let now = Instant::now();
        let miss = |bar: &mut PlayerBar, _: &mut Context<PlayerBar>| {
            let token = bar
                .covers
                .want(art, 50, now)
                .unwrap_or_else(|| unreachable!());
            bar.covers.land(art, 50, token, Err(NoArt::Missing), now);
        };
        restate(false, cx);
        bar.update(cx, miss);
        restate(true, cx);
        bar.update(cx, miss);
        restate(true, cx);
        bar.update(cx, |bar, _| {
            assert!(bar.covers.want(art, 50, now).is_none())
        });
    }

    #[gpui::test]
    fn the_bar_fits_the_narrowest_window_with_equal_sides(cx: &mut gpui::TestAppContext) {
        use gpui::{VisualContext as _, size};

        let link = cx.update(crate::link::unlinked);
        let (_host, cx) = cx.add_window_view(|_, cx| {
            let notices = cx.new(|_| crate::notices::Notices::default());
            let player = cx.new(|cx| Player::new(&link, notices.clone(), cx));
            let places = cx.new(|cx| Places::new(&link, player.clone(), notices, cx));
            Host(cx.new(|cx| PlayerBar::new(link.clone(), player, places, cx)))
        });
        // The narrowest window, one where the transport just has its width,
        // and a wide one.
        for width in [860., 1004., 1440.] {
            cx.simulate_window_resize(cx.window_handle(), size(px(width), px(200.)));
            assert!(cx.refresh().is_ok());
            let mut bounds = |name: &'static str| {
                let bounds = cx.debug_bounds(name);
                assert!(bounds.is_some(), "{name} is drawn at {width}");
                bounds.unwrap_or_default()
            };
            let (now, transport, side) = (
                bounds("bar-now"),
                bounds("bar-transport"),
                bounds("bar-side"),
            );
            let at = |pixels: Pixels| f32::from(pixels);
            assert!(
                at(now.left()) >= 14. - 0.5,
                "the song starts in the window at {width}"
            );
            assert!(
                at(side.right()) <= width - 22. + 0.5,
                "the side ends in the window at {width}"
            );
            assert!(at(now.size.width) >= SIDE - 0.5 && at(side.size.width) >= SIDE - 0.5);
            let room = width - 14. - 22. - 2. * 24. - 2. * SIDE;
            let expected = TRANSPORT.min(room);
            // Narrowed, the sides keep their least alike, the transport between them.
            if room <= TRANSPORT {
                assert!(
                    (at(now.size.width) - SIDE).abs() < 0.5
                        && (at(side.size.width) - SIDE).abs() < 0.5,
                    "the sides keep {SIDE} at {width}: {now:?} {side:?}"
                );
            }
            assert!(
                (at(transport.size.width) - expected).abs() < 0.5,
                "the transport is {:?} wide at {width}, not {expected}",
                transport.size.width
            );
        }
    }

    #[test]
    fn a_seek_drag_expires_when_its_entry_changes() {
        let entry = Id::from_bytes([1; 16]);
        let drag = SeekDrag {
            entry,
            duration: 20_000,
            fraction: 0.75,
        };
        assert!(drag.for_entry(Some(entry)));
        assert_eq!(drag.position(), 15_000);
        assert!(!drag.for_entry(Some(Id::from_bytes([2; 16]))));
        assert!(!drag.for_entry(None));
    }

    #[test]
    fn an_output_that_is_not_working_says_what_since_when_and_what_to_do() {
        // 15 November 2026, 21:00 UTC, and the hour after.
        let since = 1_794_776_400_000;
        let clock = Clock {
            now: since + 3_600_000,
            zone: jiff::tz::TimeZone::UTC,
            style: Style {
                hour12: true,
                month_first: true,
            },
        };
        let mut problem = OutputProblem {
            began_at_ms: since,
            detail: "no device is there".to_owned(),
            reason: None,
            source: None,
        };
        assert_eq!(
            output_trouble("default", &problem, true, &clock),
            (
                "Sound output isn’t working since today at 9:00 PM: no device is there".to_owned(),
                "Check that it’s connected, then press Play".to_owned()
            )
        );
        // A device by its name; with nothing on, Play has nothing to go on with.
        let (wrong, then) = output_trouble("Desk Speakers", &problem, false, &clock);
        assert!(
            wrong.starts_with("Desk Speakers isn’t working since"),
            "{wrong}"
        );
        assert_eq!(then, "Check that it’s connected, then play a song");
        // With no words from the system, no colon hangs at the end.
        problem.detail = " ".to_owned();
        let (wrong, _) = output_trouble("", &problem, true, &clock);
        assert_eq!(wrong, "Sound output isn’t working since today at 9:00 PM");
    }

    #[test]
    fn a_notice_hops_up_and_with_motion_reduced_only_fades_in() {
        let (hop, opacity) = risen(0., false);
        assert!((hop - HOP).abs() < 1e-3 && opacity < 1e-3);
        let (hop, opacity) = risen(RISE / 4., false);
        assert!(hop > 0. && hop < HOP && opacity > 0. && opacity < 1.);
        let (hop, opacity) = risen(RISE, false);
        assert!(hop.abs() < 1e-3 && (opacity - 1.).abs() < 1e-3);
        for shown in [0., RISE / 4., RISE, 10.] {
            let (hop, opacity) = risen(shown, true);
            assert_eq!(hop, 0.);
            assert_eq!(opacity, risen(shown, false).1);
        }
    }

    #[gpui::test]
    fn a_notice_rests_over_the_bar_after_its_mark(cx: &mut gpui::TestAppContext) {
        struct Toast(Notice);
        impl Render for Toast {
            fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let width = f32::from(window.viewport_size().width);
                div()
                    .size_full()
                    .relative()
                    .child(toast(&self.0, false, width, true, window))
            }
        }
        let mut drawn = |mark: Option<crate::marks::Mark>| {
            let (_, cx) = cx.add_window_view(|_, _| {
                Toast(Notice {
                    text: "That did not work".into(),
                    mark,
                    hub_away: false,
                    undo: None,
                    since: Instant::now(),
                })
            });
            assert!(cx.refresh().is_ok());
            let bounds = cx.debug_bounds("toast");
            assert!(bounds.is_some(), "the notice is drawn");
            let bounds = bounds.unwrap_or_default();
            // With motion reduced it is where it rests from the start.
            let height = cx.update(|window, _| window.viewport_size().height);
            assert_eq!(height - bounds.bottom(), px(TOAST));
            bounds.size
        };
        let plain = drawn(None);
        let marked = drawn(Some(Status::Fail.into()));
        assert_eq!(plain.height, marked.height);
        assert!(marked.width > plain.width + px(crate::marks::SAID));
    }

    #[test]
    fn next_scrub_delay_quantizes_wakes_and_hits_every_clock_second() {
        let simulate = |duration_ms: u64, track_px: f32, window_ms: u64| -> (usize, usize) {
            let mut pos = 0_u64;
            let mut ticks = 0_usize;
            let mut last_clock = clock(0);
            let mut transitions = 0_usize;
            while pos < window_ms {
                let wait = next_scrub_delay(pos, duration_ms, Some(track_px), false);
                let next_pos = pos + wait.as_millis() as u64;
                if next_pos > window_ms {
                    break;
                }
                pos = next_pos.min(duration_ms);
                ticks += 1;
                let now_clock = clock(pos);
                if now_clock != last_clock {
                    transitions += 1;
                    last_clock = now_clock;
                }
            }
            (ticks, transitions)
        };

        // 4 min track at 1x (364 px, ~659 ms/px): ~129 wakes/min vs 240 at 4 Hz (-46%).
        let (ticks_1x, secs_1x) = simulate(240_000, 364., 60_000);
        assert!(ticks_1x <= 135, "1x ticks in 60s: {ticks_1x}");
        assert_eq!(secs_1x, 60);

        // 4 min track at 2x (728 px, ~330 ms/px): still reduces wakes while hitting every second.
        let (ticks_2x, secs_2x) = simulate(240_000, 728., 60_000);
        assert!(ticks_2x <= 210, "2x ticks in 60s: {ticks_2x}");
        assert_eq!(secs_2x, 60);

        // 10 min track at 2x (728 px, ~824 ms/px): ~115 wakes/min vs 240 (-52%).
        let (ticks_10m, secs_10m) = simulate(600_000, 728., 60_000);
        assert!(ticks_10m <= 125, "10m 2x ticks in 60s: {ticks_10m}");
        assert_eq!(secs_10m, 60);

        // 30 min track at 2x (728 px, ~2473 ms/px): ~75 wakes/min vs 240 (-69%).
        let (ticks_long, secs_long) = simulate(1_800_000, 728., 60_000);
        assert!(ticks_long <= 85, "30m 2x ticks in 60s: {ticks_long}");
        assert_eq!(secs_long, 60);

        // The clock alone asks once a second all along a track, its middle too,
        // and where its length is unknown.
        for duration_ms in [240_000, 0] {
            for pos in (505..239_000).step_by(1_000) {
                let wait = next_scrub_delay(pos, duration_ms, Some(728.), true);
                assert_eq!(wait, Duration::from_secs(1), "{pos} of {duration_ms}");
            }
        }

        // Short track never wakes faster than SCRUB_TICK for pixel steps.
        assert!(next_scrub_delay(0, 20_000, Some(728.), false) >= SCRUB_TICK);

        // Clamped at a duration ending just before a 500 ms clock edge never spins.
        assert_eq!(
            next_scrub_delay(10_499, 10_499, Some(728.), false),
            Duration::from_secs(1)
        );

        // Before layout (`track_px = None`), falls back cleanly.
        assert!(
            next_scrub_delay(0, 240_000, None, false) <= SCRUB_TICK + Duration::from_millis(10)
        );
    }
}
