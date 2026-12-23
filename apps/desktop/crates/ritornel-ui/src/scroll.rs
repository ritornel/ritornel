//! Shared vertical [`ScrollView`] with real overlay scrollbars, elastic
//! overscroll physics ([`crate::elastic`]), thumb dragging, track click-to-jump,
//! hover wake, and reduced-motion-aware auto-fade.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Bounds, Context, Corners, ElementId, Entity, FocusHandle, Hitbox,
    HitboxBehavior, InteractiveElement, IntoElement, Keystroke, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, RenderOnce, Rgba, Role, ScrollEvent,
    SharedString, StatefulInteractiveElement, Styled, Task, WeakEntity, Window, canvas, div, fill,
    point, prelude::FluentBuilder as _, px, size,
};

use crate::a11y::{autoscroll_on_focus, reveal_delta};
use crate::elastic::{Elastic, Wheel};

/// Hit-target width of the right-edge scrollbar rail, in points.
const RAIL_WIDTH: f32 = 14.;
/// Resting thumb thickness, in points.
const THUMB_WIDTH: f32 = 6.;
/// Hovered or dragged thumb thickness, in points.
const THUMB_HOVER_WIDTH: f32 = 8.;
/// Margin between the thumb's right edge and the rail's right edge, in points.
const THUMB_RIGHT_MARGIN: f32 = 3.;
/// Vertical inset at top and bottom of the scrollbar track, in points.
const TRACK_MARGIN: f32 = 4.;
/// Minimum thumb height so long pages stay easy to grab, in points.
const MIN_THUMB: f32 = 32.;
/// Minimum compressed thumb height during deep elastic overscroll, in points.
const MIN_OVERSCROLL_THUMB: f32 = 18.;
/// How long the scrollbar stays fully visible after scrolling stops.
const HOLD_DURATION: Duration = Duration::from_millis(900);
/// How long the scrollbar takes to fade out after [`HOLD_DURATION`].
const FADE_DURATION: Duration = crate::theme::motion::dur(crate::theme::motion::SLOW_MS);
/// Overflow threshold below which no scrollbar is shown.
const OVERFLOW_EPSILON: f32 = 0.5;

/// Palette colours for the [`ScrollView`] overlay scrollbar.
#[derive(Debug, Clone, Copy)]
pub struct ScrollbarStyle {
    /// Thumb fill while visible at rest after scrolling.
    pub thumb: Rgba,
    /// Thumb fill while hovered or dragged.
    pub thumb_hover: Rgba,
    /// Subtle rail background while hovered or dragged.
    pub track_hover: Rgba,
}

/// Computed vertical scrollbar thumb geometry in track-local coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ThumbGeometry {
    top: f32,
    len: f32,
    base_len: f32,
    travel: f32,
    max: f32,
}

impl ThumbGeometry {
    /// Computes thumb metrics for a track of `track` points, returning `None`
    /// when `content` fits inside `viewport`.
    fn compute(track: f32, viewport: f32, content: f32, top: f32, stretch: f32) -> Option<Self> {
        let max = (content - viewport).max(0.);
        if max <= OVERFLOW_EPSILON || track <= 0. || viewport <= 0. {
            return None;
        }
        let ratio = (viewport / content).clamp(0., 1.);
        let base_len = (ratio * track).clamp(MIN_THUMB.min(track), track);
        let travel = (track - base_len).max(0.);
        let (thumb_top, len) = if stretch != 0. {
            let len = (base_len - stretch.abs()).max(MIN_OVERSCROLL_THUMB.min(base_len));
            let y = if stretch < 0. {
                0.
            } else {
                (track - len).max(0.)
            };
            (y, len)
        } else {
            ((top / max).clamp(0., 1.) * travel, base_len)
        };
        Some(Self {
            top: thumb_top,
            len,
            base_len,
            travel,
            max,
        })
    }

    /// Maps a track-local thumb top coordinate to a clamped scroll offset.
    fn scroll_top_for_thumb_y(self, thumb_y: f32) -> f32 {
        if self.travel <= 0. {
            0.
        } else {
            (thumb_y / self.travel).clamp(0., 1.) * self.max
        }
    }
}

/// Per-frame scroll values prepared by [`ScrollState::frame`].
#[derive(Debug, Clone, Copy)]
pub struct ScrollFrame {
    /// Clamped logical scroll offset (`0..=max`), used for sticky layout and culling.
    pub top: f32,
    /// Visual scroll offset (`top + elastic`), used for content translation and banners.
    pub shown: f32,
    /// Whether an elastic spring or scrollbar fade-out needs another frame.
    pub animating: bool,
}

#[derive(Debug, Default)]
struct LayoutMetrics {
    viewport: Cell<f32>,
    height: Cell<f32>,
    head: Cell<Option<f32>>,
}

/// Entity owning scroll offset, elastic overscroll state, measured content
/// geometry, and overlay scrollbar interaction/auto-fade state.
#[derive(Debug, Default)]
pub struct ScrollState {
    top: f32,
    metrics: Rc<LayoutMetrics>,
    revealed: Rc<RefCell<Option<FocusHandle>>>,
    elastic: Elastic,
    hovered: bool,
    drag_grab: Option<f32>,
    last_active: Option<Instant>,
    fade_timer: Option<Task<()>>,
}

impl ScrollState {
    /// Creates scroll state resting at the top with the scrollbar hidden.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clamped logical scroll offset.
    pub fn top(&self) -> f32 {
        self.top
    }

    /// Displayed scroll offset including any active elastic overscroll stretch.
    pub fn shown(&self) -> f32 {
        self.top + self.elastic.shown()
    }

