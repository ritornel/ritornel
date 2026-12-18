//! Window-level overlay coordination ("Frame and navigation" in
//! docs/internals/desktop.md): explicit z-order tiers, bounds-anchored
//! viewport clamping/flipping, occluding outside-press dismissal, mutual
//! exclusion for transient popovers, and opener focus save/restore.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, Bounds, FocusHandle, Global, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Point, Styled, Window, WindowId, anchored,
    canvas, deferred, div, point, px,
};

/// Minimum inset from any window edge when clamping anchored overlays.
pub const EDGE_MARGIN: f32 = 8.;

/// Explicit window z-order tiers (`Popover < Menu < Modal < Toast`).
/// Toasts always paint above open popovers, drawn menus, and modals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OverlayTier {
    Popover = 1,
    Menu = 2,
    Modal = 3,
    Toast = 4,
}

impl OverlayTier {
    /// GPUI [`gpui::Deferred`] draw priority for this tier.
    pub const fn priority(self) -> usize {
        self as usize
    }
}

/// Preferred placement of an overlay relative to its anchor control's bounds.
/// GPUI flips along the primary axis when the preferred side overflows the
/// viewport, and snaps inside [`EDGE_MARGIN`] on both axes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorPlacement {
    BelowStart,
    BelowEnd,
    AboveStart,
    AboveEnd,
}

impl AnchorPlacement {
    fn anchors(self, gap: f32) -> (Anchor, Anchor, Point<Pixels>) {
        match self {
            Self::BelowStart => (Anchor::BottomLeft, Anchor::TopLeft, point(px(0.), px(gap))),
            Self::BelowEnd => (
                Anchor::BottomRight,
                Anchor::TopRight,
                point(px(0.), px(gap)),
            ),
            Self::AboveStart => (Anchor::TopLeft, Anchor::BottomLeft, point(px(0.), px(-gap))),
            Self::AboveEnd => (
                Anchor::TopRight,
                Anchor::BottomRight,
                point(px(0.), px(-gap)),
            ),
        }
    }
}

/// Where an overlay anchors in window coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OverlayAnchor {
    /// Attached to a control's measured window bounds, flipping/clamping inside the viewport.
    Bounds {
        bounds: Bounds<Pixels>,
        placement: AnchorPlacement,
        gap: f32,
    },
    /// Anchored to a window coordinate point, snapped inside the viewport.
    Point(Point<Pixels>),
}

/// Callback invoked when a user presses outside a blocking popover.
pub type DismissHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// How clicks outside a popover card behave.
pub enum OutsideDismiss {
    /// Full-window occluding backdrop at the overlay's tier: any mouse press
    /// outside the card dismisses it and never reaches controls underneath.
    Block(DismissHandler),
    /// No full-window backdrop: only the card itself occludes pointer and
    /// scroll events (used by Search results and hover cards).
    Passthrough,
}

impl std::fmt::Debug for OutsideDismiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Block(_) => f.write_str("OutsideDismiss::Block(..)"),
            Self::Passthrough => f.write_str("OutsideDismiss::Passthrough"),
        }
    }
}

struct ActiveTransient {
    id: &'static str,
    focus_scope: Option<FocusHandle>,
    saved_focus: Option<FocusHandle>,
    on_close: Rc<dyn Fn(&mut App)>,
}

/// Per-window coordinator for transient overlays, mutual exclusion, navigation
/// dismissal, and opener focus save/restore.
#[derive(Default)]
pub struct OverlayHost {
    active: Vec<(WindowId, ActiveTransient)>,
}

impl std::fmt::Debug for OverlayHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids: Vec<&'static str> = self.active.iter().map(|(_, a)| a.id).collect();
        f.debug_struct("OverlayHost").field("active", &ids).finish()
    }
}

impl Global for OverlayHost {}

