//! The frame: the title bar with its tabs (the player bar is `bar.rs`).
//! And the app's menus and keys: the menus are the system's menu bar's
//! where it has one, and otherwise opened from a button at the title bar's
//! left (`drawn.rs`), from the same definition.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    Action, App, Bounds, FontWeight, InteractiveElement, IntoElement, KeyBinding,
    KeyBindingContextPredicate, Menu, MenuItem, ParentElement, Pixels, Role as A11yRole,
    SharedString, StatefulInteractiveElement, Styled, Window, WindowControlArea, actions, div,
    prelude::FluentBuilder, px,
};
use ritornel_ui::{
    AnchorPlacement, InteractiveExt as _, OutsideDismiss, OverlayAnchor, capture_bounds, popover,
};

use crate::button::{IconVariant, icon_button};
use crate::marks::{Mark, said};
use crate::platform;
use crate::stage::Tab;
use crate::theme::{self, Status};
use crate::wall::TITLE_BAR;

actions!(
    ritornel,
    [
        Quit,
        Back,
        Forward,
        Hide,
        HideOthers,
        ShowAll,
        Minimize,
        Zoom,
        PlayNext,
        PlayLast,
        Play,
        Shuffle,
        GoToArtist,
        Find,
        LeanBack,
        ToggleUpNext
    ]
);

/// A binding that may hold `secondary-`, the system's own modifier: ⌘ on a
/// Mac, Ctrl elsewhere.
pub(crate) fn key<A: Action>(
    keys: &str,
    action: A,
    context: Option<&str>,
    cx: &App,
) -> Option<KeyBinding> {
    let context = match context {
        Some(context) => Some(Rc::new(KeyBindingContextPredicate::parse(context).ok()?)),
        None => None,
    };
    let binding = KeyBinding::load(keys, Box::new(action), context, false, None, cx);
    if binding.is_err() {
        crate::debug(format_args!("keys: {keys} is not a key"));
    }
    binding.ok()
}

/// Each of the system's keys in `keys` for `action`.
pub(crate) fn keys<A: Action + Clone>(
    keys: &'static [&'static str],
    action: A,
    context: Option<&str>,
) -> impl Iterator<Item = KeyBinding> {
    keys.iter()
        .map(move |keys| KeyBinding::new(keys, action.clone(), context))
}