    /// Top of the scrolled content in window coordinates, once laid out.
    pub fn head(&self) -> Option<f32> {
        self.metrics.head.get()
    }

    /// Maximum logical scroll offset for the current viewport and content height.
    pub fn max(&self) -> f32 {
        (self.metrics.height.get() - self.metrics.viewport.get()).max(0.)
    }

    /// Advances elastic and scrollbar fade state for this render pass and
    /// schedules another animation frame when needed.
    pub fn frame(
        &mut self,
        viewport: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ScrollFrame {
        self.metrics.viewport.set(viewport);
        let max = self.max();
        self.top = self.top.clamp(0., max);
        if max <= OVERFLOW_EPSILON {
            self.clear_interaction();
        }
        let now = cx.background_executor().now();
        let animating = self.elastic.step(now) | self.scrollbar_opacity(now, cx.reduce_motion()).1;
        if animating {
            window.request_animation_frame();
        }
        ScrollFrame {
            top: self.top,
            shown: self.shown(),
            animating,
        }
    }

    /// Applies a wheel or touchpad scroll event.
    pub fn wheel(&mut self, wheel: Wheel, cx: &mut Context<Self>) {
        let max = self.max();
        let now = cx.background_executor().now();
        self.elastic.scroll_at(&mut self.top, wheel, max, now);
        if max > OVERFLOW_EPSILON && (wheel.dy != 0. || self.elastic.shown() != 0.) {
            self.mark_active(now, cx);
        }
        cx.notify();
    }

    /// Jumps the scroll offset by `dy` without elastic overscroll (for scripts
    /// and keyboard navigation).
    pub fn jump(&mut self, dy: f32, viewport: f32, cx: &mut Context<Self>) {
        self.metrics.viewport.set(viewport);
        self.elastic.reset();
        let max = self.max();
        self.top = (self.top + dy).clamp(0., max);
        if max > OVERFLOW_EPSILON {
            self.mark_active(cx.background_executor().now(), cx);
        }
        cx.notify();
    }

    /// Shifts the scroll offset by `dy` within the current viewport bounds
    /// without waking the scrollbar (e.g. bringing a marked row into view).
    pub fn shift(&mut self, dy: f32) {
        self.elastic.reset();
        self.top = (self.top + dy).clamp(0., self.max());
    }

    /// Adjusts scroll offset and known content height together when content
    /// above or below the viewport grows or shrinks (e.g. prepending older
    /// sessions or expanding a collapsed gap), preserving visual position and
    /// active scroll momentum without clamping against stale layout metrics.
    pub fn adjust_content(&mut self, dy: f32, new_height: f32) {
        self.metrics.height.set(new_height.max(0.));
        self.top = (self.top + dy).clamp(0., self.max());
    }

    /// Jumps directly to `top` against an already-known `new_height` without
    /// waiting for the next layout pass or waking the scrollbar (used when
    /// landing on or restoring a known position in a virtualized feed).
    pub fn set_top_with_height(&mut self, top: f32, new_height: f32) {
        self.elastic.reset();
        self.metrics.height.set(new_height.max(0.));
        self.top = top.clamp(0., self.max());
    }

    /// Clears transient elastic overscroll, scrollbar drag/hover, and focus
    /// tracking while keeping the logical scroll offset `top`.
    pub fn settle(&mut self) {
        self.elastic.reset();
        self.clear_interaction();
        self.last_active = None;
        *self.revealed.borrow_mut() = None;
    }

    /// Handles unmodified keyboard scroll keys (`PageUp`, `PageDown`, `Home`,
    /// `End`, `Up`, `Down`). Returns `true` when the key was consumed.
    pub fn scroll_key(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> bool {
        let vp = self.metrics.viewport.get();
        let max = (self.metrics.height.get() - vp).max(0.);
        if keystroke.modifiers.modified() || vp <= 0. || max <= OVERFLOW_EPSILON {
            return false;
        }
        let page = (vp * 0.85).max(64.);
        let dy = match keystroke.key.as_str() {
            "pageup" => -page,
            "pagedown" => page,
            "home" => -self.top,
            "end" => max - self.top,
            "up" => -64.,
            "down" => 64.,
            _ => return false,
        };
        self.jump(dy, vp, cx);
        true
    }

    /// Computes scrollbar opacity (`0.0..=1.0`) and whether fade-out is in flight.
    fn scrollbar_opacity(&self, now: Instant, reduce_motion: bool) -> (f32, bool) {
        if self.max() <= OVERFLOW_EPSILON {
            return (0., false);
        }
        if self.hovered || self.drag_grab.is_some() {
            return (1., false);
        }
        let Some(active_at) = self.last_active else {
            return (0., false);
        };
        let elapsed = now.saturating_duration_since(active_at);
        if elapsed < HOLD_DURATION {
            return (1., false);
        }
        if reduce_motion || elapsed >= HOLD_DURATION + FADE_DURATION {
            return (0., false);
        }
        let t = elapsed.saturating_sub(HOLD_DURATION).as_secs_f32() / FADE_DURATION.as_secs_f32();
        ((1. - t).clamp(0., 1.), true)
    }

    /// Computes current thumb geometry for a rail of `rail_height` points.
    fn thumb_geometry(&self, rail_height: f32) -> Option<ThumbGeometry> {
        let track_len = (rail_height - 2. * TRACK_MARGIN).max(0.);
        ThumbGeometry::compute(
            track_len,
            self.metrics.viewport.get(),
            self.metrics.height.get(),
            self.top,
            self.elastic.shown(),
        )
    }

    fn mark_active(&mut self, now: Instant, cx: &mut Context<Self>) {
        self.last_active = Some(now);
        if self.hovered || self.drag_grab.is_some() {
            self.fade_timer = None;
            return;
        }
        self.fade_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOLD_DURATION).await;
            let _ = this.update(cx, |_, cx| cx.notify());
        }));
    }

    fn on_track_mouse_down(&mut self, track_y: f32, rail_h: f32, cx: &mut Context<Self>) {
        let Some(geom) = self.thumb_geometry(rail_h) else {
            return;
        };
        self.elastic.reset();
        self.drag_grab = Some(if track_y >= geom.top && track_y <= geom.top + geom.len {
            track_y - geom.top
        } else {
            let desired = (track_y - geom.base_len / 2.).clamp(0., geom.travel);
            self.top = geom.scroll_top_for_thumb_y(desired);
            (track_y - desired).clamp(0., geom.base_len)
        });
        self.hovered = true;
        self.mark_active(cx.background_executor().now(), cx);
        cx.notify();
    }

    /// Returns `true` when an active thumb drag consumed the move event.
    fn on_mouse_move(
        &mut self,
        track_y: f32,
        rail_h: f32,
        pressed: Option<MouseButton>,
        over_rail: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(grab) = self.drag_grab {
            if pressed != Some(MouseButton::Left) {
                self.on_mouse_up(over_rail, cx);
                return false;
            }
            if let Some(geom) = self.thumb_geometry(rail_h) {
                let desired = (track_y - grab).clamp(0., geom.travel);
                let next = geom.scroll_top_for_thumb_y(desired);
                if (next - self.top).abs() > f32::EPSILON {
                    self.top = next;
                    self.last_active = Some(cx.background_executor().now());
                    cx.notify();
                }
            }
            return true;
        }
        if self.hovered != over_rail {
            self.hovered = over_rail;
            if over_rail || self.last_active.is_some() {
                self.mark_active(cx.background_executor().now(), cx);
            }
            cx.notify();
        }
        false
    }

    fn clear_interaction(&mut self) {
        self.hovered = false;
        self.drag_grab = None;
        self.fade_timer = None;
    }

    fn on_mouse_up(&mut self, over_rail: bool, cx: &mut Context<Self>) {
        if self.drag_grab.take().is_none() {
            return;
        }
        self.hovered = over_rail;
        self.mark_active(cx.background_executor().now(), cx);
        cx.notify();
    }
}