impl OverlayHost {
    /// Registers a transient popover on `window`. If a different transient
    /// overlay is already open in `window`, closes it first (preserving its
    /// original `saved_focus` so focus restoration does not target the replaced
    /// overlay). When `focus_scope` is `Some`, moves focus into it.
    pub fn open(
        id: &'static str,
        focus_scope: Option<FocusHandle>,
        on_close: impl Fn(&mut App) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) {
        let win_id = window.window_handle().window_id();
        let prev = {
            let host = cx.default_global::<Self>();
            host.active
                .iter()
                .position(|(w, _)| *w == win_id)
                .map(|idx| host.active.remove(idx).1)
        };
        let saved_focus = match prev {
            Some(prev) if prev.id == id => prev.saved_focus,
            Some(prev) => {
                (prev.on_close)(cx);
                prev.saved_focus
            }
            None => window.focused(cx),
        };
        if let Some(scope) = &focus_scope {
            window.focus(scope, cx);
        }
        cx.default_global::<Self>().active.push((
            win_id,
            ActiveTransient {
                id,
                focus_scope,
                saved_focus,
                on_close: Rc::new(on_close),
            },
        ));
    }

    /// Unregisters `id` on `window`. When `restore_focus` is true and focus is
    /// still inside the overlay's scope (or unset), restores focus to the saved
    /// opener handle.
    pub fn close(id: &'static str, restore_focus: bool, window: &mut Window, cx: &mut App) {
        let win_id = window.window_handle().window_id();
        let removed = {
            if !cx.has_global::<Self>() {
                return;
            }
            let host = cx.global_mut::<Self>();
            host.active
                .iter()
                .position(|(w, a)| *w == win_id && a.id == id)
                .map(|idx| host.active.remove(idx).1)
        };
        let Some(removed) = removed else {
            return;
        };
        if restore_focus {
            let inside = removed
                .focus_scope
                .as_ref()
                .is_some_and(|scope| scope.contains_focused(window, cx));
            if (inside || window.focused(cx).is_none())
                && let Some(saved) = removed.saved_focus
            {
                window.focus(&saved, cx);
            }
        }
    }

    /// Cleans up a registration when an overlay closed asynchronously without a
    /// [`Window`] handle (for example on disconnect or server update). Restores
    /// focus only if focus is still stranded inside the closed overlay's scope.
    pub fn sync_closed(id: &'static str, window: &mut Window, cx: &mut App) {
        Self::close(id, true, window, cx);
    }

    /// Dismisses any active transient overlay in `window_id` (for tab switches,
    /// page navigation, or opening a modal) without restoring focus to an old
    /// page's opener. Returns whether an overlay was dismissed.
    pub fn dismiss_in(window_id: WindowId, cx: &mut App) -> bool {
        let removed = {
            if !cx.has_global::<Self>() {
                return false;
            }
            let host = cx.global_mut::<Self>();
            host.active
                .iter()
                .position(|(w, _)| *w == window_id)
                .map(|idx| host.active.remove(idx).1)
        };
        let Some(removed) = removed else {
            return false;
        };
        (removed.on_close)(cx);
        true
    }

    /// Dismisses any active transient overlay in `window`.
    pub fn dismiss(window: &Window, cx: &mut App) -> bool {
        Self::dismiss_in(window.window_handle().window_id(), cx)
    }

    /// Returns whether `id` is the active transient overlay in `window`.
    pub fn is_active(id: &'static str, window: &Window, cx: &App) -> bool {
        let win_id = window.window_handle().window_id();
        cx.try_global::<Self>()
            .is_some_and(|host| host.active.iter().any(|(w, a)| *w == win_id && a.id == id))
    }

    /// Returns whether `window`'s current keyboard focus lives inside an active
    /// transient overlay's focus scope.
    pub fn owns_focus(window: &Window, cx: &App) -> bool {
        let win_id = window.window_handle().window_id();
        cx.try_global::<Self>().is_some_and(|host| {
            host.active.iter().any(|(w, a)| {
                *w == win_id
                    && a.focus_scope
                        .as_ref()
                        .is_some_and(|scope| scope.contains_focused(window, cx))
            })
        })
    }
}

