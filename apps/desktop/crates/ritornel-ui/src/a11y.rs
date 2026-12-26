//! Shared keyboard navigation, `focus_visible` ring styling, and native GPUI
//! AccessKit accessibility helpers.

use std::cell::RefCell;
use std::ops::RangeInclusive;
use std::rc::Rc;

use gpui::{
    AccessibleAction, AnyElement, App, Bounds, BoxShadow, ClickEvent, Div, Element, ElementId,
    FocusHandle, Global, GlobalElementId, InspectorElementId, InteractiveElement, IntoElement,
    KeyDownEvent, Keystroke, LayoutId, Pixels, Rgba, Role, SharedString, Stateful,
    StatefulInteractiveElement, StyleRefinement, Window, WindowId, px,
};

#[derive(Default)]
struct ModalState {
    active: Vec<(WindowId, FocusHandle)>,
}
impl Global for ModalState {}

thread_local! {
    static MODAL_BUILD: RefCell<Option<FocusHandle>> = const { RefCell::new(None) };
}

/// Records or clears the active modal root handle for `window`. While set,
/// AccessKit actions registered outside [`within_modal`] for that handle are
/// ignored so assistive technology cannot operate behind a modal dialog.
pub fn set_modal(scope: Option<FocusHandle>, window: &Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    let state = cx.default_global::<ModalState>();
    state.active.retain(|(w, _)| *w != id);
    if let Some(scope) = scope {
        state.active.push((id, scope));
    }
}

/// Releases a modal dismissed outside a window update, without disturbing
/// another modal that may have taken its place.
pub fn clear_modal(scope: &FocusHandle, cx: &mut App) {
    cx.default_global::<ModalState>()
        .active
        .retain(|(_, active)| active != scope);
}

/// Tags interactive controls built inside `f` as belonging to the modal rooted
/// at `scope` so their AccessKit actions stay active while that modal is open.
pub fn within_modal<R>(scope: &FocusHandle, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<FocusHandle>);
    impl Drop for Reset {
        fn drop(&mut self) {
            MODAL_BUILD.with(|cell| *cell.borrow_mut() = self.0.take());
        }
    }
    let prev = MODAL_BUILD.with(|cell| cell.borrow_mut().replace(scope.clone()));
    let _reset = Reset(prev);
    f()
}

fn modal_tag() -> Option<FocusHandle> {
    MODAL_BUILD.with(|cell| cell.borrow().clone())
}

/// Returns `true` when `window`'s active modal scope matches `tag` (`&None` for
/// background controls, or `Some(scope)` for controls inside that modal).
pub fn modal_allows(tag: &Option<FocusHandle>, window: &Window, cx: &App) -> bool {
    let id = window.window_handle().window_id();
    let active = cx
        .try_global::<ModalState>()
        .and_then(|m| m.active.iter().find(|(w, _)| *w == id).map(|(_, f)| f));
    active == tag.as_ref()
}

/// Restores window focus to the nearest rendered ancestor whenever a focused
/// child control unmounts, preventing keyboard input from dropping to the root.
pub fn restore_focus_on_loss<V: 'static>(window: &mut Window, cx: &mut gpui::Context<V>) {
    cx.on_focus_lost(window, |_, window, cx| {
        if let Some(target) = window.focus_lost_restore_target(cx) {
            window.focus(&target, cx);
        }
    })
    .detach();
}

/// Applies a 2-point inset focus ring without altering layout metrics or
/// existing borders. Intended for use inside [`InteractiveElement::focus_visible`].
pub fn focus_ring(color: Rgba, mut style: StyleRefinement) -> StyleRefinement {
    let ring = BoxShadow::new(px(0.), px(0.), color.into()).spread_radius(px(2.));
    style.box_shadow = Some(vec![ring.inset()]);
    style
}

fn plain_or_shift(mods: gpui::Modifiers) -> bool {
    !mods.platform && !mods.control && !mods.alt && !mods.function
}

