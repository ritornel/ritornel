//! A live catalogue of the controls the desktop uses.
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Bounds, Context, Div, Entity, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, Styled, Subscription, Window, WindowAppearance,
    WindowBounds, WindowOptions, div, px, size,
};
use ritornel_ui::{
    ScrollState, ScrollView, accent,
    button::{Button, IconShape, IconSize, IconVariant, Role, icon_button},
    controls::{Select, notice, page_title, toggle},
    handle_tab_navigation,
    icons::Icons,
    marks::{self, Equalizer, Mark, StarAction, stars},
    theme::{self, Status},
};

#[cfg(feature = "capture")]
mod capture;
#[cfg(feature = "capture")]
mod platform;

const WIDTH: f32 = 880.;
const HEIGHT: f32 = 810.;
const HEADER: f32 = 88.;
const FOOTER: f32 = 44.;

fn reduced() -> bool {
    std::env::var_os("RITORNEL_GPUI_REDUCE_MOTION").is_some()
}

fn main() -> gpui::Result<()> {
    let mut args = std::env::args().skip(1);
    let script = match (args.next().as_deref(), args.next(), args.next()) {
        (None, None, None) => None,
        (Some("--script"), Some(script), None) => Some(script),
        _ => {
            return Err(
                std::io::Error::other("Usage: ritornel-ui-gallery [--script STEPS]").into(),
            );
        }
    };
    marks::follow_motion(reduced);
    theme::set_accent(
        std::env::var("RITORNEL_GPUI_ACCENT")
            .ok()
            .and_then(|s| accent::parse(&s))
            .flatten(),
    );
    #[cfg(feature = "capture")]
    if let Some(script) = script {
        return platform::capture(&script);
    }
    #[cfg(not(feature = "capture"))]
    if script.is_some() {
        return Err(std::io::Error::other("--script needs --features capture").into());
    }
    gpui_platform::application().with_assets(Icons).run(|cx| {
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(WIDTH), px(HEIGHT)),
                cx,
            ))),
            window_min_size: Some(size(px(860.), px(500.))),
            ..Default::default()
        };
        if let Err(error) = cx.open_window(options, |window, cx| {
            window.set_window_title("Ritornel · UI gallery");
            open(window, cx)
        }) {
            fail(error);
        }
    });
    Ok(())
}

fn fail(error: impl std::fmt::Display) -> ! {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "Gallery: {error}");
    std::process::exit(1)
}

fn open(window: &mut Window, cx: &mut App) -> Entity<Gallery> {
    theme::follow(window.appearance());
    cx.set_reduce_motion(reduced());
    cx.set_global(marks::SceneClock(Instant::now()));
    cx.new(|cx| Gallery::new(window, cx))
}

struct Gallery {
    focus: FocusHandle,
    sort: FocusHandle,
    scroll: Entity<ScrollState>,
    _observe: Subscription,
    started: Instant,
    shuffle: bool,
    enabled: bool,
    rating: u32,
    hover: Option<u32>,
    order: &'static str,
    menu: bool,
    last: String,
}

fn row(label: &'static str, controls: impl IntoElement) -> Div {
    div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(16.))
        .child(
            div()
                .w(px(132.))
                .flex_none()
                .text_color(theme::dim())
                .child(label),
        )
        .child(controls)
}

fn group() -> Div {
    div().flex().items_center().gap(px(14.))
}

fn section(title: &'static str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(theme::space::XL))
        .pb(px(theme::space::XXL))
        .child(
            div()
                .text_size(px(theme::text::SUB_HEADING))
                .font_weight(theme::text::WEIGHT_DEMI)
                .child(title),
        )
}

