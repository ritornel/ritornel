//! Shared main window controls ("Controls" in docs/internals/desktop.md).
//! Buttons live in `button.rs`. The desktop app keeps its Settings controls
//! in `settings/controls.rs`.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    App, Bounds, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement, Pixels,
    Point, RenderOnce, Role as A11yRole, SharedString, Size, Stateful, StatefulInteractiveElement,
    Styled, Window, div, point, prelude::FluentBuilder, px, size,
};

use crate::InteractiveExt as _;
use crate::button::Button;
use crate::marks::{Mark, SAID};
use crate::overlay::{EDGE_MARGIN, capture_bounds};
use crate::theme::{self, Status};
use crate::tracked::Tracked;

/// Window anchor point for a pop-up menu attached to a control's measured
/// `bounds`, clamped inside `viewport` with [`EDGE_MARGIN`].
///
/// When `under_selected` is `true`, anchors at the control's left-center so
/// menus that position their checked item (`NSMenu` `positioningItem` and
/// drawn menus with `under: Some(idx)`) align that item over the control.
/// Otherwise anchors 4 pt below the control's bottom-left corner.
pub fn menu_anchor(
    bounds: Bounds<Pixels>,
    viewport: Size<Pixels>,
    under_selected: bool,
) -> Point<Pixels> {
    let max_x = (f32::from(viewport.width) - EDGE_MARGIN).max(EDGE_MARGIN);
    let max_y = (f32::from(viewport.height) - EDGE_MARGIN).max(EDGE_MARGIN);
    let x = f32::from(bounds.origin.x).clamp(EDGE_MARGIN, max_x);
    let y = if under_selected {
        f32::from(bounds.center().y)
    } else {
        f32::from(bounds.bottom()) + 4.
    }
    .clamp(EDGE_MARGIN, max_y);
    point(px(x), px(y))
}

type SelectHandler = Box<dyn Fn(&Bounds<Pixels>, &mut Window, &mut App)>;

/// A pop-up select button: its current choice on `fill`, `width` wide so that
/// it does not change size with the choice, and the chevron at its right in
/// the accent, as the system's pop-ups have theirs. Captures its measured
/// window bounds so pointer and keyboard activation both anchor the menu to
/// the control, exposes live `aria_expanded`, and owns its disabled state.
#[derive(IntoElement)]
pub struct Select {
    id: ElementId,
    label: SharedString,
    width: f32,
    open: bool,
    disabled: bool,
    on_open: Option<SelectHandler>,
}

impl std::fmt::Debug for Select {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Select")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("width", &self.width)
            .field("open", &self.open)
            .field("disabled", &self.disabled)
            .finish_non_exhaustive()
    }
}

impl Select {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, width: f32) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            width,
            open: false,
            disabled: false,
            on_open: None,
        }
    }

    /// Whether this select's menu is currently open (`aria_expanded`).
    pub fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    /// Whether the select cannot be used now: dims it and blocks hover, press,
    /// Tab focus, and menu opening.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Invoked on pointer click or keyboard activation with the control's
    /// measured window bounds.
    pub fn on_open(
        mut self,
        handler: impl Fn(&Bounds<Pixels>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_open = Some(Box::new(handler));
        self
    }

    /// Builds the configured `Stateful<Div>` for callers that attach a custom
    /// focus handle (such as the UI gallery).
    pub fn into_div(self) -> Stateful<gpui::Div> {
        let selector = self.id.to_string();
        let bounds = Rc::new(Cell::new(None));
        let mut control = div()
            .id(self.id)
            .debug_selector(move || selector.clone())
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .w(px(self.width))
            .h(px(theme::control::POP_UP))
            .pl(px(theme::space::LG))
            .rounded(px(theme::radius::MD))
            .bg(theme::fill())
            .text_size(px(theme::text::CONTROL))
            .text_color(theme::ink())
            .font_weight(theme::text::WEIGHT_SEMIBOLD);

        if self.disabled {
            control = control
                .role(A11yRole::Button)
                .aria_label(self.label.clone())
                .aria_expanded(false)
                .opacity(theme::DISABLED);
        } else {
            let captured = Rc::clone(&bounds);
            control = control
                .keyboard_disclosure(self.label.clone(), self.open, theme::focus_ring())
                .hover(theme::hovered_on_fill)
                .active(theme::pressed)
                .when_some(self.on_open, move |div, handler| {
                    div.on_click(move |event: &ClickEvent, window, cx| {
                        let rect = captured
                            .get()
                            .unwrap_or_else(|| Bounds::new(event.position(), size(px(0.), px(0.))));
                        handler(&rect, window, cx);
                    })
                });
        }

        control
            .child(self.label)
            .child(
                div()
                    .absolute()
                    .right(px(9.))
                    .top(px(8.))
                    .child(crate::icons::icon("chevron", 14., theme::acc())),
            )
            .when(!self.disabled, |div| div.child(capture_bounds(bounds)))
    }
}

