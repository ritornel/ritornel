//! Shared main window controls ("Controls" in docs/internals/desktop.md).
//! Buttons live in `button.rs`. The desktop app keeps its Settings controls
//! in `settings/controls.rs`.

use gpui::{
    App, ClickEvent, ElementId, InteractiveElement, ParentElement, Role as A11yRole, Stateful,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::InteractiveExt as _;
use crate::button::Button;
use crate::marks::{Mark, SAID};
use crate::theme::{self, Status};
use crate::tracked::Tracked;

/// A pop-up button: its choice on `fill`, `width` wide so that it does not
/// change size with the choice, and the chevron at its right in the accent,
/// as the system's pop-ups have theirs. The menu it opens is `on_click`'s.
pub fn pop_up(
    id: impl Into<ElementId>,
    label: impl Into<gpui::SharedString>,
    width: f32,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<gpui::Div> {
    let label = label.into();
    div()
        .id(id)
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .w(px(width))
        .h(px(theme::control::POP_UP))
        .pl(px(theme::space::LG))
        .rounded(px(theme::radius::MD))
        .bg(theme::fill())
        .keyboard_disclosure(label.clone(), false, theme::focus_ring())
        .hover(theme::hovered_on_fill)
        .active(theme::pressed)
        .text_size(px(theme::text::CONTROL))
        .text_color(theme::ink())
        .font_weight(theme::text::WEIGHT_SEMIBOLD)
        .on_click(on_click)
        .child(label)
        .child(
            div()
                .absolute()
                .right(px(9.))
                .top(px(8.))
                .child(crate::icons::icon("chevron", 14., theme::acc())),
        )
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
        opened: bool,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .flex()
                .flex_col()
                .child(
                    pop_up(
                        "sort",
                        "Recently added",
                        141.,
                        cx.listener(|host, _, _, _| {
                            host.opened = true;
                        }),
                    )
                    .debug_selector(|| "pop-up".into()),
                )
                .child(
                    div()
                        .debug_selector(|| "title".into())
                        .child(page_title("Library")),
                )
        }
    }

    #[gpui::test]
    fn pop_up_keeps_its_width(cx: &mut gpui::TestAppContext) {
        let (host, cx) = cx.add_window_view(|_, _| Host::default());
        cx.simulate_window_resize(cx.window_handle(), size(px(600.), px(400.)));
        assert!(cx.refresh().is_ok());

        let popup = cx
            .debug_bounds("pop-up")
            .unwrap_or_else(|| unreachable!("pop-up"));
        cx.simulate_click(popup.center(), Modifiers::none());
        assert!(host.read_with(cx, |host, _| host.opened));

        assert_eq!(
            cx.debug_bounds("pop-up").map(|bounds| bounds.size),
            Some(size(px(141.), px(30.))),
        );
        assert_eq!(
            cx.debug_bounds("title").map(|bounds| bounds.size.height),
            Some(px(42.)),
        );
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
        let pop = pop_up("sort", "Title", 120., |_, _, _| {});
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