/// Handles `Tab` and `Shift+Tab` focus traversal across the window's registered
/// tab stops. When `scope` is `Some`, traversal wraps strictly within `scope`
/// (for modal dialogs). Returns `true` when the keystroke was consumed.
pub fn handle_tab_navigation(
    event: &KeyDownEvent,
    scope: Option<&FocusHandle>,
    win: &mut Window,
    cx: &mut App,
) -> bool {
    let mods = event.keystroke.modifiers;
    if event.keystroke.key != "tab" || !plain_or_shift(mods) {
        return false;
    }
    let step = if mods.shift {
        Window::focus_prev
    } else {
        Window::focus_next
    };
    step(win, cx);
    if let Some(scope) = scope {
        let first = win.focused(cx);
        while let Some(now) = win.focused(cx)
            && !(scope.contains_focused(win, cx) && now != *scope)
        {
            step(win, cx);
            let next = win.focused(cx);
            if next == first || next == Some(now) {
                win.focus(scope, cx);
                break;
            }
        }
    }
    true
}

/// Computes the next index for arrow/`Home`/`End` navigation inside a control
/// list (horizontal uses `left`/`right`; vertical uses `up`/`down`).
pub fn step_index(key: &Keystroke, at: usize, len: usize, horizontal: bool) -> Option<usize> {
    if len == 0 || key.modifiers.modified() {
        return None;
    }
    match (horizontal, key.key.as_str()) {
        (true, "left") | (false, "up") => Some(at.checked_sub(1).unwrap_or(len - 1)),
        (true, "right") | (false, "down") => Some((at + 1) % len),
        (_, "home") => Some(0),
        (_, "end") => Some(len - 1),
        _ => None,
    }
}

/// Like [`step_index`], and moves GPUI focus across contiguous sibling tab stops
/// from `at` to the returned index.
pub fn step_focus(
    key: &Keystroke,
    at: usize,
    len: usize,
    horizontal: bool,
    win: &mut Window,
    cx: &mut App,
) -> Option<usize> {
    let next = step_index(key, at, len, horizontal)?;
    (at..next).for_each(|_| win.focus_next(cx));
    (next..at).for_each(|_| win.focus_prev(cx));
    Some(next)
}

/// Adjustment emitted by [`InteractiveExt::keyboard_slider`]. Relative steps
/// resolve against live state so repeated actions before repaint never reuse
/// stale values; `Set` jumps to a bound (`Home`/`End`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SliderChange {
    Step(f64),
    Set(f64),
}

impl SliderChange {
    /// Applies this adjustment to `current` and clamps within `range`.
    pub fn apply(self, current: f64, range: RangeInclusive<f64>) -> f64 {
        let next = match self {
            Self::Step(delta) => current + delta,
            Self::Set(value) => value,
        };
        next.clamp(*range.start(), *range.end())
    }
}

/// Groups descendant tab stops under `index` in GPUI's tab order without making
/// the container itself focusable or mouse-clickable.
pub fn tab_group(index: isize, child: impl IntoElement) -> impl IntoElement {
    Wrap {
        child: child.into_any_element(),
        kind: WrapKind::TabGroup(index),
    }
}

/// Requests autoscroll to `child`'s bounds whenever `child` or any descendant
/// owns window focus. Pair with [`autoscroll_on_focus`] on the scroll viewport.
pub fn reveal_focus(child: impl IntoElement) -> impl IntoElement {
    Wrap {
        child: child.into_any_element(),
        kind: WrapKind::RevealFocus,
    }
}

/// Computes the vertical scroll delta needed to bring `target` inside
/// `viewport`, keeping `top_inset` (e.g. a sticky banner) and `margin` clear.
pub fn reveal_delta(
    viewport: Bounds<Pixels>,
    target: Bounds<Pixels>,
    top_inset: f32,
    margin: f32,
) -> f32 {
    let min_y = f32::from(viewport.top()) + top_inset + margin;
    let max_y = f32::from(viewport.bottom()) - margin;
    let (top, bottom) = (f32::from(target.top()), f32::from(target.bottom()));
    if top < min_y {
        top - min_y
    } else if bottom > max_y {
        bottom - max_y
    } else {
        0.
    }
}