impl RenderOnce for Select {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.into_div()
    }
}

/// A page's title, at its top left: 30 points on a line of 42, bold, drawn
/// a little tighter (−0.022 em), as the system's large titles are.
pub fn page_title(text: impl Into<gpui::SharedString>) -> Tracked {
    theme::text::PAGE_TITLE.tracked(text, theme::ink())
}

/// The most a notice box is wide: its words stay easy to read.
const NOTICE: f32 = 680.;

/// A notice box, for what waits on you (`Status::Need`) or went wrong
/// (`Status::Fail`) on its page: what it is, after its mark, then since when
/// and what to do about it, and the button that does it, if one can. Its
/// words keep the ink's colours and its mark takes the status's text form,
/// since amber's own would not show on its tint. Any other status is said
/// on a line (`marks::said`).
pub fn notice(
    status: Status,
    what: impl Into<gpui::SharedString>,
    then: impl Into<gpui::SharedString>,
    action: Option<Button>,
) -> gpui::Div {
    notice_with(status, what, then, action)
}

/// The same with the several ways out of what it says, side by side.
pub fn notice_with(
    status: Status,
    what: impl Into<gpui::SharedString>,
    then: impl Into<gpui::SharedString>,
    actions: impl IntoIterator<Item = Button>,
) -> gpui::Div {
    debug_assert!(status.tint().is_some(), "{status:?} has no box");
    let actions: Vec<Button> = actions.into_iter().map(Button::compact).collect();
    div()
        .debug_selector(|| "notice".into())
        .max_w(px(NOTICE))
        .flex()
        .items_center()
        .gap(px(theme::space::XL))
        .px(px(14.))
        .py(px(theme::space::LG))
        .rounded(px(theme::radius::CARD_SM))
        .when_some(status.tint(), |notice, tint| notice.bg(tint))
        .child(
            div()
                .debug_selector(|| "notice-words".into())
                .flex_1()
                .min_w_0()
                .flex()
                .gap(px(theme::space::MD))
                .text_size(px(theme::text::NOTICE))
                .line_height(px(19.))
                .text_color(theme::ink())
                .child(
                    // In the middle of the first line.
                    div()
                        .flex_none()
                        .mt(px((19. - SAID) / 2.))
                        .child(Mark::here(status).draw_in(SAID, status.text())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .font_weight(theme::text::WEIGHT_SEMIBOLD)
                                .child(what.into()),
                        )
                        .child(
                            div()
                                .text_size(px(theme::text::CONTROL))
                                .text_color(theme::dim())
                                .child(then.into()),
                        ),
                ),
        )
        .when(!actions.is_empty(), |notice| {
            notice.child(
                div()
                    .flex()
                    .flex_none()
                    .gap(px(theme::space::MD))
                    .children(actions),
            )
        })
}