/// Renders an element at the given [`OverlayTier`] z-order priority.
pub fn layer(tier: OverlayTier, content: impl IntoElement) -> AnyElement {
    deferred(content)
        .with_priority(tier.priority())
        .into_any_element()
}

/// Renders a bounds- or point-anchored popover at [`OverlayTier::Popover`] with
/// mandatory `.occlude()`, viewport flipping/clamping within [`EDGE_MARGIN`],
/// and optional full-window outside-press dismissal blocking click-through.
pub fn popover(
    id: &'static str,
    anchor: OverlayAnchor,
    dismiss: OutsideDismiss,
    card: impl IntoElement,
    window: &Window,
) -> AnyElement {
    let stop = |_: &MouseDownEvent, _: &mut Window, cx: &mut App| cx.stop_propagation();
    let card_box = div()
        .id((id, 1usize))
        .occlude()
        .on_mouse_down(MouseButton::Left, stop)
        .on_mouse_down(MouseButton::Right, stop)
        .on_mouse_down(MouseButton::Middle, stop)
        .child(card);
    let positioned = match anchor {
        OverlayAnchor::Bounds {
            bounds,
            placement,
            gap,
        } => {
            let (corner, anchor_corner, offset) = placement.anchors(gap);
            anchored()
                .attach(bounds, corner)
                .anchor(anchor_corner)
                .offset(offset)
                .snap_to_window_with_margin(px(EDGE_MARGIN))
                .child(card_box)
        }
        OverlayAnchor::Point(at) => anchored()
            .position(at)
            .anchor(Anchor::TopLeft)
            .snap_to_window_with_margin(px(EDGE_MARGIN))
            .child(card_box),
    };
    let content: AnyElement = match dismiss {
        OutsideDismiss::Block(on_dismiss) => {
            let viewport = window.viewport_size();
            let left = Rc::clone(&on_dismiss);
            let right = Rc::clone(&on_dismiss);
            let middle = on_dismiss;
            anchored()
                .position(point(px(0.), px(0.)))
                .child(
                    div()
                        .id((id, 0usize))
                        .debug_selector(move || format!("{id}-backdrop"))
                        .w(viewport.width)
                        .h(viewport.height)
                        .occlude()
                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            cx.stop_propagation();
                            left(window, cx);
                        })
                        .on_mouse_down(MouseButton::Right, move |_, window, cx| {
                            cx.stop_propagation();
                            right(window, cx);
                        })
                        .on_mouse_down(MouseButton::Middle, move |_, window, cx| {
                            cx.stop_propagation();
                            middle(window, cx);
                        })
                        .child(positioned),
                )
                .into_any_element()
        }
        OutsideDismiss::Passthrough => positioned.into_any_element(),
    };
    layer(OverlayTier::Popover, content)
}

/// Zero-paint overlay element that records its parent's window bounds into `cell`.
pub fn capture_bounds(cell: Rc<Cell<Option<Bounds<Pixels>>>>) -> impl IntoElement {
    canvas(move |bounds, _, _| cell.set(Some(bounds)), |_, (), _, _| {})
        .absolute()
        .top_0()
        .left_0()
        .size_full()
}

#[cfg(test)]
mod tests {
    use gpui::{
        Context, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, PlatformInput, Render,
        StatefulInteractiveElement, TestAppContext, VisualContext, size,
    };

    use super::*;

    #[test]
    fn overlay_tiers_strictly_order_popover_menu_modal_toast() {
        assert!(OverlayTier::Popover.priority() < OverlayTier::Menu.priority());
        assert!(OverlayTier::Menu.priority() < OverlayTier::Modal.priority());
        assert!(OverlayTier::Modal.priority() < OverlayTier::Toast.priority());
    }

    struct PopoverHarness {
        opener_focus: FocusHandle,
        overlay_focus: FocusHandle,
        opener_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
        open: bool,
        anchor_y: f32,
        under_clicks: usize,
        under_right_clicks: usize,
        card_keys: usize,
    }