/// Wheel-event conversion function supplied by the host app (letting the host
/// enrich GPUI scroll events with native platform gesture/momentum details).
pub type WheelReader = fn(&ScrollEvent) -> Wheel;

fn default_wheel(event: &ScrollEvent) -> Wheel {
    Wheel::from_gpui(event, false, None)
}

fn scale_alpha(color: Rgba, factor: f32) -> Rgba {
    Rgba {
        a: (color.a * factor).clamp(0., 1.),
        ..color
    }
}

fn paint_scrollbar(
    bounds: Bounds<Pixels>,
    bar_state: &WeakEntity<ScrollState>,
    style: ScrollbarStyle,
    body_opacity: f32,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(state) = bar_state.upgrade() else {
        return;
    };
    let s = state.read(cx);
    let (raw, _) = s.scrollbar_opacity(cx.background_executor().now(), cx.reduce_motion());
    let opacity = raw * body_opacity;
    if opacity <= 0.001 {
        return;
    }
    let Some(geom) = s.thumb_geometry(f32::from(bounds.size.height)) else {
        return;
    };
    let active = s.hovered || s.drag_grab.is_some();
    if active {
        window.paint_quad(fill(bounds, scale_alpha(style.track_hover, opacity)));
    }
    let (thumb_w, color) = if active {
        (THUMB_HOVER_WIDTH, style.thumb_hover)
    } else {
        (THUMB_WIDTH, style.thumb)
    };
    let x = bounds.right() - px(THUMB_RIGHT_MARGIN + thumb_w);
    let y = bounds.origin.y + px(TRACK_MARGIN + geom.top);
    let thumb = Bounds::new(point(x, y), size(px(thumb_w), px(geom.len)));
    window.paint_quad(
        fill(thumb, scale_alpha(color, opacity)).corner_radii(Corners::all(px(thumb_w / 2.))),
    );
}

fn bind_scrollbar_events(
    bounds: Bounds<Pixels>,
    hitbox: Hitbox,
    bar_state: WeakEntity<ScrollState>,
    window: &mut Window,
) {
    let rail_h = f32::from(bounds.size.height);
    let track_y = move |y: Pixels| f32::from(y - bounds.origin.y) - TRACK_MARGIN;

    let (down_state, down_hitbox) = (bar_state.clone(), hitbox.clone());
    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
        if phase.bubble() && event.button == MouseButton::Left && down_hitbox.is_hovered(window) {
            cx.stop_propagation();
            let y = track_y(event.position.y);
            let _ = down_state.update(cx, |s, cx| s.on_track_mouse_down(y, rail_h, cx));
        }
    });

    let (move_state, move_hitbox) = (bar_state.clone(), hitbox.clone());
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
        if phase.bubble() {
            let (over, y) = (move_hitbox.is_hovered(window), track_y(event.position.y));
            let _ = move_state.update(cx, |s, cx| {
                if s.on_mouse_move(y, rail_h, event.pressed_button, over, cx) {
                    cx.stop_propagation();
                }
            });
        }
    });

    window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
        if phase.bubble() && event.button == MouseButton::Left {
            let over = hitbox.is_hovered(window);
            let _ = bar_state.update(cx, |s, cx| s.on_mouse_up(over, cx));
        }
    });
}