impl Gallery {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        ritornel_ui::restore_focus_on_loss(window, cx);
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let scroll = cx.new(|_| ScrollState::new());
        Self {
            focus,
            sort: cx.focus_handle().tab_stop(true),
            _observe: cx.observe(&scroll, |_, _, cx| cx.notify()),
            scroll,
            started: Instant::now(),
            shuffle: true,
            enabled: true,
            rating: 4,
            hover: None,
            order: "By artist",
            menu: false,
            last: "Ready".into(),
        }
    }

    fn buttons(&self, cx: &Context<Self>) -> Div {
        let mut table = section("Buttons");
        for (label, compact) in [("Regular", false), ("Compact", true)] {
            let mut buttons = group();
            for (name, role) in [
                ("Play", Role::Primary),
                ("Shuffle", Role::Secondary),
                ("Show all", Role::Quiet),
                ("Remove", Role::Destructive),
            ] {
                let mut button = Button::new(format!("{label}-{name}"), name, role);
                if compact {
                    button = button.compact();
                }
                if role == Role::Primary {
                    button = button.icon("play");
                }
                buttons = buttons.child(button.on_click(cx.listener(move |view, _, _, cx| {
                    view.last = format!("{label} · {name}");
                    cx.notify();
                })));
            }
            table = table.child(row(label, buttons));
        }
        let mut artwork = group()
            .bg(gpui::linear_gradient(
                105.,
                gpui::linear_color_stop(gpui::rgb(0x192f38), 0.),
                gpui::linear_color_stop(gpui::rgb(0x603b35), 1.),
            ))
            .p(px(14.))
            .rounded(px(12.))
            .gap(px(20.));
        for (state, closed, joined, options_opacity, menu_open, disabled) in [
            ("open", 0., 1., 1., false, false),
            ("menu", 0., 1., 1., true, false),
            ("disabled", 0., 1., 1., false, true),
            ("fading", 0.35, 1., 0.5, false, false),
            ("rounding", 0.75, 0.5, 0., false, false),
            ("closed", 1., 0., 0., false, false),
        ] {
            let mut pair = group().gap(px(0.));
            for (label, icon, role) in [
                ("Play", "play", Role::MediaPrimary),
                ("Playback options", "chevron", Role::MediaOptions),
            ] {
                if role == Role::MediaOptions && options_opacity <= 0. {
                    continue;
                }
                let mut button = Button::new(format!("{state}-{icon}"), label, role)
                    .icon(icon)
                    .collapse(closed)
                    .joined(if role == Role::MediaPrimary {
                        joined
                    } else {
                        0.
                    })
                    .disabled(disabled)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.last = format!("Artwork · {label}");
                        cx.notify();
                    }));
                if role == Role::MediaOptions {
                    button = button.menu_open(menu_open);
                }
                if role == Role::MediaOptions && options_opacity < 1. {
                    pair = pair.child(div().opacity(options_opacity).child(button));
                } else {
                    pair = pair.child(button);
                }
            }
            artwork = artwork.child(pair);
        }
        table
            .child(row(
                "Busy & disabled",
                group()
                    .child(
                        Button::new("sync", "Sync", Role::Primary)
                            .icon("check")
                            .busy(true),
                    )
                    .child(Button::new("loading", "Load more", Role::Secondary).busy(true))
                    .child(Button::new("disabled", "Add to", Role::Secondary).disabled(true))
                    .child(Button::new("delete", "Remove", Role::Destructive).disabled(true)),
            ))
            .child(row("On artwork", artwork))
    }

    fn close_sort(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = false;
        window.focus(&self.sort, cx);
        cx.notify();
    }

    fn selection(&self, cx: &Context<Self>) -> Div {
        let sort = Select::new("sort", self.order, 148.)
            .expanded(self.menu)
            .on_open(cx.listener(|view, _, window, cx| {
                if view.menu {
                    view.close_sort(window, cx);
                } else {
                    view.menu = true;
                    cx.notify();
                }
            }))
            .into_div()
            .track_focus(&self.sort);
        let mut choices = group().h(px(36.)).child(sort);
        if self.menu {
            let mut menu = theme::card(10.).flex().items_center().p(px(4.));
            for name in ["By artist", "By year"] {
                menu = menu.child(Button::new(name, name, Role::Quiet).compact().on_click(
                    cx.listener(move |view, _, window, cx| {
                        view.order = name;
                        view.last = name.into();
                        view.close_sort(window, cx);
                    }),
                ));
            }
            choices = choices.child(menu);
        }
        let mut artwork = group().p(px(6.));
        for radius in [10., 20.] {
            let sample = div()
                .relative()
                .size(px(40.))
                .rounded(px(radius))
                .bg(theme::fill())
                .child(marks::artwork_ring(radius, 1.));
            artwork = artwork.child(sample);
        }
        section("Selection")
            .child(row("Sort order", choices))
            .child(row("Artwork focus", artwork))
            .child(row(
                "Switches",
                group()
                    .child(toggle(
                        "enabled",
                        "Enable rating",
                        self.enabled,
                        true,
                        cx.listener(|view, _, _, cx| {
                            view.enabled = !view.enabled;
                            view.hover = None;
                            view.last = if view.enabled {
                                "Rating enabled"
                            } else {
                                "Rating disabled"
                            }
                            .into();
                            cx.notify();
                        }),
                    ))
                    .child(toggle("locked", "Read only", false, false, |_, _, _| {})),
            ))
    }

    fn playback(&self, cx: &mut Context<Self>) -> Div {
        let rating = stars(
            "song".into(),
            self.rating,
            self.hover,
            self.enabled,
            18.,
            cx,
            |view, star, over, _| {
                if over {
                    view.hover = Some(star);
                } else if view.hover == Some(star) {
                    view.hover = None;
                }
            },
            |view, action, cx| {
                view.rating = match action {
                    StarAction::Click(n) if n == view.rating => 0,
                    StarAction::Click(n) => n,
                    StarAction::Adjust(delta) => delta.apply(view.rating.into(), 0.0..=5.) as u32,
                };
                view.last = format!("Rating · {} of 5", view.rating);
                cx.notify();
            },
        );
        let icons = group()
            .child(
                icon_button("shuffle", "shuffle", "Shuffle")
                    .variant(IconVariant::Toggle)
                    .lit(self.shuffle)
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.shuffle = !view.shuffle;
                        view.last = if view.shuffle {
                            "Shuffle on"
                        } else {
                            "Shuffle off"
                        }
                        .into();
                        cx.notify();
                    })),
            )
            .child(
                icon_button("play", "play", "Play")
                    .variant(IconVariant::Solid)
                    .shape(IconShape::Circle)
                    .size(IconSize::Md)
                    .shortcut("Space")
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.last = "Play".into();
                        cx.notify();
                    })),
            )
            .child(
                icon_button("next", "next", "Next track")
                    .variant(IconVariant::Subtle)
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.last = "Next".into();
                        cx.notify();
                    })),
            )
            .child(icon_button("repeat", "repeat", "Repeat").disabled(true))
            .child(icon_button("sync-icon", "dots", "Working").busy(true));
        section("Playback")
            .child(row("Icon buttons", icons))
            .child(row(
                "Rating & activity",
                group()
                    .child(rating)
                    .child(
                        Equalizer::playback(Duration::ZERO, Some(self.started), cx)
                            .draw(theme::acc()),
                    )
                    .child(
                        Equalizer::playback(Duration::from_millis(450), None, cx)
                            .draw(theme::dim()),
                    ),
            ))
    }

    fn status(&self, cx: &Context<Self>) -> Div {
        let mut marks = group();
        let mut pills = group();
        for (status, label) in [
            (Status::Quiet, "Idle"),
            (Status::Ok, "Ready"),
            (Status::Working, "Syncing"),
            (Status::Need, "Waiting"),
            (Status::Fail, "Failed"),
        ] {
            let (ground, ink) = status.pill();
            pills = pills.child(
                div()
                    .rounded_full()
                    .bg(ground)
                    .text_color(ink)
                    .px(px(12.))
                    .py(px(3.))
                    .child(label),
            );
            marks = marks.child(
                group()
                    .gap(px(7.))
                    .child(Mark::away(status).draw(8.))
                    .child(marks::said(Mark::here(status), label)),
            );
        }
        section("Status")
            .child(row("Marks", marks))
            .child(row("Pills", pills))
            .child(row(
                "Needs attention",
                notice(
                    Status::Need,
                    "Player offline",
                    "Disconnected at 10:24 AM",
                    Some(
                        Button::new("retry", "Try again", Role::Secondary).on_click(cx.listener(
                            |view, _, _, cx| {
                                view.last = "Try again".into();
                                cx.notify();
                            },
                        )),
                    ),
                ),
            ))
            .child(row(
                "Failure",
                notice(
                    Status::Fail,
                    "Sync failed at 10:30 AM",
                    "Reconnect the player and try again",
                    None,
                ),
            ))
            .child(row(
                "Raised surface",
                group()
                    .child(
                        theme::card(theme::radius::CARD)
                            .px(px(20.))
                            .py(px(14.))
                            .child("Options"),
                    )
                    .child(
                        div()
                            .rounded(px(theme::radius::CARD))
                            .bg(theme::ink())
                            .text_color(theme::bg())
                            .px(px(theme::space::XL))
                            .py(px(theme::space::LG))
                            .child(marks::said_on_ink(Mark::here(Status::Ok), "Saved")),
                    ),
            ))
    }
}

