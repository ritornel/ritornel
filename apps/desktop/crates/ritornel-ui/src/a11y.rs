//! Shared keyboard navigation, `focus_visible` ring styling, and native GPUI
//! AccessKit accessibility helpers.

use std::ops::RangeInclusive;

use gpui::{
    AccessibleAction, App, BoxShadow, Div, FocusHandle, InteractiveElement, KeyDownEvent,
    Keystroke, Rgba, Role, SharedString, Stateful, StatefulInteractiveElement, StyleRefinement,
    Window, px,
};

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
    fn tab_section(self, index: isize) -> Self;
    fn keyboard_focus(self, ring: Rgba) -> Self;
    fn keyboard_button(self, label: impl Into<SharedString>, ring: Rgba) -> Self;
    fn keyboard_tab(self, label: impl Into<SharedString>, selected: bool, ring: Rgba) -> Self;
    fn keyboard_disclosure(self, label: impl Into<SharedString>, open: bool, ring: Rgba) -> Self;
    fn keyboard_slider(
        self,
        label: impl Into<SharedString>,
        slider: Slider,
        ring: Rgba,
        on_set: impl Fn(f64, &mut Window, &mut App) + Clone + 'static,
    ) -> Self;
}

impl InteractiveExt for Stateful<Div> {
    fn tab_section(self, index: isize) -> Self {
        self.tab_group().tab_index(index).tab_stop(false)
    }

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
        on_set: impl Fn(f64, &mut Window, &mut App) + Clone + 'static,
    ) -> Self {
        let (min, max) = (*slider.range.start(), *slider.range.end());
        let (step, val) = (slider.step, slider.value);
        let base = self
            .role(Role::Slider)
            .aria_label(label)
            .aria_min_numeric_value(min)
            .aria_max_numeric_value(max)
            .aria_numeric_value(val);
        if !slider.enabled {
            return base;
        }
        let (inc, dec) = (on_set.clone(), on_set.clone());
        base.keyboard_focus(ring)
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                let mods = event.keystroke.modifiers;
                if !plain_or_shift(mods) {
                    return;
                }
                let delta = if mods.shift { slider.big_step } else { step };
                let next = match event.keystroke.key.as_str() {
                    "left" | "down" => Some(val - delta),
                    "right" | "up" => Some(val + delta),
                    "home" => Some(min),
                    "end" => Some(max),
                    _ => None,
                };
                if let Some(next) = next {
                    on_set(next.clamp(min, max), window, cx);
                    cx.stop_propagation();
                }
            })
            .on_a11y_action(AccessibleAction::Increment, move |_, window, cx| {
                inc((val + step).clamp(min, max), window, cx);
            })
            .on_a11y_action(AccessibleAction::Decrement, move |_, window, cx| {
                dec((val - step).clamp(min, max), window, cx);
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
}