/// Shared vertical scroll container with measured content height, elastic
/// rubber-banding, optional banner overlay, and real draggable overlay scrollbar.
///
/// When content overflows the viewport, the scrollbar rail claims a 14-point
/// `HitboxBehavior::Normal` strip along the right edge (inset by
/// [`ScrollView::scrollbar_inset`]): left clicks there drag or jump the thumb
/// even while the thumb is faded out, while overlays using `.occlude()` still
/// win hit-testing above it. Keep interactive page controls out of that strip.
#[derive(IntoElement)]
pub struct ScrollView {
    id: ElementId,
    state: Entity<ScrollState>,
    width: f32,
    style: ScrollbarStyle,
    wheel: WheelReader,
    hop: f32,
    body_opacity: f32,
    scrollbar_inset: f32,
    top_inset: f32,
    content: AnyElement,
    wrap_content: Option<Box<dyn FnOnce(AnyElement) -> AnyElement>>,
    overlay: Option<AnyElement>,
    aria_label: Option<SharedString>,
}

impl std::fmt::Debug for ScrollView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScrollView")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl ScrollView {
    /// Creates a scroll container bound to `state` at layout width `width`.
    pub fn new(
        id: impl Into<ElementId>,
        state: Entity<ScrollState>,
        width: f32,
        style: ScrollbarStyle,
        content: impl IntoElement,
    ) -> Self {
        Self {
            id: id.into(),
            state,
            width,
            style,
            wheel: default_wheel,
            hop: 0.,
            body_opacity: 1.,
            scrollbar_inset: 0.,
            top_inset: 0.,
            content: content.into_any_element(),
            wrap_content: None,
            overlay: None,
            aria_label: None,
        }
    }

    /// Accessible region label exposed to assistive technology.
    pub fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.aria_label = Some(label.into());
        self
    }

    /// Sets the platform wheel reader (e.g. AppKit rubber-band scroll details).
    pub fn wheel_reader(mut self, wheel: WheelReader) -> Self {
        self.wheel = wheel;
        self
    }

    /// Sets page-transition vertical hop and opacity applied to scrolled content
    /// and the overlay scrollbar.
    pub fn transition(mut self, hop: f32, body_opacity: f32) -> Self {
        self.hop = hop;
        self.body_opacity = body_opacity;
        self
    }

    /// Right-edge inset for the scrollbar rail (e.g. clearing a docked side rail).
    pub fn scrollbar_inset(mut self, inset: f32) -> Self {
        self.scrollbar_inset = inset;
        self
    }

    /// Top inset kept clear when auto-scrolling focused descendants into view
    /// (e.g. a collapsing sticky banner).
    pub fn top_inset(mut self, inset: f32) -> Self {
        self.top_inset = inset;
        self
    }

    /// Wraps the translated content column (e.g. for frost/backdrop pass hooks).
    pub fn wrap_content(mut self, wrap: impl FnOnce(AnyElement) -> AnyElement + 'static) -> Self {
        self.wrap_content = Some(Box::new(wrap));
        self
    }

    /// Optional overlay painted above scrolled content and below the scrollbar
    /// (e.g. a collapsing page banner).
    pub fn overlay(mut self, overlay: impl IntoElement) -> Self {
        self.overlay = Some(overlay.into_any_element());
        self
    }
}

impl RenderOnce for ScrollView {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state_read = self.state.read(cx);
        let shown = state_read.shown();
        let metrics = Rc::clone(&state_read.metrics);
        let revealed = Rc::clone(&state_read.revealed);
        let page_metrics = Rc::clone(&metrics);

        let mut page_area = div()
            .absolute()
            .left_0()
            .top(px(-shown + self.hop))
            .w(px(self.width))
            .flex()
            .flex_col()
            .child(self.content)
            .child(
                canvas(
                    move |b, _, _| {
                        page_metrics.head.set(Some(f32::from(b.origin.y)));
                        page_metrics.height.set(f32::from(b.size.height));
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            );
        if (self.body_opacity - 1.).abs() > f32::EPSILON {
            page_area = page_area.opacity(self.body_opacity);
        }
        let page_area = match self.wrap_content {
            Some(wrap) => wrap(page_area.into_any_element()),
            None => page_area.into_any_element(),
        };

        let (wheel_state, wheel_reader) = (self.state.clone(), self.wheel);
        let (style, body_opacity) = (self.style, self.body_opacity);
        let bar_state = self.state.downgrade();

        let scrollbar = div()
            .debug_selector(|| "scrollbar-track".into())
            .absolute()
            .top_0()
            .bottom_0()
            .right(px(self.scrollbar_inset))
            .w(px(RAIL_WIDTH))
            .child(
                canvas(
                    move |bounds, window, _| -> Option<Hitbox> {
                        let max = (metrics.height.get() - metrics.viewport.get()).max(0.);
                        (max > OVERFLOW_EPSILON)
                            .then(|| window.insert_hitbox(bounds, HitboxBehavior::Normal))
                    },
                    move |bounds, hitbox, window, cx| {
                        let Some(hitbox) = hitbox else {
                            let _ = bar_state.update(cx, |s, _| s.clear_interaction());
                            return;
                        };
                        paint_scrollbar(bounds, &bar_state, style, body_opacity, window, cx);
                        bind_scrollbar_events(bounds, hitbox, bar_state, window);
                    },
                )
                .size_full(),
            );

        let reveal_state = self.state.clone();
        let top_inset = self.top_inset;
        // Wrap only the scrolling content viewport (kept out of flow via
        // `absolute().inset_0()` so callers' un-inset `absolute().size_full()`
        // overlays still anchor at (0, 0)) so pinned overlay chrome inside
        // `top_inset` never triggers autoscroll when focused.
        let viewport = autoscroll_on_focus(
            revealed,
            div().absolute().inset_0().child(page_area),
            move |viewport, target, window, cx| {
                let delta = reveal_delta(viewport, target, top_inset, 8.);
                if delta != 0. {
                    reveal_state.update(cx, |s, cx| {
                        s.jump(delta, f32::from(viewport.size.height), cx);
                    });
                    window.request_animation_frame();
                }
            },
        );
        div()
            .id(self.id)
            .when_some(self.aria_label, |root, label| {
                root.role(Role::Region).aria_label(label)
            })
            .relative()
            .size_full()
            .overflow_hidden()
            .on_scroll(move |event, _, cx| {
                let wheel = wheel_reader(event);
                wheel_state.update(cx, |s, cx| s.wheel(wheel, cx));
            })
            .child(viewport)
            .children(self.overlay)
            .child(scrollbar)
    }
}

#[cfg(test)]
mod tests {
    use gpui::{
        AppContext, Context, Modifiers, Render, Subscription, TestAppContext, VisualContext,
        VisualTestContext, rgba,
    };