pub(crate) fn menus(cx: &mut App) {
    // Quit is `main.rs`'s, which knows the server.
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    // The window in front, as Window › Minimize and Zoom say.
    cx.on_action(|_: &Minimize, cx| {
        if let Some(window) = cx.active_window() {
            let _ = window.update(cx, |_, window, _| window.minimize_window());
        }
    });
    cx.on_action(|_: &Zoom, cx| {
        if let Some(window) = cx.active_window() {
            let _ = window.update(cx, |_, window, _| window.zoom_window());
        }
    });
    // Controls › Play and Shuffle, as the player bar's buttons do, from
    // whichever window is in front.
    cx.on_action(|_: &Play, cx| {
        if let Some(player) = crate::menu::player(cx) {
            player.update(cx, |player, cx| player.toggle(cx));
        }
    });
    cx.on_action(|_: &Shuffle, cx| {
        if let Some(player) = crate::menu::player(cx) {
            player.update(cx, |player, cx| {
                if player.on() {
                    let shuffle = player.state.as_ref().is_some_and(|state| state.shuffle);
                    player.set_shuffle(!shuffle, cx);
                }
            });
        }
    });
    let system = platform::KEYS;
    let mut bindings: Vec<KeyBinding> = Vec::new();
    bindings.extend(keys(system.quit, Quit, None));
    bindings.extend(keys(system.hide, Hide, None));
    bindings.extend(keys(system.hide_others, HideOthers, None));
    bindings.extend(keys(system.back, Back, None));
    bindings.extend(keys(system.forward, Forward, None));
    bindings.extend(keys(system.minimize, Minimize, None));
    bindings.extend(key("secondary-f", Find, None, cx));
    bindings.extend(key("shift-secondary-f", LeanBack, None, cx));
    bindings.extend(key("alt-secondary-u", ToggleUpNext, None, cx));
    cx.bind_keys(bindings);
    // A menu bar's app menu has the system's own items; a menu opened from
    // the title bar has only the app's.
    let app = if platform::CHROME.menu_bar {
        Menu::new("Ritornel").items([
            MenuItem::action("Settings…", crate::settings::OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", gpui::SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Ritornel", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Ritornel", Quit),
        ])
    } else {
        Menu::new("Ritornel").items([
            MenuItem::action("Settings…", crate::settings::OpenSettings),
            MenuItem::separator(),
            MenuItem::action("Quit Ritornel", Quit),
        ])
    };
    cx.set_menus([
        app,
        // Up Next and Lean Back in the View menu.
        Menu::new("View").items([
            MenuItem::action("Up Next", ToggleUpNext),
            MenuItem::action("Lean Back", LeanBack),
            MenuItem::separator(),
            MenuItem::action("Back", Back),
            MenuItem::action("Forward", Forward),
        ]),
        Menu::new("Controls").items([
            MenuItem::action("Play", Play),
            MenuItem::action("Shuffle", Shuffle),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", Zoom),
        ]),
    ]);
}

/// Goes to a tab, as clicking it does.
pub(crate) type OnTab = std::rc::Rc<dyn Fn(Tab, &mut gpui::Window, &mut App)>;

/// The connection, as the title bar shows it at the right of the middle.
pub(crate) struct Server {
    /// The name it is shown by.
    pub name: SharedString,
    /// Whether the computer the library is on has gone: the green dot is
    /// then an amber ring.
    pub away: bool,
    /// What it says while the pointer is on it: a first line and a second,
    /// which may be empty.
    pub card: Option<(SharedString, SharedString)>,
    /// Last measured window bounds of the connection label, for anchoring its hover card.
    pub bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Told when the pointer comes onto it, or leaves.
    pub on_hover: OnHover,
}

/// The Devices tab: whether the server syncs any, and the worst of what they
/// ask for.
pub(crate) struct DevicesTab {
    pub offered: bool,
    pub badge: Option<Status>,
}

/// Told whether the pointer is on something.
pub(crate) type OnHover = Rc<dyn Fn(bool, &mut gpui::Window, &mut App)>;

/// Formats the first bound shortcut for `action` in `window` (`⌘[`, `⌥⌘U`, `Ctrl+Alt+U`, etc.).
pub(crate) fn shortcut(action: &dyn Action, window: &Window) -> Option<SharedString> {
    window
        .bindings_for_action(action)
        .into_iter()
        .next()
        .and_then(|binding| binding.keystrokes().first().map(platform::key_text))
        .map(SharedString::from)
}

/// Formats the skip-track shortcut (`⌥←`/`⌥→` on macOS, `Ctrl+Left`/`Ctrl+Right` elsewhere).
pub(crate) fn skip_shortcut(forward: bool) -> SharedString {
    let key = gpui::Keystroke {
        modifiers: platform::KEYS.skip,
        key: if forward { "right" } else { "left" }.to_owned(),
        key_char: None,
    };
    platform::key_text(&gpui::KeybindingKeystroke::from_keystroke(key)).into()
}

fn navigation_button(
    id: &'static str,
    label: &'static str,
    action: &dyn Action,
    enabled: bool,
    click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static,
    window: &Window,
) -> impl IntoElement {
    let mut button = icon_button(id, id, label)
        .variant(IconVariant::Subtle)
        .dimensions(24., 28.)
        .icon_size(16.)
        .radius(theme::radius::SM)
        .disabled(!enabled)
        .on_click(click);
    if let Some(key) = shortcut(action, window) {
        button = button.shortcut(key);
    }
    button
        .into_div()
        .mx(px(-6.))
        // The press must not start a window drag.
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

#[allow(
    clippy::too_many_arguments,
    reason = "the title bar's parts, as the shell has them"
)]
pub(crate) fn title_bar(
    can_go_back: bool,
    can_go_forward: bool,
    lit: Tab,
    // Whether the bar lies over a banner's picture, not the page's ground.
    over_picture: bool,
    // The connection, or `None` when there is none.
    server: Option<Server>,
    // What is said while there is none, and its status: working while the
    // server is looked for or prepares, failed when there is none to reach.
    unconnected: (String, Status),
    // Whether the app runs on a sandbox, which the connection then shows.
    sandboxed: bool,
    search: gpui::AnyElement,
    devices: DevicesTab,
    on_back: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static,
    on_forward: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static,
    on_tab: OnTab,
    window: &Window,
) -> impl IntoElement {
    // The lit tab wears the accent on its own tint, as a lit button of the
    // player bar does, and the ink where the accent is a grey. Over a
    // banner's picture, whose colours the accent was never worked out
    // against, it keeps the ink on `fill`.
    let (lit_ground, lit_words) = if over_picture {
        (theme::fill(), theme::ink())
    } else {
        (theme::lit(), theme::lit_words())
    };
    let DevicesTab { offered, badge } = devices;
    // Each tab keeps room for its name at the lit weight, so lighting one
    // does not nudge the others: the name at 600, unseen, sets the width.
    let tab = |tab: Tab| {
        let (label, on, go) = (tab.label(), tab == lit, on_tab.clone());
        let unavailable = tab == Tab::Devices && !offered && !on;
        let base = div()
            .id(label)
            .debug_selector(move || format!("tab-{label}"))
            .relative()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when(!unavailable, |base| {
                base.keyboard_tab(label, on, theme::focus_ring())
                    .on_click(move |_, window, cx| go(tab, window, cx))
                    .when(!on, |base| {
                        base.hover(theme::hovered_ink).active(theme::pressed)
                    })
            })
            .when(unavailable, |base| base.opacity(0.5))
            .px(px(11.))
            .py(px(5.))
            .rounded(px(8.))
            .whitespace_nowrap();
        let base = if on { base.bg(lit_ground) } else { base };
        base.text_color(theme::dim())
            .child(div().font_weight(FontWeight(600.)).invisible().child(label))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .font_weight(FontWeight(if on { 600. } else { 500. }))
                    .when(on, |label| label.text_color(lit_words))
                    .child(label),
            )
            // What its devices ask for, in its corner: a dot that needs no
            // room of its own, so it moves nothing as it comes and goes.
            .children(badge.filter(|_| tab == Tab::Devices).map(|status| {
                div()
                    .debug_selector(|| "devices-badge".into())
                    .absolute()
                    .top(px(3.))
                    .right(px(3.))
                    .child(Mark::here(status).draw(6.))
            }))
    };
    let tabs = Tab::ALL.into_iter().map(tab);
    div()
        .id("title-bar")
        .role(A11yRole::Navigation)
        .aria_label("Main navigation")
        // On Windows the area answers the system's hit test as the caption.
        .window_control_area(WindowControlArea::Drag)
        // On a Mac a press here moves the window, as a title bar's does.
        .when(platform::CHROME.app_moves_window, |bar| {
            bar.on_mouse_down(gpui::MouseButton::Left, |event, window, _| {
                if event.click_count == 2 {
                    window.titlebar_double_click();
                } else {
                    window.start_window_move();
                }
            })
        })
        .h(px(TITLE_BAR))
        .flex_none()
        .flex()
        .items_center()
        .gap(px(16.))
        .pl(px(platform::CHROME.padding.0))
        .pr(px(platform::CHROME.padding.1))
        .text_size(px(13.5))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(14.))
                // Room for the system's own window buttons.
                .when_some(platform::CHROME.system_buttons, |left, width| {
                    left.child(div().w(px(width)).h(px(14.)).mr(px(4.)))
                })
                // With no menu bar, the app's menus are a button away.
                .when(!platform::CHROME.menu_bar, |left| left.child(menu_button()))
                .child(navigation_button(
                    "back",
                    "Back",
                    &Back,
                    can_go_back,
                    on_back,
                    window,
                ))
                .child(navigation_button(
                    "forward",
                    "Forward",
                    &Forward,
                    can_go_forward,
                    on_forward,
                    window,
                ))
                .child(
                    div()
                        .id("nav-tabs")
                        .role(A11yRole::TabList)
                        .flex()
                        .gap(px(2.))
                        .children(tabs),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(6.))
                .text_size(px(12.5))
                .text_color(theme::dim())
                .whitespace_nowrap()
                .child(connection(server, unconnected, sandboxed, window)),
        )
        .child(search)
        .when(platform::CHROME.app_buttons, |bar| {
            bar.child(caption_buttons())
        })
}