/// A switch, with its label before it: a capsule 34 points by 20, in the
/// accent while it is on, with a knob that stands at its side of it. A
/// click anywhere on the two turns it. One that cannot be turned is faded.
pub fn toggle(
    id: impl Into<ElementId>,
    label: impl Into<gpui::SharedString>,
    on: bool,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<gpui::Div> {
    let id = id.into();
    let label = label.into();
    let selector = id.to_string();
    let track = if on { theme::acc() } else { theme::fill2() };
    // Off, the edge is what shows the switch on its ground.
    let edge = if on { theme::acc() } else { theme::faint() };
    let knob = if on { theme::on_accent() } else { theme::dim() };
    div()
        .id(id)
        .debug_selector(move || selector.clone())
        .flex()
        .flex_none()
        .items_center()
        .gap(px(9.))
        .rounded(px(theme::radius::SM))
        .role(A11yRole::Switch)
        .aria_label(label.clone())
        .aria_toggled(on.into())
        .when(!enabled, |toggle| toggle.opacity(theme::DISABLED))
        .when(enabled, |toggle| {
            toggle
                .keyboard_focus(theme::focus_ring())
                .active(theme::pressed)
                .on_click(on_click)
        })
        .child(div().text_color(theme::ink()).child(label))
        .child(
            div()
                .relative()
                .w(px(34.))
                .h(px(20.))
                .rounded_full()
                .border_1()
                .border_color(edge)
                .bg(track)
                .child(
                    div()
                        .absolute()
                        .top(px(2.))
                        .left(px(if on { 16. } else { 2. }))
                        .size(px(14.))
                        .rounded_full()
                        .bg(knob),
                ),
        )
}

#[cfg(test)]
mod tests {
    use gpui::{Context, IntoElement, Modifiers, Render, VisualContext as _, size};

    use super::*;

    #[derive(Default)]
    struct Host {
        opened: Option<Bounds<Pixels>>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .p(px(24.))
                .flex()
                .flex_col()
                .child(
                    Select::new("pop-up", "Recently added", 141.)
                        .open(self.opened.is_some())
                        .on_open(cx.listener(|host, bounds: &Bounds<Pixels>, _, cx| {
                            host.opened = Some(*bounds);
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .debug_selector(|| "title".into())
                        .child(page_title("Library")),
                )
        }
    }

    #[gpui::test]
    fn select_keeps_width_and_captures_bounds_on_click(cx: &mut gpui::TestAppContext) {
        let (host, cx) = cx.add_window_view(|_, _| Host::default());
        cx.simulate_window_resize(cx.window_handle(), size(px(600.), px(400.)));
        assert!(cx.refresh().is_ok());

        let popup = cx
            .debug_bounds("pop-up")
            .unwrap_or_else(|| unreachable!("pop-up"));
        // Click near the right edge (chevron): Select reports its full control bounds,
        // never just the raw click coordinate.
        let click_at = point(popup.right() - px(6.), popup.bottom() - px(4.));
        cx.simulate_click(click_at, Modifiers::none());
        assert_eq!(host.read_with(cx, |host, _| host.opened), Some(popup));

        assert_eq!(
            cx.debug_bounds("pop-up").map(|bounds| bounds.size),
            Some(size(px(141.), px(30.))),
        );
        assert_eq!(
            cx.debug_bounds("title").map(|bounds| bounds.size.height),
            Some(px(42.)),
        );
    }

    #[gpui::test]
    fn select_keyboard_open_disabled_blocking_aria_expanded_and_clamping(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{Element as _, FocusHandle, KeyDownEvent, KeyUpEvent, Keystroke, PlatformInput};

        // AccessKit metadata: open reflects aria_expanded; disabled is false.
        let closed = Select::new("sort", "Title", 120.).open(false).into_div();
        let mut node = Default::default();
        closed.write_a11y_info(&mut node);
        assert_eq!(closed.a11y_role(), Some(A11yRole::Button));
        assert_eq!(node.label(), Some("Title"));
        assert_eq!(node.is_expanded(), Some(false));

        let opened = Select::new("sort", "Title", 120.).open(true).into_div();
        let mut node = Default::default();
        opened.write_a11y_info(&mut node);
        assert_eq!(node.is_expanded(), Some(true));

        let locked = Select::new("sort", "Title", 120.)
            .open(true)
            .disabled(true)
            .into_div();
        let mut node = Default::default();
        locked.write_a11y_info(&mut node);
        assert_eq!(node.is_expanded(), Some(false));

        // menu_anchor clamps inside EDGE_MARGIN on both axes.
        let viewport = size(px(860.), px(560.));
        let normal = Bounds::new(point(px(40.), px(100.)), size(px(148.), px(30.)));
        assert_eq!(
            menu_anchor(normal, viewport, true),
            point(px(40.), px(115.))
        );
        assert_eq!(
            menu_anchor(normal, viewport, false),
            point(px(40.), px(134.))
        );
        let corner = Bounds::new(point(px(858.), px(555.)), size(px(148.), px(30.)));
        assert_eq!(
            menu_anchor(corner, viewport, false),
            point(px(860. - EDGE_MARGIN), px(560. - EDGE_MARGIN))
        );
        let negative = Bounds::new(point(px(-20.), px(-10.)), size(px(148.), px(30.)));
        assert_eq!(
            menu_anchor(negative, viewport, true),
            point(px(EDGE_MARGIN), px(EDGE_MARGIN))
        );

        struct SelectHost {
            focus: FocusHandle,
            open: bool,
            anchored: Option<Bounds<Pixels>>,
            disabled_clicks: usize,
            picked: &'static str,
        }

        impl Render for SelectHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("select-host")
                    .track_focus(&self.focus)
                    .size_full()
                    .p(px(32.))
                    .flex()
                    .gap(px(12.))
                    .on_key_down(cx.listener(|host, event: &KeyDownEvent, window, cx| {
                        if host.open && event.keystroke.key == "escape" {
                            host.open = false;
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                        if host.open && event.keystroke.key == "down" {
                            host.picked = "By year";
                            host.open = false;
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                        if crate::handle_tab_navigation(event, None, window, cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        Select::new("disabled-select", "Locked", 120.)
                            .disabled(true)
                            .on_open(cx.listener(|host, _, _, _| host.disabled_clicks += 1)),
                    )
                    .child(
                        Select::new("active-select", self.picked, 140.)
                            .open(self.open)
                            .on_open(cx.listener(|host, bounds: &Bounds<Pixels>, _, cx| {
                                host.open = !host.open;
                                host.anchored = Some(*bounds);
                                cx.notify();
                            })),
                    )
                    .child(
                        Select::new("second-select", "Artist", 120.)
                            .on_open(cx.listener(|_, _, _, _| {})),
                    )
            }
        }

        let (host, cx) = cx.add_window_view(|window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            SelectHost {
                focus,
                open: false,
                anchored: None,
                disabled_clicks: 0,
                picked: "By artist",
            }
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(640.), px(400.)));
        assert!(cx.refresh().is_ok());

        // Clicking the disabled select does nothing.
        let disabled = cx
            .debug_bounds("disabled-select")
            .unwrap_or_else(|| unreachable!("disabled-select"));
        cx.simulate_click(disabled.center(), Modifiers::none());
        assert_eq!(host.read_with(cx, |h, _| h.disabled_clicks), 0);

        let press = |cx: &mut gpui::VisualTestContext, spec: &'static str| {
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
        };

        // Tab skips disabled-select and lands on active-select; Return opens it anchored
        // to its measured bounds (never (0, 0)).
        let active = cx
            .debug_bounds("active-select")
            .unwrap_or_else(|| unreachable!("active-select"));
        press(cx, "tab");
        press(cx, "enter");
        assert!(host.read_with(cx, |h, _| h.open));
        assert_eq!(host.read_with(cx, |h, _| h.anchored), Some(active));
        assert_ne!(active.origin, point(px(0.), px(0.)));

        // Escape cancels without changing the choice.
        press(cx, "escape");
        assert!(!host.read_with(cx, |h, _| h.open));
        assert_eq!(host.read_with(cx, |h, _| h.picked), "By artist");

        // Space opens again, and choosing updates the label and closes.
        press(cx, "space");
        assert!(host.read_with(cx, |h, _| h.open));
        press(cx, "down");
        assert!(!host.read_with(cx, |h, _| h.open));
        assert_eq!(host.read_with(cx, |h, _| h.picked), "By year");

        // Cycling focus visits only the two enabled selects (disabled is never a tab stop).
        let first = cx.update(|w, cx| w.focused(cx));
        press(cx, "tab");
        let second = cx.update(|w, cx| w.focused(cx));
        press(cx, "tab");
        let third = cx.update(|w, cx| w.focused(cx));
        assert_ne!(first, second);
        assert_eq!(third, first, "disabled Select must not take Tab focus");
    }

    #[derive(Default)]
    struct Boxes {
        status: Option<Status>,
        action: bool,
        clicks: usize,
    }

    impl Render for Boxes {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let action = self.action.then(|| {
                Button::new("again", "Try again", crate::button::Role::Secondary)
                    .on_click(cx.listener(|boxes, _, _, _| boxes.clicks += 1))
            });
            div()
                .w(px(900.))
                .flex()
                .flex_col()
                .children(self.status.map(|status| {
                    notice(
                        status,
                        "The invented disk could not be read.",
                        "Failing since today at 9:00 PM.",
                        action,
                    )
                }))
        }
    }

    #[gpui::test]
    fn a_notice_says_need_or_fail_on_its_tint_with_or_without_a_button(
        cx: &mut gpui::TestAppContext,
    ) {
        let (boxes, cx) = cx.add_window_view(|_, _| Boxes::default());
        cx.simulate_window_resize(cx.window_handle(), size(px(1000.), px(400.)));
        for status in [Status::Need, Status::Fail] {
            for action in [false, true] {
                boxes.update(cx, |boxes, cx| {
                    (boxes.status, boxes.action, boxes.clicks) = (Some(status), action, 0);
                    cx.notify();
                });
                assert!(cx.refresh().is_ok());
                let bounds = cx.debug_bounds("notice");
                assert!(
                    bounds.is_some_and(|bounds| bounds.size.width <= px(NOTICE)
                        && bounds.size.height >= px(2. * 18.)),
                    "{status:?}: {bounds:?}"
                );
                // It lies on its tint, after its mark.
                let quads = cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window
                        .rendered_scene()
                        .quads
                        .iter()
                        .filter_map(|quad| quad.background.as_solid())
                        .collect::<Vec<_>>()
                });
                let tint = status.tint().map(gpui::Hsla::from);
                assert!(tint.is_some_and(|tint| quads.contains(&tint)), "{status:?}");
                assert!(quads.contains(&status.text().into()), "{status:?}");

                // With no button its words run to its own edge, and no gap
                // is kept for one.
                let words = cx.debug_bounds("notice-words");
                let (Some(notice), Some(words)) = (bounds, words) else {
                    unreachable!("the box and its words are drawn");
                };
                assert_eq!(
                    words.right() == notice.right() - px(14.),
                    !action,
                    "{notice:?} {words:?}"
                );

                let button = cx.debug_bounds("again");
                assert_eq!(button.is_some(), action, "{status:?}");
                if let Some(button) = button {
                    assert_eq!(button.size.height, px(28.), "a box's button is compact");
                    cx.simulate_click(button.center(), Modifiers::none());
                }
                assert_eq!(
                    boxes.read_with(cx, |boxes, _| boxes.clicks),
                    usize::from(action)
                );
            }
        }
    }

    #[gpui::test]
    fn shared_controls_expose_accesskit_roles_and_keyboard_navigation(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::Cell;
        use std::rc::Rc;

        use gpui::{Element as _, FocusHandle, KeyDownEvent, KeyUpEvent, Keystroke, PlatformInput};

        // Direct AccessKit metadata verification via GPUI's Element a11y hooks.
        let pop = Select::new("sort", "Title", 120.).into_div();
        assert_eq!(pop.a11y_role(), Some(A11yRole::Button));

        let sw = toggle("skip", "Skip retags", true, true, |_, _, _| {});
        assert_eq!(sw.a11y_role(), Some(A11yRole::Switch));

        struct ControlsHost {
            focus: FocusHandle,
            tab: usize,
            toggled: bool,
            slider: Rc<Cell<f64>>,
        }

        impl Render for ControlsHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let slider = Rc::clone(&self.slider);
                let tab = |at, label: &'static str| {
                    div()
                        .id(label)
                        .keyboard_tab(label, self.tab == at, theme::focus_ring())
                        .on_key_down(cx.listener(move |host, event: &KeyDownEvent, window, cx| {
                            if let Some(next) =
                                crate::step_focus(&event.keystroke, at, 2, true, window, cx)
                            {
                                host.tab = next;
                                cx.notify();
                                cx.stop_propagation();
                            }
                        }))
                        .child(label)
                };
                let albums = tab(0, "Albums");
                assert_eq!(albums.a11y_role(), Some(A11yRole::Tab));
                let tabs = div()
                    .id("tabs")
                    .role(A11yRole::TabList)
                    .child(albums)
                    .child(tab(1, "Artists"));
                div()
                    .id("controls-host")
                    .track_focus(&self.focus)
                    .size_full()
                    .on_key_down(|event: &KeyDownEvent, window, cx| {
                        if crate::handle_tab_navigation(event, None, window, cx) {
                            cx.stop_propagation();
                        }
                    })
                    .child(tabs)
                    .child(toggle(
                        "sw",
                        "Auto",
                        self.toggled,
                        true,
                        cx.listener(|h, _, _, cx| {
                            h.toggled = !h.toggled;
                            cx.notify();
                        }),
                    ))
                    .child(div().id("vol").size(px(100.)).keyboard_slider(
                        "Volume",
                        crate::Slider {
                            value: self.slider.get(),
                            range: 0.0..=100.,
                            step: 5.,
                            big_step: 20.,
                            enabled: true,
                        },
                        theme::focus_ring(),
                        move |change, _, _| slider.set(change.apply(slider.get(), 0.0..=100.)),
                    ))
            }
        }

        let slider_val = Rc::new(Cell::new(50.));
        let s = Rc::clone(&slider_val);
        let (host, cx) = cx.add_window_view(|window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            ControlsHost {
                focus,
                tab: 0,
                toggled: false,
                slider: s,
            }
        });
        assert!(cx.refresh().is_ok());

        let press = |cx: &mut gpui::VisualTestContext, spec: &'static str| {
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
        };

        // Tab -> first tab -> Right arrow moves selection & focus to "Artists".
        press(cx, "tab");
        press(cx, "right");
        assert_eq!(host.read_with(cx, |h, _| h.tab), 1);

        // One more Tab advances from "Artists" onto the toggle -> Space flips toggle.
        press(cx, "tab");
        press(cx, "space");
        assert!(host.read_with(cx, |h, _| h.toggled));

        // Tab onto slider -> Right (+5), Shift+Right (+20), Home (0), End (100).
        press(cx, "tab");
        press(cx, "right");
        assert_eq!(slider_val.get(), 55.);
        press(cx, "shift-right");
        assert_eq!(slider_val.get(), 75.);
        press(cx, "home");
        assert_eq!(slider_val.get(), 0.);
        press(cx, "end");
        assert_eq!(slider_val.get(), 100.);
    }
}