    use super::*;

    fn test_style() -> ScrollbarStyle {
        ScrollbarStyle {
            thumb: rgba(0xe1e4ed4d),
            thumb_hover: rgba(0xe1e4ed80),
            track_hover: rgba(0xd6deff0a),
        }
    }

    #[test]
    fn thumb_geometry_hides_when_content_fits_and_clamps_minimum_size() {
        assert_eq!(ThumbGeometry::compute(400., 400., 400., 0., 0.), None);
        assert_eq!(ThumbGeometry::compute(400., 400., 350., 0., 0.), None);

        let geom = ThumbGeometry::compute(400., 400., 800., 200., 0.)
            .unwrap_or_else(|| unreachable!("overflowing content has thumb geometry"));
        assert!((geom.len - 200.).abs() < 1e-3);
        assert!((geom.top - 100.).abs() < 1e-3);
        assert!((geom.scroll_top_for_thumb_y(100.) - 200.).abs() < 1e-3);

        // Very tall page clamps to MIN_THUMB.
        let tiny = ThumbGeometry::compute(400., 400., 40_000., 0., 0.)
            .unwrap_or_else(|| unreachable!("tall content has thumb geometry"));
        assert!((tiny.len - MIN_THUMB).abs() < 1e-3);
        assert!((tiny.top - 0.).abs() < 1e-3);
    }

    #[test]
    fn thumb_geometry_compresses_and_pins_during_elastic_overscroll() {
        let top_pull = ThumbGeometry::compute(400., 400., 800., 0., -30.)
            .unwrap_or_else(|| unreachable!("top overscroll has geometry"));
        assert!((top_pull.top - 0.).abs() < 1e-3);
        assert!((top_pull.len - 170.).abs() < 1e-3);

        let bottom_pull = ThumbGeometry::compute(400., 400., 800., 400., 30.)
            .unwrap_or_else(|| unreachable!("bottom overscroll has geometry"));
        assert!((bottom_pull.len - 170.).abs() < 1e-3);
        assert!((bottom_pull.top - (400. - 170.)).abs() < 1e-3);
    }

    struct Host {
        scroll: Entity<ScrollState>,
        content_height: f32,
        occlude_right: bool,
        clicked: Rc<Cell<usize>>,
        overlay_clicked: Rc<Cell<usize>>,
        _sub: Subscription,
    }

    impl Host {
        fn new(content_height: f32, occlude_right: bool, cx: &mut Context<Self>) -> Self {
            let scroll = cx.new(|_| ScrollState::new());
            let sub = cx.observe(&scroll, |_, _, cx| cx.notify());
            Self {
                scroll,
                content_height,
                occlude_right,
                clicked: Rc::new(Cell::new(0)),
                overlay_clicked: Rc::new(Cell::new(0)),
                _sub: sub,
            }
        }
    }