/// Consumes [`reveal_focus`] autoscroll requests from descendants of `child`
/// whenever focus moves to a new handle, invoking `on_reveal` with viewport and
/// focused target bounds. Manual scrolling never snaps back while focus stays
/// on the same handle.
pub fn autoscroll_on_focus(
    last: Rc<RefCell<Option<FocusHandle>>>,
    child: impl IntoElement,
    on_reveal: impl FnMut(Bounds<Pixels>, Bounds<Pixels>, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    Wrap {
        child: child.into_any_element(),
        kind: WrapKind::Autoscroll {
            last,
            on_reveal: Box::new(on_reveal),
        },
    }
}

type RevealFn = Box<dyn FnMut(Bounds<Pixels>, Bounds<Pixels>, &mut Window, &mut App)>;

enum WrapKind {
    TabGroup(isize),
    RevealFocus,
    Autoscroll {
        last: Rc<RefCell<Option<FocusHandle>>>,
        on_reveal: RevealFn,
    },
}

struct Wrap {
    child: AnyElement,
    kind: WrapKind,
}

impl Element for Wrap {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        match &mut self.kind {
            WrapKind::TabGroup(_) => {
                self.child.prepaint(window, cx);
            }
            WrapKind::RevealFocus => {
                if self.child.prepaint(window, cx).is_some() {
                    window.request_autoscroll(bounds);
                }
            }
            WrapKind::Autoscroll { last, on_reveal } => {
                window.take_autoscroll();
                self.child.prepaint(window, cx);
                let focused = window.focused(cx);
                if let Some(target) = window.take_autoscroll() {
                    if focused != *last.borrow() {
                        *last.borrow_mut() = focused;
                        on_reveal(bounds, target, window, cx);
                    }
                } else if focused != *last.borrow() {
                    *last.borrow_mut() = None;
                }
            }
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        match self.kind {
            WrapKind::TabGroup(index) => {
                window.with_tab_group(Some(index), |window| self.child.paint(window, cx));
            }
            WrapKind::RevealFocus | WrapKind::Autoscroll { .. } => {
                self.child.paint(window, cx);
            }
        }
    }
}

/// Range and step settings for [`InteractiveExt::keyboard_slider`].
#[derive(Clone, Debug)]
pub struct Slider {
    pub value: f64,
    pub range: RangeInclusive<f64>,
    pub step: f64,
    pub big_step: f64,
    pub enabled: bool,
}

/// Fluent focus-ring, tab-stop, and AccessKit metadata helpers for stateful
/// interactive elements.
pub trait InteractiveExt: Sized {
    fn keyboard_focus(self, ring: Rgba) -> Self;
    fn keyboard_button(self, label: impl Into<SharedString>, ring: Rgba) -> Self;
    fn keyboard_activate(
        self,
        on_activate: impl Fn(&mut Window, &mut App) + Clone + 'static,
    ) -> Self;
    fn keyboard_tab(self, label: impl Into<SharedString>, selected: bool, ring: Rgba) -> Self;
    fn keyboard_disclosure(self, label: impl Into<SharedString>, open: bool, ring: Rgba) -> Self;
    fn keyboard_slider(
        self,
        label: impl Into<SharedString>,
        slider: Slider,
        ring: Rgba,
        on_change: impl Fn(SliderChange, &mut Window, &mut App) + Clone + 'static,
    ) -> Self;
}

impl InteractiveExt for Stateful<Div> {
    fn keyboard_focus(self, ring: Rgba) -> Self {
        self.focusable()
            .tab_stop(true)
            .on_any_mouse_down(|_, window, _| window.prevent_default())
            .focus_visible(move |s| focus_ring(ring, s))
    }

    fn keyboard_button(self, label: impl Into<SharedString>, ring: Rgba) -> Self {
        self.keyboard_focus(ring)
            .role(Role::Button)
            .aria_label(label)
    }

    fn keyboard_activate(
        self,
        on_activate: impl Fn(&mut Window, &mut App) + Clone + 'static,
    ) -> Self {
        let tag = modal_tag();
        let click_tag = tag.clone();
        let a11y = on_activate.clone();
        self.on_click(move |event: &ClickEvent, window, cx| {
            if matches!(event, ClickEvent::Keyboard(_)) && modal_allows(&click_tag, window, cx) {
                on_activate(window, cx);
            }
        })
        .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
            if modal_allows(&tag, window, cx) {
                a11y(window, cx);
            }
        })
    }

    fn keyboard_tab(self, label: impl Into<SharedString>, selected: bool, ring: Rgba) -> Self {
        self.keyboard_focus(ring)
            .role(Role::Tab)
            .aria_label(label)
            .aria_selected(selected)
    }

    fn keyboard_disclosure(self, label: impl Into<SharedString>, open: bool, ring: Rgba) -> Self {
        self.keyboard_button(label, ring).aria_expanded(open)
    }

    fn keyboard_slider(
        self,
        label: impl Into<SharedString>,
        slider: Slider,
        ring: Rgba,
        on_change: impl Fn(SliderChange, &mut Window, &mut App) + Clone + 'static,
    ) -> Self {
        let (min, max) = (*slider.range.start(), *slider.range.end());
        let step = slider.step;
        let base = self
            .role(Role::Slider)
            .aria_label(label)
            .aria_min_numeric_value(min)
            .aria_max_numeric_value(max)
            .aria_numeric_value(slider.value);
        if !slider.enabled {
            return base;
        }
        let tag = modal_tag();
        let (key_tag, inc_tag, dec_tag) = (tag.clone(), tag.clone(), tag);
        let (inc, dec) = (on_change.clone(), on_change.clone());
        base.keyboard_focus(ring)
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                let mods = event.keystroke.modifiers;
                if !plain_or_shift(mods) || !modal_allows(&key_tag, window, cx) {
                    return;
                }
                let delta = if mods.shift { slider.big_step } else { step };
                let change = match event.keystroke.key.as_str() {
                    "left" | "down" => Some(SliderChange::Step(-delta)),
                    "right" | "up" => Some(SliderChange::Step(delta)),
                    "home" => Some(SliderChange::Set(min)),
                    "end" => Some(SliderChange::Set(max)),
                    _ => None,
                };
                if let Some(change) = change {
                    on_change(change, window, cx);
                    cx.stop_propagation();
                }
            })
            .on_a11y_action(AccessibleAction::Increment, move |_, window, cx| {
                if modal_allows(&inc_tag, window, cx) {
                    inc(SliderChange::Step(step), window, cx);
                }
            })
            .on_a11y_action(AccessibleAction::Decrement, move |_, window, cx| {
                if modal_allows(&dec_tag, window, cx) {
                    dec(SliderChange::Step(-step), window, cx);
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::{
        Context, Element, FocusHandle, IntoElement, KeyDownEvent, KeyUpEvent, Modifiers,
        ParentElement, PlatformInput, Render, Styled, TestAppContext, VisualContext,
        VisualTestContext, div, px, rgba, size,
    };

    use super::*;

    #[test]
    fn step_index_navigates_horizontally_vertically_and_clamps_home_end() {
        let key = |k: &str| Keystroke {
            modifiers: Modifiers::none(),
            key: k.to_owned(),
            key_char: None,
        };
        assert_eq!(step_index(&key("right"), 0, 3, true), Some(1));
        assert_eq!(step_index(&key("right"), 2, 3, true), Some(0));
        assert_eq!(step_index(&key("left"), 0, 3, true), Some(2));
        assert_eq!(step_index(&key("down"), 1, 3, false), Some(2));
        assert_eq!(step_index(&key("up"), 0, 3, false), Some(2));
        assert_eq!(step_index(&key("home"), 2, 3, true), Some(0));
        assert_eq!(step_index(&key("end"), 0, 3, true), Some(2));
        assert_eq!(step_index(&key("down"), 0, 3, true), None);
        assert_eq!(step_index(&key("right"), 0, 0, true), None);
    }

    #[test]
    fn keyboard_helpers_populate_accesskit_roles_and_states() {
        let ring = rgba(0x5588ffff);
        let btn = div().id("b").keyboard_button("Save", ring);
        assert_eq!(btn.a11y_role(), Some(Role::Button));

        let sl = div().id("s").keyboard_slider(
            "Vol",
            Slider {
                value: 50.,
                range: 0.0..=100.,
                step: 5.,
                big_step: 10.,
                enabled: true,
            },
            ring,
            |_, _, _| {},
        );
        assert_eq!(sl.a11y_role(), Some(Role::Slider));

        let tab = div().id("t").keyboard_tab("Library", true, ring);
        assert_eq!(tab.a11y_role(), Some(Role::Tab));

        let disc = div().id("d").keyboard_disclosure("More", true, ring);
        assert_eq!(disc.a11y_role(), Some(Role::Button));
    }

    struct TabHost {
        focus: FocusHandle,
        clicks: Rc<Cell<usize>>,
        second_clicks: Rc<Cell<usize>>,
    }

    impl Render for TabHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let ring = rgba(0x5588ffff);
            let a = Rc::clone(&self.clicks);
            let b = Rc::clone(&self.second_clicks);
            div()
                .id("root")
                .track_focus(&self.focus)
                .size_full()
                .on_key_down(|event: &KeyDownEvent, window, cx| {
                    if handle_tab_navigation(event, None, window, cx) {
                        cx.stop_propagation();
                    }
                })
                .child(
                    div()
                        .id("first")
                        .size(px(40.))
                        .keyboard_button("First", ring)
                        .on_click(move |_, _, _| a.set(a.get() + 1)),
                )
                .child(
                    div()
                        .id("second")
                        .size(px(40.))
                        .keyboard_button("Second", ring)
                        .on_click(move |_, _, _| b.set(b.get() + 1)),
                )
        }
    }

    fn press_key(cx: &mut VisualTestContext, spec: &'static str) {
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
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn tab_and_shift_tab_traverse_and_enter_space_activate_controls(cx: &mut TestAppContext) {
        let a = Rc::new(Cell::new(0));
        let b = Rc::new(Cell::new(0));
        let (a_ref, b_ref) = (Rc::clone(&a), Rc::clone(&b));
        let (_view, cx) = cx.add_window_view(move |window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            TabHost {
                focus,
                clicks: a_ref,
                second_clicks: b_ref,
            }
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(400.), px(200.)));
        assert!(cx.refresh().is_ok());

        // Tab to first control and activate via Enter.
        press_key(cx, "tab");
        press_key(cx, "enter");
        assert_eq!((a.get(), b.get()), (1, 0));

        // Tab to second control and activate via Space.
        press_key(cx, "tab");
        press_key(cx, "space");
        assert_eq!((a.get(), b.get()), (1, 1));

        // Shift-Tab back to first control and activate via Space.
        press_key(cx, "shift-tab");
        press_key(cx, "space");
        assert_eq!((a.get(), b.get()), (2, 1));
    }

    #[gpui::test]
    fn modal_scope_blocks_background_and_allows_modal_controls(cx: &mut TestAppContext) {
        let (_view, cx) = cx.add_window_view(|_, _| gpui::Empty);
        let modal = cx.update(|_, cx| cx.focus_handle());
        let bg_tag = modal_tag();
        let modal_tag_in = within_modal(&modal, modal_tag);

        assert!(bg_tag.is_none());
        assert_eq!(modal_tag_in, Some(modal.clone()));
        assert!(cx.update(|w, cx| modal_allows(&bg_tag, w, cx)));

        cx.update(|w, cx| set_modal(Some(modal.clone()), w, cx));
        assert!(!cx.update(|w, cx| modal_allows(&bg_tag, w, cx)));
        assert!(cx.update(|w, cx| modal_allows(&modal_tag_in, w, cx)));

        cx.update(|w, cx| set_modal(None, w, cx));
        assert!(cx.update(|w, cx| modal_allows(&bg_tag, w, cx)));
    }

    #[gpui::test]
    fn autoscroll_with_scroll_handle_renders_focused_row_into_view_via_animation_frame(
        cx: &mut TestAppContext,
    ) {
        use gpui::ScrollHandle;

        struct QueueHost {
            focus: FocusHandle,
            scroll: ScrollHandle,
            revealed: Rc<RefCell<Option<FocusHandle>>>,
        }
        impl Render for QueueHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let mut rows = div()
                    .id("body")
                    .h(px(120.))
                    .w(px(240.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .flex()
                    .flex_col();
                for i in 0..10usize {
                    rows = rows.child(reveal_focus(
                        div()
                            .id(("q", i))
                            .debug_selector(move || format!("q-{i}"))
                            .h(px(40.))
                            .flex_none()
                            .keyboard_button(format!("Item {i}"), rgba(0x5588ffff)),
                    ));
                }
                let scroll = self.scroll.clone();
                div()
                    .id("q-root")
                    .track_focus(&self.focus)
                    .size_full()
                    .on_key_down(|event: &KeyDownEvent, window, cx| {
                        if handle_tab_navigation(event, None, window, cx) {
                            cx.stop_propagation();
                        }
                    })
                    .child(autoscroll_on_focus(
                        Rc::clone(&self.revealed),
                        rows,
                        move |viewport, target, window, _| {
                            let delta = reveal_delta(viewport, target, 0., 8.);
                            if delta != 0. {
                                let offset = scroll.offset();
                                let max_y = scroll.max_offset().y.max(px(0.));
                                let next_y = (offset.y - px(delta)).clamp(-max_y, px(0.));
                                if next_y != offset.y {
                                    scroll.set_offset(gpui::point(offset.x, next_y));
                                    window.request_animation_frame();
                                }
                            }
                        },
                    ))
            }
        }

        let scroll = ScrollHandle::new();
        let scroll_ref = scroll.clone();
        let (_host, cx) = cx.add_window_view(move |window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            QueueHost {
                focus,
                scroll: scroll_ref,
                revealed: Rc::default(),
            }
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(240.), px(120.)));
        assert!(cx.refresh().is_ok());

        let mut scheduled_frames = 0;
        for _ in 0..7 {
            let keystroke = Keystroke::parse("tab").unwrap_or_else(|e| unreachable!("{e}"));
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
            cx.run_until_parked();
            scheduled_frames += cx.update(|w, cx| w.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        assert!(
            scheduled_frames > 0,
            "autoscroll must schedule a real next frame via request_animation_frame"
        );
        assert!(
            f32::from(scroll.offset().y) <= -160.,
            "ScrollHandle offset moved down (got {:?})",
            scroll.offset()
        );
        let q6 = cx
            .debug_bounds("q-6")
            .unwrap_or_else(|| unreachable!("q-6 rendered"));
        assert!(
            f32::from(q6.top()) >= 0. && f32::from(q6.bottom()) <= 120.,
            "q-6 rendered bounds must be inside viewport without forced refresh (got {q6:?})"
        );
    }

    #[gpui::test]
    fn tab_group_orders_controls_without_focusing_container_on_click(cx: &mut TestAppContext) {
        struct GroupHost {
            focus: FocusHandle,
        }
        impl Render for GroupHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let ring = rgba(0x5588ffff);
                div()
                    .id("group-root")
                    .track_focus(&self.focus)
                    .size_full()
                    .child(tab_group(
                        2,
                        div()
                            .id("inert-section")
                            .size_full()
                            .child(div().id("btn").size(px(30.)).keyboard_button("Go", ring)),
                    ))
            }
        }
        let (host, cx) = cx.add_window_view(|window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            GroupHost { focus }
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(300.), px(200.)));
        assert!(cx.refresh().is_ok());

        let root = host.read_with(cx, |h, _| h.focus.clone());
        // Click empty space inside tab_group(2, ...) well away from the button.
        cx.simulate_click(gpui::point(px(200.), px(150.)), Modifiers::none());
        assert!(cx.refresh().is_ok());
        assert_eq!(
            cx.update(|w, cx| w.focused(cx)),
            Some(root),
            "clicking empty space inside tab_group must not focus the container"
        );
    }
}