/// The connection's mark: green while connected, an amber ring while the
/// hub does not answer, and otherwise what is said while there is none.
fn connection_mark(away: Option<bool>, unconnected: Status) -> Mark {
    match away {
        Some(true) => Mark::away(Status::Need),
        Some(false) => Mark::here(Status::Ok),
        None => Mark::here(unconnected),
    }
}

/// The connection's mark and name, and what hovering them says.
fn connection(
    server: Option<Server>,
    unconnected: (String, Status),
    sandboxed: bool,
    window: &Window,
) -> impl IntoElement {
    let (unconnected, status) = unconnected;
    if server.is_none() && unconnected.is_empty() {
        return div().into_any_element();
    }
    let shown = |mark, words| {
        let shown = said(mark, words).text_color(theme::dim());
        if sandboxed {
            crate::sandbox::ground(shown)
        } else {
            shown
        }
    };
    let mark = connection_mark(server.as_ref().map(|server| server.away), status);
    let Some(Server {
        name,
        card,
        bounds,
        on_hover,
        ..
    }) = server
    else {
        return shown(mark, unconnected.into()).into_any_element();
    };
    let anchor = bounds.get().map(|bounds| OverlayAnchor::Bounds {
        bounds,
        placement: AnchorPlacement::BelowEnd,
        gap: 6.,
    });
    shown(mark, name)
        .id("connection")
        .relative()
        .on_hover(move |over, window, cx| on_hover(*over, window, cx))
        .child(capture_bounds(bounds))
        .children(card.zip(anchor).map(|((first, then), anchor)| {
            // Over the page, under the name and ending where it ends.
            let card = theme::card(theme::radius::CARD)
                .id("connection-card")
                .debug_selector(|| "connection-card".into())
                .w(px(300.))
                .p(px(theme::space::LG))
                .whitespace_normal()
                .text_size(px(13.))
                .line_height(px(18.))
                .child(
                    div()
                        .font_weight(theme::text::WEIGHT_SEMIBOLD)
                        .text_color(theme::ink())
                        .child(first),
                )
                .when(!then.is_empty(), |card| {
                    card.child(div().mt(px(3.)).text_color(theme::dim()).child(then))
                });
            popover(
                "connection-card",
                anchor,
                OutsideDismiss::Passthrough,
                card,
                window,
            )
        }))
        .into_any_element()
}