    impl PopoverHarness {
        fn new(anchor_y: f32, cx: &mut Context<Self>) -> Self {
            Self {
                opener_focus: cx.focus_handle().tab_stop(true),
                overlay_focus: cx.focus_handle(),
                opener_bounds: Rc::default(),
                open: false,
                anchor_y,
                under_clicks: 0,
                under_right_clicks: 0,
                card_keys: 0,
            }
        }

        fn open_first(&mut self, window: &mut Window, cx: &mut Context<Self>) {
            self.open = true;
            let this = cx.entity().downgrade();
            OverlayHost::open(
                "first",
                Some(self.overlay_focus.clone()),
                move |cx| {
                    let _ = this.update(cx, |h, cx| {
                        h.open = false;
                        cx.notify();
                    });
                },
                window,
                cx,
            );
            cx.notify();
        }
    }

    impl Render for PopoverHarness {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let pop = self.open.then(|| {
                let bounds = self.opener_bounds.get().unwrap_or_else(|| {
                    Bounds::new(point(px(40.), px(self.anchor_y)), size(px(80.), px(28.)))
                });
                let this = cx.entity().downgrade();
                let card = div()
                    .id("test-card")
                    .debug_selector(|| "test-card".into())
                    .track_focus(&self.overlay_focus)
                    .w(px(260.))
                    .h(px(180.))
                    .on_key_down(cx.listener(|h, event: &KeyDownEvent, window, cx| {
                        h.card_keys += 1;
                        if event.keystroke.key == "escape" {
                            h.open = false;
                            OverlayHost::close("first", true, window, cx);
                            cx.notify();
                            cx.stop_propagation();
                        }
                    }));
                popover(
                    "first",
                    OverlayAnchor::Bounds {
                        bounds,
                        placement: AnchorPlacement::BelowStart,
                        gap: 6.,
                    },
                    OutsideDismiss::Block(Rc::new(move |window, cx| {
                        let _ = this.update(cx, |h, cx| {
                            h.open = false;
                            OverlayHost::close("first", false, window, cx);
                            cx.notify();
                        });
                    })),
                    card,
                    window,
                )
            });