fn appearance(cx: &Context<Gallery>) -> impl IntoElement {
    if matches!(
        std::env::var("RITORNEL_GPUI_APPEARANCE").as_deref(),
        Ok("dark" | "light")
    ) {
        return div()
            .text_color(theme::dim())
            .child(if theme::dark() { "Dark" } else { "Light" })
            .into_any_element();
    }
    toggle(
        "appearance",
        "Dark appearance",
        theme::dark(),
        true,
        cx.listener(|_, _, _, cx| {
            theme::follow(if theme::dark() {
                WindowAppearance::Light
            } else {
                WindowAppearance::Dark
            });
            cx.notify();
        }),
    )
    .into_any_element()
}

impl Render for Gallery {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bounds = window.viewport_size();
        let height = f32::from(bounds.height) - HEADER - FOOTER;
        self.scroll
            .update(cx, |state, cx| state.frame(height, window, cx));
        let content = div()
            .px(px(40.))
            .py(px(20.))
            .flex()
            .flex_col()
            .child(self.buttons(cx))
            .child(self.selection(cx))
            .child(self.playback(cx))
            .child(self.status(cx));
        let page = ScrollView::new(
            "gallery",
            self.scroll.clone(),
            bounds.width.into(),
            theme::scrollbar(),
            content,
        )
        .aria_label("Components");
        div()
            .id("gallery-window")
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .bg(theme::bg())
            .text_color(theme::ink())
            .text_size(px(theme::text::BODY))
            .line_height(px(20.))
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                if handle_tab_navigation(event, None, window, cx) {
                    cx.stop_propagation();
                } else if event.keystroke.key == "escape" && view.menu {
                    view.close_sort(window, cx);
                } else if view
                    .scroll
                    .update(cx, |state, cx| state.scroll_key(&event.keystroke, cx))
                {
                    cx.stop_propagation();
                }
            }))
            .child(
                group()
                    .h(px(HEADER))
                    .flex_none()
                    .px(px(40.))
                    .border_b_1()
                    .border_color(theme::line())
                    .child(page_title("Controls"))
                    .child(div().flex_1())
                    .child(appearance(cx)),
            )
            .child(div().relative().h(px(height)).child(page))
            .child(
                group()
                    .h(px(FOOTER))
                    .px(px(40.))
                    .flex_none()
                    .border_t_1()
                    .border_color(theme::line())
                    .bg(theme::bar_bg())
                    .child(div().text_color(theme::dim()).child("Last action"))
                    .child(self.last.clone()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::VisualContext;

    #[gpui::test]
    fn controls_share_live_state(cx: &mut gpui::TestAppContext) {
        let (gallery, cx) = cx.add_window_view(Gallery::new);
        cx.simulate_window_resize(cx.window_handle(), size(px(WIDTH), px(HEIGHT)));
        cx.refresh().unwrap();
        for (selector, expected) in [
            ("Regular-Play", "Regular · Play"),
            ("enabled", "Rating disabled"),
            ("sort", "Rating disabled"),
            ("By year", "By year"),
        ] {
            let at = cx
                .debug_bounds(selector)
                .expect("control is visible")
                .center();
            cx.simulate_click(at, gpui::Modifiers::none());
            assert_eq!(gallery.read_with(cx, |g, _| g.last.clone()), expected);
        }
        assert!(gallery.read_with(cx, |g, _| !g.menu && g.order == "By year" && !g.enabled));
    }

    #[gpui::test]
    fn closing_sort_restores_keyboard_traversal(cx: &mut gpui::TestAppContext) {
        let (gallery, cx) = cx.add_window_view(Gallery::new);
        cx.simulate_window_resize(cx.window_handle(), size(px(WIDTH), px(HEIGHT)));
        cx.refresh().unwrap();
        let sort = gallery.read_with(cx, |g, _| g.sort.clone());
        let press = |cx: &mut gpui::VisualTestContext, key: &'static str| {
            let keystroke = gpui::Keystroke::parse(key).unwrap();
            cx.update(|window, cx| {
                window.dispatch_event(
                    gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                        keystroke: keystroke.clone(),
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                );
                window.dispatch_event(
                    gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
                    cx,
                );
            });
            cx.refresh().unwrap();
            cx.run_until_parked();
        };
        for exit in ["escape", "click", "enter"] {
            cx.update(|window, cx| window.focus(&sort, cx));
            for key in ["enter", "tab", "tab"] {
                press(cx, key);
            }
            assert!(gallery.read_with(cx, |g, _| g.menu));
            assert!(!cx.update(|window, _| sort.is_focused(window)));
            if exit == "click" {
                let at = cx.debug_bounds("sort").unwrap().center();
                cx.simulate_click(at, gpui::Modifiers::none());
            } else {
                press(cx, exit);
            }
            assert!(gallery.read_with(cx, |g, _| !g.menu));
            assert!(cx.update(|window, _| sort.is_focused(window)));
            press(cx, "tab");
            let before = gallery.read_with(cx, |g, _| g.enabled);
            press(cx, "space");
            assert_ne!(before, gallery.read_with(cx, |g, _| g.enabled));
        }
        assert_eq!(gallery.read_with(cx, |g, _| g.order), "By year");
    }
}