    impl Render for Host {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let vp = window.viewport_size();
            let (w, h) = (f32::from(vp.width), f32::from(vp.height));
            let _ = self
                .scroll
                .update(cx, |scroll, cx| scroll.frame(h, window, cx));
            let clicked = Rc::clone(&self.clicked);
            let overlay_clicked = Rc::clone(&self.overlay_clicked);
            let view = ScrollView::new(
                "test-scroll",
                self.scroll.clone(),
                w,
                test_style(),
                div()
                    .id("body")
                    .w_full()
                    .h(px(self.content_height))
                    .on_mouse_down(MouseButton::Left, move |_, _, _| {
                        clicked.set(clicked.get() + 1);
                    }),
            );
            let mut root = div().relative().size_full().child(view);
            if self.occlude_right {
                root = root.child(
                    div()
                        .id("overlay")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .w(px(120.))
                        .occlude()
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            cx.stop_propagation();
                            overlay_clicked.set(overlay_clicked.get() + 1);
                        }),
                );
            }
            root
        }
    }

    fn mount(
        content_height: f32,
        occlude_right: bool,
        cx: &mut TestAppContext,
    ) -> (Entity<Host>, Entity<ScrollState>, &mut VisualTestContext) {
        let (host, vcx) = cx.add_window_view(|_, cx| Host::new(content_height, occlude_right, cx));
        vcx.simulate_window_resize(vcx.window_handle(), size(px(600.), px(400.)));
        assert!(vcx.refresh().is_ok());
        vcx.run_until_parked();
        let scroll = host.read_with(vcx, |h, _| h.scroll.clone());
        (host, scroll, vcx)
    }

    #[gpui::test]
    fn scrollbar_is_hidden_at_idle_wakes_on_scroll_and_auto_fades(cx: &mut TestAppContext) {
        let (_host, scroll, cx) = mount(1600., false, cx);
        assert_eq!(scroll.read_with(cx, |s, _| s.head()), Some(0.));
        assert!((scroll.read_with(cx, |s, _| s.max()) - 1200.).abs() < 1e-3);

        let now = cx.executor().now();
        assert_eq!(
            scroll.read_with(cx, |s, _| s.scrollbar_opacity(now, false)),
            (0., false)
        );

        scroll.update(cx, |s, cx| s.wheel(Wheel::plain(120.), cx));
        cx.run_until_parked();
        assert!((scroll.read_with(cx, |s, _| s.top()) - 120.).abs() < 1e-3);
        assert_eq!(scroll.read_with(cx, |s, _| s.head()), Some(-120.));
        let after_scroll = cx.executor().now();
        assert_eq!(
            scroll.read_with(cx, |s, _| s.scrollbar_opacity(after_scroll, false)),
            (1., false)
        );

        // Still fully visible halfway through hold period.
        cx.executor().advance_clock(Duration::from_millis(500));
        let mid_hold = cx.executor().now();
        assert_eq!(
            scroll.read_with(cx, |s, _| s.scrollbar_opacity(mid_hold, false)),
            (1., false)
        );

        // Midway through fade-out: partial opacity, animating.
        cx.executor().advance_clock(Duration::from_millis(550));
        let mid_fade = cx.executor().now();
        let (op, fading) = scroll.read_with(cx, |s, _| s.scrollbar_opacity(mid_fade, false));
        assert!(
            fading && op > 0.1 && op < 0.9,
            "expected mid-fade, got ({op}, {fading})"
        );

        // Under Reduce Motion, snaps directly to 0 with no fade animation frames.
        assert_eq!(
            scroll.read_with(cx, |s, _| s.scrollbar_opacity(mid_fade, true)),
            (0., false)
        );

        // After fade completes: fully hidden and idle.
        cx.executor().advance_clock(Duration::from_millis(300));
        let done = cx.executor().now();
        assert_eq!(
            scroll.read_with(cx, |s, _| s.scrollbar_opacity(done, false)),
            (0., false)
        );
    }

    #[gpui::test]
    fn dragging_thumb_and_clicking_track_scroll_and_stop_propagation(cx: &mut TestAppContext) {
        let (host, scroll, cx) = mount(1600., false, cx);
        let rail = cx
            .debug_bounds("scrollbar-track")
            .unwrap_or_else(|| unreachable!("scrollbar rail bounds recorded"));
        let rail_x = rail.center().x;

        // Hover over the rail wakes the scrollbar.
        cx.simulate_mouse_move(
            point(rail_x, rail.top() + px(20.)),
            None,
            Modifiers::default(),
        );
        cx.run_until_parked();
        assert!(scroll.read_with(cx, |s, _| s.hovered));

        // Press on thumb near top (y = 20 is inside 98-pt thumb at top): no jump.
        cx.simulate_mouse_down(
            point(rail_x, rail.top() + px(20.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.run_until_parked();
        assert!(scroll.read_with(cx, |s, _| s.drag_grab.is_some()));
        assert_eq!(scroll.read_with(cx, |s, _| s.top()), 0.);
        assert_eq!(
            host.read_with(cx, |h, _| h.clicked.get()),
            0,
            "scrollbar press must not reach underlying content"
        );

        // Drag down by half the thumb travel -> scrolls to half of max (600 pt).
        let geom = scroll
            .read_with(cx, |s, _| s.thumb_geometry(f32::from(rail.size.height)))
            .unwrap_or_else(|| unreachable!("thumb geometry exists"));
        cx.simulate_mouse_move(
            point(rail_x - px(80.), rail.top() + px(20. + geom.travel / 2.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.run_until_parked();
        assert!(
            (scroll.read_with(cx, |s, _| s.top()) - geom.max / 2.).abs() < 2.,
            "dragging thumb halfway scrolls to half max, got {}",
            scroll.read_with(cx, |s, _| s.top())
        );

        // Mouse move with no button pressed (e.g. released outside window) ends drag cleanly.
        cx.simulate_mouse_move(
            point(rail_x - px(80.), rail.top() + px(20. + geom.travel / 2.)),
            None,
            Modifiers::default(),
        );
        cx.run_until_parked();
        assert!(scroll.read_with(cx, |s, _| s.drag_grab.is_none()));

        // Track click near the bottom jumps directly to the bottom.
        cx.simulate_mouse_move(
            point(rail_x, rail.bottom() - px(10.)),
            None,
            Modifiers::default(),
        );
        cx.simulate_mouse_down(
            point(rail_x, rail.bottom() - px(10.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.simulate_mouse_up(
            point(rail_x, rail.bottom() - px(10.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.run_until_parked();
        assert!(
            (scroll.read_with(cx, |s, _| s.top()) - geom.max).abs() < 2.,
            "track click at bottom jumps to max {}, got {}",
            geom.max,
            scroll.read_with(cx, |s, _| s.top())
        );
        assert_eq!(host.read_with(cx, |h, _| h.clicked.get()), 0);
    }

    #[gpui::test]
    fn occluding_overlay_above_scrollbar_receives_clicks_without_waking_rail(
        cx: &mut TestAppContext,
    ) {
        let (host, scroll, cx) = mount(1600., true, cx);
        let rail = cx
            .debug_bounds("scrollbar-track")
            .unwrap_or_else(|| unreachable!("scrollbar rail bounds recorded"));
        let target = point(rail.center().x, rail.bottom() - px(20.));

        cx.simulate_mouse_move(target, None, Modifiers::default());
        cx.simulate_mouse_down(target, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();

        assert_eq!(host.read_with(cx, |h, _| h.overlay_clicked.get()), 1);
        assert_eq!(scroll.read_with(cx, |s, _| s.top()), 0.);
        assert!(!scroll.read_with(cx, |s, _| s.hovered));
        assert!(scroll.read_with(cx, |s, _| s.drag_grab.is_none()));
    }

    #[gpui::test]
    fn losing_overflow_mid_drag_clears_hover_and_drag_state(cx: &mut TestAppContext) {
        let (host, scroll, cx) = mount(1600., false, cx);
        let rail = cx
            .debug_bounds("scrollbar-track")
            .unwrap_or_else(|| unreachable!("scrollbar rail bounds recorded"));
        let target = point(rail.center().x, rail.top() + px(20.));

        cx.simulate_mouse_move(target, None, Modifiers::default());
        cx.simulate_mouse_down(target, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        assert!(scroll.read_with(cx, |s, _| s.hovered && s.drag_grab.is_some()));

        // Shrink content so it fits the 400-pt viewport, then refresh layout:
        // stale hover/drag state clears on that very frame.
        host.update(cx, |h, cx| {
            h.content_height = 200.;
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();
        assert!(!scroll.read_with(cx, |s, _| s.hovered));
        assert!(scroll.read_with(cx, |s, _| s.drag_grab.is_none()));
    }

    #[gpui::test]
    fn keyboard_scroll_keys_scroll_and_clamp_when_overflowing(cx: &mut TestAppContext) {
        let (_host, scroll, cx) = mount(1600., false, cx);
        let key = |k: &str| Keystroke {
            modifiers: Modifiers::none(),
            key: k.to_owned(),
            key_char: None,
        };
        assert!(scroll.update(cx, |s, cx| s.scroll_key(&key("pagedown"), cx)));
        assert!((scroll.read_with(cx, |s, _| s.top()) - 340.).abs() < 1e-3);

        assert!(scroll.update(cx, |s, cx| s.scroll_key(&key("down"), cx)));
        assert!((scroll.read_with(cx, |s, _| s.top()) - 404.).abs() < 1e-3);

        assert!(scroll.update(cx, |s, cx| s.scroll_key(&key("end"), cx)));
        assert!((scroll.read_with(cx, |s, _| s.top()) - 1200.).abs() < 1e-3);

        assert!(scroll.update(cx, |s, cx| s.scroll_key(&key("up"), cx)));
        assert!((scroll.read_with(cx, |s, _| s.top()) - 1136.).abs() < 1e-3);

        assert!(scroll.update(cx, |s, cx| s.scroll_key(&key("home"), cx)));
        assert_eq!(scroll.read_with(cx, |s, _| s.top()), 0.);

        assert!(!scroll.update(cx, |s, cx| s.scroll_key(&key("a"), cx)));
    }

    #[gpui::test]
    fn tabbing_to_offscreen_reveal_focus_scrolls_into_view_and_respects_manual_scroll(
        cx: &mut TestAppContext,
    ) {
        use crate::a11y::{InteractiveExt as _, handle_tab_navigation, reveal_focus};
        use gpui::{KeyDownEvent, KeyUpEvent, PlatformInput};

        struct ListHost {
            focus: FocusHandle,
            scroll: Entity<ScrollState>,
        }
        impl Render for ListHost {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let vp = f32::from(window.viewport_size().height);
                let _ = self.scroll.update(cx, |s, cx| s.frame(vp, window, cx));
                let mut rows = div().flex().flex_col();
                for i in 0..10usize {
                    rows = rows.child(reveal_focus(
                        div()
                            .id(("row", i))
                            .debug_selector(move || format!("row-{i}"))
                            .h(px(40.))
                            .w_full()
                            .keyboard_button(format!("Row {i}"), rgba(0x5588ffff)),
                    ));
                }
                div()
                    .id("scroll-focus-root")
                    .track_focus(&self.focus)
                    .size_full()
                    .on_key_down(|event: &KeyDownEvent, window, cx| {
                        if handle_tab_navigation(event, None, window, cx) {
                            cx.stop_propagation();
                        }
                    })
                    .child(
                        ScrollView::new("list", self.scroll.clone(), 300., test_style(), rows)
                            .top_inset(20.),
                    )
            }
        }

        let scroll = cx.new(|_| ScrollState::new());
        let scroll_ref = scroll.clone();
        let (_host, cx) = cx.add_window_view(move |window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            ListHost {
                focus,
                scroll: scroll_ref,
            }
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(300.), px(120.)));
        assert!(cx.refresh().is_ok());
        assert_eq!(scroll.read_with(cx, |s, _| s.top()), 0.);

        let press = |cx: &mut VisualTestContext, spec: &'static str| -> usize {
            let keystroke =
                Keystroke::parse(spec).unwrap_or_else(|e| unreachable!("bad key {spec}: {e}"));
            cx.update(|window, cx| {
                let _ = window.dispatch_event(
                    PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: keystroke.clone(),
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                );
                let _ = window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
            });
            // Drive scheduled frames (including request_animation_frame) without
            // forcing an extra refresh, verifying rendered bounds actually move.
            cx.run_until_parked();
            let scheduled = cx.update(|w, cx| w.simulate_next_frame(cx));
            cx.run_until_parked();
            scheduled
        };

        // Tab past the 3 visible rows (120px viewport / 40px rows) down to row 6.
        let mut scheduled = 0;
        for _ in 0..7 {
            scheduled += press(cx, "tab");
        }
        assert!(
            scheduled > 0,
            "ScrollView autoscroll must schedule a real next frame via request_animation_frame"
        );
        let scrolled = scroll.read_with(cx, |s, _| s.top());
        assert!(
            scrolled >= 160.,
            "tabbing into offscreen row 6 must scroll viewport down (got top={scrolled})"
        );
        let row6 = cx
            .debug_bounds("row-6")
            .unwrap_or_else(|| unreachable!("row-6 rendered"));
        assert!(
            f32::from(row6.top()) >= 0. && f32::from(row6.bottom()) <= 120.,
            "row-6 rendered bounds must be inside viewport without forced refresh (got {row6:?})"
        );

        // Manual scroll back to top while focus stays on row 6 must NOT snap back.
        scroll.update(cx, |s, cx| s.jump(-scrolled, 120., cx));
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();
        assert_eq!(
            scroll.read_with(cx, |s, _| s.top()),
            0.,
            "manual scroll must not snap back while focus stays on the same handle"
        );

        // Tabbing to row 7 (new focus handle) reveals row 7 again.
        press(cx, "tab");
        assert!(
            scroll.read_with(cx, |s, _| s.top()) >= 200.,
            "tabbing to next offscreen row reveals it again"
        );

        // Shift+Tab back up to row 0 scrolls back to the top.
        for _ in 0..7 {
            press(cx, "shift-tab");
        }
        assert_eq!(
            scroll.read_with(cx, |s, _| s.top()),
            0.,
            "Shift+Tab back to first row scrolls back to top"
        );
    }

    #[gpui::test]
    fn focusing_overlay_button_inside_top_inset_does_not_scroll_page(cx: &mut TestAppContext) {
        use std::cell::Cell;

        use crate::button::{Button, Role as ButtonRole};

        struct OverlayHost {
            focus: FocusHandle,
            scroll: Entity<ScrollState>,
            clicks: Rc<Cell<usize>>,
        }
        impl Render for OverlayHost {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let vp = f32::from(window.viewport_size().height);
                let _ = self.scroll.update(cx, |s, cx| s.frame(vp, window, cx));
                let clicks = Rc::clone(&self.clicks);
                // Match Album/Artist overlays: `absolute().size_full()` with no explicit
                // `top`/`left` insets, relying on the scroll content staying out of flow.
                let overlay = div().absolute().size_full().child(
                    div().mt(px(10.)).ml(px(10.)).child(
                        Button::new("overlay-play", "Play", ButtonRole::Primary)
                            .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
                    ),
                );
                div()
                    .id("overlay-scroll-root")
                    .track_focus(&self.focus)
                    .size_full()
                    .child(
                        ScrollView::new(
                            "overlay-list",
                            self.scroll.clone(),
                            300.,
                            test_style(),
                            div().h(px(1200.)),
                        )
                        .top_inset(56.)
                        .overlay(overlay),
                    )
            }
        }

        let scroll = cx.new(|_| ScrollState::new());
        let scroll_ref = scroll.clone();
        let clicks = Rc::new(Cell::new(0));
        let clicks_ref = Rc::clone(&clicks);
        let (host, cx) = cx.add_window_view(move |window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            OverlayHost {
                focus,
                scroll: scroll_ref,
                clicks: clicks_ref,
            }
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(300.), px(240.)));
        assert!(cx.refresh().is_ok());

        let btn = cx
            .debug_bounds("overlay-play")
            .unwrap_or_else(|| unreachable!("overlay-play rendered"));
        assert!(
            f32::from(btn.top()) >= 0. && f32::from(btn.bottom()) <= 56.,
            "overlay button must sit inside the top_inset band at the top of the viewport \
             (got {btn:?})"
        );

        scroll.update(cx, |s, cx| s.jump(400., 240., cx));
        assert!(cx.refresh().is_ok());
        assert_eq!(scroll.read_with(cx, |s, _| s.top()), 400.);

        // Move focus onto the pinned overlay Button sitting inside `top_inset`.
        let root_focus = host.read_with(cx, |h, _| h.focus.clone());
        cx.update(|window, cx| {
            window.focus_next(cx);
            window.refresh();
        });
        assert!(cx.refresh().is_ok());
        let _ = cx.update(|window, cx| window.simulate_next_frame(cx));
        assert!(cx.refresh().is_ok());

        // Confirm focus actually landed on `overlay-play` (activating via Return fires it).
        assert_ne!(
            cx.update(|window, cx| window.focused(cx)),
            Some(root_focus),
            "focus_next must move focus off the root onto overlay-play"
        );
        let enter = Keystroke::parse("enter").unwrap_or_else(|e| unreachable!("{e}"));
        cx.update(|window, cx| {
            let _ = window.dispatch_event(
                gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                    keystroke: enter.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }),
                cx,
            );
            let _ = window.dispatch_event(
                gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke: enter }),
                cx,
            );
        });
        assert_eq!(
            clicks.get(),
            1,
            "pressing Return must activate overlay-play, proving it held focus"
        );
        assert_eq!(
            scroll.read_with(cx, |s, _| s.top()),
            400.,
            "focusing a pinned overlay button inside top_inset must not scroll the page"
        );
    }

    #[gpui::test]
    fn adjust_content_updates_height_before_clamping_prepend(cx: &mut gpui::TestAppContext) {
        let scroll = cx.new(|_| ScrollState::new());
        scroll.update(cx, |s, _| {
            s.metrics.viewport.set(600.);
            s.metrics.height.set(1000.);
            s.top = 200.;
        });
        // Prepending 1500pt grows total height to 2500pt; top must advance to 1700pt
        // rather than clamping against the stale 1000pt max (400pt).
        scroll.update(cx, |s, _| s.adjust_content(1500., 2500.));
        assert_eq!(scroll.read_with(cx, |s, _| s.top()), 1700.);
        assert_eq!(scroll.read_with(cx, |s, _| s.max()), 1900.);

        // Direct landing against known height sets exact offset before first layout.
        scroll.update(cx, |s, _| s.set_top_with_height(1850., 2600.));
        assert_eq!(scroll.read_with(cx, |s, _| s.top()), 1850.);
    }
}