/// The button that opens the app's menus where the system has no menu
/// bar, as Back is drawn; they open below it on a press, as a menu bar's do.
fn menu_button() -> impl IntoElement {
    let at = gpui::point(px(platform::CHROME.padding.0 - 6.), px(TITLE_BAR - 10.));
    icon_button("menus", "menu", "Menu")
        .variant(IconVariant::Subtle)
        .icon_size(16.)
        .radius(theme::radius::SM)
        .expanded(false)
        .on_click(move |event, window, cx| {
            if matches!(event, gpui::ClickEvent::Keyboard(_)) {
                crate::drawn::app_menus(at, window, cx);
            }
        })
        .into_div()
        .mx(px(-6.))
        .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
            // The press must not start a window drag.
            cx.stop_propagation();
            crate::drawn::app_menus(at, window, cx);
        })
}

/// Standard Windows 11 caption button width and compact title-bar height, in points.
pub(crate) const CAPTION_BUTTON_WIDTH: f32 = 46.;
pub(crate) const CAPTION_HEIGHT: f32 = 32.;

/// Windows draws no caption buttons on a window whose title bar is the
/// app's: GPUI leaves them to the app. These answer the system's hit test
/// as its own minimize, maximize and close (`WindowControlArea`), so the
/// system does the rest, Maximize's snap layouts included. The glyphs are
/// Segoe Fluent Icons', as Windows 11's own buttons have them.
fn caption_buttons() -> impl IntoElement {
    div()
        .flex()
        .ml(px(8.))
        .child(caption_button(WindowControlArea::Min, TITLE_BAR))
        .child(caption_button(WindowControlArea::Max, TITLE_BAR))
        .child(close_button(TITLE_BAR))
}