            div()
                .id("root")
                .relative()
                .size_full()
                .child(
                    div()
                        .id("under")
                        .absolute()
                        .size_full()
                        .on_click(cx.listener(|h, _, _, _| h.under_clicks += 1))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|h, _, _, _| h.under_right_clicks += 1),
                        ),
                )
                .child(
                    div()
                        .id("opener")
                        .track_focus(&self.opener_focus)
                        .absolute()
                        .left(px(40.))
                        .top(px(self.anchor_y))
                        .w(px(80.))
                        .h(px(28.))
                        .child(capture_bounds(Rc::clone(&self.opener_bounds))),
                )
                .children(pop)
        }
    }

    #[gpui::test]
    fn popover_flips_inside_minimum_window_blocks_outside_clicks_and_restores_focus(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, cx| PopoverHarness::new(500., cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(860.), px(560.)));
        assert!(cx.refresh().is_ok());

        let opener = view.read_with(cx, |v, _| v.opener_focus.clone());
        let overlay = view.read_with(cx, |v, _| v.overlay_focus.clone());
        cx.update(|w, cx| w.focus(&opener, cx));
        view.update_in(cx, |v, w, cx| v.open_first(w, cx));
        assert!(cx.refresh().is_ok());

        // Focus moved into the overlay scope.
        assert!(cx.update(|w, _| overlay.is_focused(w)));
        assert!(cx.update(|w, cx| OverlayHost::owns_focus(w, cx)));

        // Card flipped above the y=500 opener so it never clips past 560 pt.
        let card = cx
            .debug_bounds("test-card")
            .unwrap_or_else(|| unreachable!("card drawn"));
        assert!(f32::from(card.top()) >= EDGE_MARGIN);
        assert!(f32::from(card.bottom()) <= 560. - EDGE_MARGIN);
        assert!(f32::from(card.bottom()) <= 500.);

        // Escape closes the overlay and restores focus to the opener.
        let esc = Keystroke::parse("escape").unwrap_or_else(|e| unreachable!("{e}"));
        cx.update(|w, cx| {
            let _ = w.dispatch_event(
                PlatformInput::KeyDown(KeyDownEvent {
                    keystroke: esc.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }),
                cx,
            );
            let _ = w.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke: esc }), cx);
        });
        assert!(cx.refresh().is_ok());
        assert!(!view.read_with(cx, |v, _| v.open));
        assert!(cx.update(|w, _| opener.is_focused(w)));

        // Reopen and verify left & right outside clicks dismiss without clicking through.
        view.update_in(cx, |v, w, cx| v.open_first(w, cx));
        assert!(cx.refresh().is_ok());
        cx.simulate_click(point(px(700.), px(100.)), Modifiers::none());
        assert!(cx.refresh().is_ok());
        assert!(!view.read_with(cx, |v, _| v.open));
        assert_eq!(view.read_with(cx, |v, _| v.under_clicks), 0);

        view.update_in(cx, |v, w, cx| v.open_first(w, cx));
        assert!(cx.refresh().is_ok());
        cx.simulate_mouse_down(
            point(px(700.), px(100.)),
            MouseButton::Right,
            Modifiers::none(),
        );
        cx.simulate_mouse_up(
            point(px(700.), px(100.)),
            MouseButton::Right,
            Modifiers::none(),
        );
        assert!(cx.refresh().is_ok());
        assert!(!view.read_with(cx, |v, _| v.open));
        assert_eq!(view.read_with(cx, |v, _| v.under_right_clicks), 0);

        // Mutual exclusion: opening a second transient overlay closes the first,
        // and dismiss closes the second.
        let second = Rc::new(Cell::new(false));
        view.update_in(cx, |v, w, cx| v.open_first(w, cx));
        assert!(view.read_with(cx, |v, _| v.open));
        cx.update(|w, cx| {
            let flag = Rc::clone(&second);
            second.set(true);
            OverlayHost::open("second", None, move |_| flag.set(false), w, cx);
        });
        assert!(view.read_with(cx, |v, _| !v.open) && second.get());
        assert!(cx.update(|w, cx| OverlayHost::dismiss(w, cx)));
        assert!(!second.get());
    }

    #[gpui::test]
    fn toast_tier_paints_and_hit_tests_above_open_popover(cx: &mut TestAppContext) {
        struct Stacked {
            toast_clicks: usize,
            popover_clicks: usize,
        }
        impl Render for Stacked {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let card = div()
                    .id("stacked-popover")
                    .w(px(200.))
                    .h(px(120.))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|s, _, _, _| s.popover_clicks += 1),
                    );
                let pop = popover(
                    "stacked",
                    OverlayAnchor::Point(point(px(100.), px(100.))),
                    OutsideDismiss::Passthrough,
                    card,
                    window,
                );
                let toast = layer(
                    OverlayTier::Toast,
                    anchored().position(point(px(100.), px(100.))).child(
                        div()
                            .id("stacked-toast")
                            .w(px(200.))
                            .h(px(120.))
                            .occlude()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|s, _, _, cx| {
                                    s.toast_clicks += 1;
                                    cx.stop_propagation();
                                }),
                            ),
                    ),
                );
                div().size_full().child(pop).child(toast)
            }
        }
        let (view, cx) = cx.add_window_view(|_, _| Stacked {
            toast_clicks: 0,
            popover_clicks: 0,
        });
        assert!(cx.refresh().is_ok());
        cx.simulate_click(point(px(150.), px(150.)), Modifiers::none());
        let (toast_clicks, popover_clicks) =
            view.read_with(cx, |v, _| (v.toast_clicks, v.popover_clicks));
        assert_eq!(toast_clicks, 1, "toast tier must sit above open popover");
        assert_eq!(
            popover_clicks, 0,
            "open popover beneath toast must not intercept toast hit"
        );
    }
}