/// A single close caption button for a non-resizable, non-minimizable
/// window whose title bar is the app's (such as Settings on Windows).
pub(crate) fn close_button(height: f32) -> impl IntoElement {
    caption_button(WindowControlArea::Close, height)
}

fn caption_button(area: WindowControlArea, height: f32) -> impl IntoElement {
    let (id, label, glyph) = match area {
        WindowControlArea::Min => ("minimize", "Minimize", "\u{E921}"),
        WindowControlArea::Max => ("maximize", "Maximize", "\u{E922}"),
        _ => ("close", "Close", "\u{E8BB}"),
    };
    let close = area == WindowControlArea::Close;
    div()
        .id(id)
        .role(A11yRole::Button)
        .aria_label(label)
        .window_control_area(area)
        // GPUI answers the system's hit test with the first area under
        // the pointer, outermost first: the bar's caption, unless each
        // button hides what is behind it.
        .occlude()
        .w(px(CAPTION_BUTTON_WIDTH))
        .h(px(height))
        .flex()
        .items_center()
        .justify_center()
        .font_family("Segoe Fluent Icons")
        .text_size(px(10.))
        .text_color(theme::dim())
        .hover(move |style| {
            if close {
                style
                    .bg(gpui::rgb(0xc42b1c))
                    .text_color(gpui::rgb(0xffffff))
            } else {
                theme::hovered_ink(theme::hovered(style))
            }
        })
        .active(theme::pressed)
        .child(glyph)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_connection_s_mark_follows_the_server_and_what_is_said_without_one() {
        assert_eq!(
            connection_mark(Some(false), Status::Fail),
            Mark::here(Status::Ok)
        );
        assert_eq!(
            connection_mark(Some(true), Status::Ok),
            Mark::away(Status::Need)
        );
        assert_eq!(
            connection_mark(None, Status::Working),
            Mark::here(Status::Working)
        );
        assert_eq!(
            connection_mark(None, Status::Fail),
            Mark::here(Status::Fail)
        );
    }

    struct Bar {
        offered: bool,
        badge: Option<Status>,
        lit: Tab,
    }

    impl gpui::Render for Bar {
        fn render(
            &mut self,
            window: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            title_bar(
                false,
                false,
                self.lit,
                false,
                None,
                ("Connecting…".to_owned(), Status::Working),
                false,
                div().into_any_element(),
                DevicesTab {
                    offered: self.offered,
                    badge: self.badge,
                },
                |_, _, _| {},
                |_, _, _| {},
                Rc::new(|_, _, _| {}),
                window,
            )
        }
    }

    #[gpui::test]
    fn the_devices_tab_is_there_where_devices_are_synced_and_wears_what_they_ask_for(
        cx: &mut gpui::TestAppContext,
    ) {
        let (bar, cx) = cx.add_window_view(|_, _| Bar {
            offered: true,
            badge: None,
            lit: Tab::Library,
        });
        let mut drawn = |offered, badge, lit| {
            bar.update(cx, |bar, cx| {
                (bar.offered, bar.badge, bar.lit) = (offered, badge, lit);
                cx.notify();
            });
            assert!(cx.refresh().is_ok());
            (
                cx.debug_bounds("tab-Devices"),
                cx.debug_bounds("devices-badge").is_some(),
            )
        };
        let (plain, badged) = drawn(true, None, Tab::Library);
        assert!(plain.is_some() && !badged);
        for status in [Status::Need, Status::Fail] {
            // It takes no room, so the tab does not move as it comes.
            assert_eq!(drawn(true, Some(status), Tab::Library), (plain, true));
        }
        // Unavailable Devices keeps its slot dimmed without shifting the tabs,
        // and clears any badge.
        assert_eq!(drawn(false, None, Tab::Library), (plain, false));
        // The page open keeps its tab.
        assert!(drawn(false, None, Tab::Devices).0.is_some());
    }
}
