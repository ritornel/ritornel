//! The Settings window ("Queue, context menus, and Settings" in
//! docs/internals/desktop.md): Ritornel › Settings… (⌘,) opens it, a second
//! window on the app's one connection. There is only ever one; opening it
//! again brings it forward, and ⌘W closes it for good.
//!
//! It has its title, a toolbar of sections, and the section chosen, as a
//! Mac settings window has them. It is 640 points wide and as tall as its
//! section, keeping its top where it is as the section changes; it opens on
//! the section it was last left on, once what the section reads is in, or
//! after a moment without it, so that it does not open at one height and
//! move to another.

mod about;
mod appearance;
mod controls;
mod lastfm;
mod library;
mod lookups;
mod model;
#[cfg(test)]
pub(crate) use model::{Busy, Zones, new as new_model};
pub(crate) mod words;

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Bounds, ClickEvent, Context, Entity, FocusHandle, FontWeight, Global,
    InteractiveElement, IntoElement, ParentElement, Render, StatefulInteractiveElement, Styled,
    Subscription, Task, TitlebarOptions, Window, WindowBounds, WindowControlArea, WindowHandle,
    WindowOptions, actions, canvas, div, prelude::FluentBuilder, px, size,
};
use jiff::tz::TimeZone;
use ritornel_ui::InteractiveExt as _;

use crate::link::{Link, State};
use crate::{platform, remember, theme};
use model::Model;
use words::{Clock, Style};

actions!(ritornel, [OpenSettings, CloseSettings]);

/// The window's width, in points. Its height follows the section shown.
const WIDTH: f32 = 640.;

/// Its height before it has been fitted to the section.
const FIRST_HEIGHT: f32 = 460.;

/// The points of a display's height that a section is never given: the
/// window's header, and the system's menu bar and Dock or taskbar.
const AROUND_SECTION: f32 = 200.;

/// How long the window waits for what its section reads before it is
/// fitted, and shown, at the height it has.
const SHOW_WITHIN: Duration = Duration::from_millis(1000);

/// A section of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    Library,
    Lookups,
    Appearance,
    Lastfm,
    About,
}

impl Section {
    pub(crate) const ALL: [Self; 5] = [
        Self::Library,
        Self::Lookups,
        Self::Appearance,
        Self::Lastfm,
        Self::About,
    ];

    /// Its name, as remembered and as a script names it.
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Library => "library",
            Self::Lookups => "lookups",
            Self::Appearance => "appearance",
            Self::Lastfm => "lastfm",
            Self::About => "about",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Library => "Library",
            Self::Lookups => "Lookups",
            Self::Appearance => "Appearance",
            Self::Lastfm => "Last.fm",
            Self::About => "About",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Library => "icons/settings/library.svg",
            Self::Lookups => "icons/settings/lookups.svg",
            Self::Appearance => "icons/settings/appearance.svg",
            Self::Lastfm => "icons/settings/lastfm.svg",
            Self::About => "icons/settings/about.svg",
        }
    }

    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|section| section.id() == name)
    }
}

/// A click that does `then` to the model.
fn act(
    model: &Entity<Model>,
    then: impl Fn(&mut Model, &mut Window, &mut Context<Model>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let model = model.clone();
    move |_, window, cx| model.update(cx, |model, cx| then(model, window, cx))
}

/// What opening Settings needs, for the app's life: the connection, and
/// the window while it is open.
struct Opener {
    link: Entity<Link>,
    /// Whether a script runs the app: then nothing takes the keyboard or
    /// opens outside it.
    quiet: bool,
    window: Option<WindowHandle<Settings>>,
    /// The section to open on, while the window waits to open.
    opening: Option<Section>,
}

impl Global for Opener {}

/// Sets up Ritornel › Settings… and its key, on the app's connection.
pub(crate) fn install(link: Entity<Link>, quiet: bool, cx: &mut App) {
    cx.set_global(Opener {
        link,
        quiet,
        window: None,
        opening: None,
    });
    cx.on_action(|_: &OpenSettings, cx| open(None, cx));
    let bindings = [
        crate::frame::key("secondary-,", OpenSettings, None, cx),
        crate::frame::key("secondary-w", CloseSettings, Some("Settings"), cx),
    ];
    cx.bind_keys(bindings.into_iter().flatten());
}

/// Opens the Settings window, on `section` or the one it was last left on,
/// or brings it forward if it is open. A new window waits for what its
/// section reads, a second at most, so that its first frame is drawn at
/// the height it keeps: a window not yet on screen is drawn only once.
pub(crate) fn open(section: Option<Section>, cx: &mut App) {
    let Some(opener) = cx.try_global::<Opener>() else {
        return;
    };
    if opener.link.read(cx).quitting.get() {
        return;
    }
    let (link, quiet, window, waiting) = (
        opener.link.clone(),
        opener.quiet,
        opener.window,
        opener.opening.is_some(),
    );
    if let Some(open) = window
        && open
            .update(cx, |settings, window, cx| {
                if let Some(section) = section {
                    settings.go(section, cx);
                }
                if quiet {
                    platform::bring_forward_quietly(window);
                } else {
                    window.activate_window();
                }
            })
            .is_ok()
    {
        return;
    }
    let section = section
        .or_else(|| Section::named(&remember::load().settings_section))
        .unwrap_or(Section::Library);
    cx.global_mut::<Opener>().opening = Some(section);
    if waiting {
        return;
    }
    let model = model::new(link, quiet, cx);
    model.update(cx, |model, cx| {
        model.show_lookups(section == Section::Lookups, cx)
    });
    cx.spawn(async move |cx| {
        let asked = Instant::now();
        while asked.elapsed() < SHOW_WITHIN && !cx.update(|cx| model.read(cx).ready(cx)) {
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
        }
        cx.update(|cx| open_window(model, quiet, cx));
    })
    .detach();
}

fn open_window(model: Entity<Model>, quiet: bool, cx: &mut App) {
    let Some(section) = cx.global_mut::<Opener>().opening.take() else {
        return;
    };
    // An open asked for before Quit, still waiting, opens nothing.
    if cx.global::<Opener>().link.read(cx).quitting.get() {
        return;
    }
    // In a test, on its display no one sees, as the main window is.
    #[cfg(not(any(test, feature = "dev-tools")))]
    let display = None;
    #[cfg(any(test, feature = "dev-tools"))]
    let display = cx
        .try_global::<crate::TestDisplay>()
        .and_then(|test| test.0);
    let bounds = Bounds::centered(display, size(px(WIDTH), px(FIRST_HEIGHT)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: display,
        titlebar: Some(TitlebarOptions {
            title: Some(crate::sandbox::title(section.title(), cx)),
            appears_transparent: true,
            traffic_light_position: None,
        }),
        // Shown once it is fitted to its section, where the system can.
        show: !platform::FITTING_SHOWS,
        focus: !quiet,
        is_resizable: false,
        is_minimizable: false,
        ..crate::full_rate()
    };
    let opened = cx.open_window(options, |window, cx| {
        cx.new(|cx| Settings::new(model, section, quiet, window, cx))
    });
    cx.global_mut::<Opener>().window = opened.ok();
}

/// The Settings window open now, if one is.
#[cfg(feature = "dev-tools")]
pub(crate) fn window(cx: &App) -> Option<WindowHandle<Settings>> {
    cx.try_global::<Opener>()?.window
}

pub(crate) struct Settings {
    model: Entity<Model>,
    section: Section,
    focus: FocusHandle,
    tab_focus: [FocusHandle; 5],
    zones_focus: FocusHandle,
    zone: TimeZone,
    style: Style,
    quiet: bool,
    /// The height of what the window holds, as last laid out.
    measured: Rc<Cell<f32>>,
    /// The height last asked of the window.
    fitted: Rc<Cell<f32>>,
    title: &'static str,
    _ticking: Task<()>,
    _model: Subscription,
    _appearance: Subscription,
    _active: Subscription,
    _looks: Subscription,
}

impl Settings {
    fn new(
        model: Entity<Model>,
        section: Section,
        quiet: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        model.update(cx, |model, cx| {
            model.show_lookups(section == Section::Lookups, cx)
        });
        let followed = cx.observe(&model, |_, _, cx| cx.notify());
        let appearance = cx.observe_window_appearance(window, |_, window, _| {
            theme::follow(window.appearance());
            window.refresh();
        });
        let active = cx.observe_window_activation(window, |_, _, cx| cx.notify());
        // A look chosen here, from a menu that answers later, shows at once.
        let looks = cx.observe_global::<crate::remember::Looks>(|_, cx| cx.notify());
        if let Ok(held) = std::env::var("RITORNEL_GPUI_APPEARANCE") {
            platform::hold_appearance(window, held == "dark");
        }
        // What the server does on its own shows in the Library section: a
        // disk that goes away, a folder polled, a rescan. Times are said
        // again as they pass.
        let ticking = cx.spawn(async move |settings, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(15))
                    .await;
                let alive = settings.update(cx, |settings, cx| {
                    if settings.section == Section::Library {
                        settings.model.update(cx, |model, cx| model.read_status(cx));
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        let focus = cx.focus_handle();
        if !quiet {
            window.focus(&focus, cx);
        }
        ritornel_ui::restore_focus_on_loss(window, cx);
        let tab_focus = std::array::from_fn(|_| cx.focus_handle().tab_stop(true));
        let style = Style::of_locale(&platform::locale().unwrap_or_else(|| "en-US".to_owned()));
        Self {
            model,
            section,
            focus,
            tab_focus,
            zones_focus: cx.focus_handle(),
            zone: TimeZone::system(),
            style,
            quiet,
            measured: Rc::default(),
            fitted: Rc::default(),
            title: "",
            _ticking: ticking,
            _model: followed,
            _appearance: appearance,
            _active: active,
            _looks: looks,
        }
    }

    /// Shows a section, and remembers it.
    pub(crate) fn go(&mut self, to: Section, cx: &mut Context<Self>) {
        if self.section != to {
            // Reset the zones list state whenever the section is revisited.
            self.model.update(cx, |model, cx| {
                model.show_lookups(to == Section::Lookups, cx);
                model.chosen = None;
                model.adding = None;
            });
        }
        // What the server says of the library and the record is read
        // again on the way in, not only on the timer: a sign out in the
        // Last.fm section changes it.
        if to == Section::Library && self.section != to {
            self.model.update(cx, |model, cx| model.read_status(cx));
        }
        self.section = to;
        let mut remembered = remember::load();
        remembered.settings_section = to.id().to_owned();
        remember::save(&remembered);
        cx.notify();
    }

    /// Opens the form for a zone, as its + does, for a script.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn start_adding(&mut self, cx: &mut Context<Self>) {
        let clock = self.clock();
        self.model
            .update(cx, |model, cx| model.start_adding(&clock, cx));
    }

    /// The model, for a script.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn model(&self) -> &Entity<Model> {
        &self.model
    }

    fn clock(&self) -> Clock {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| i64::try_from(since.as_millis()).unwrap_or(0));
        Clock {
            now,
            zone: self.zone.clone(),
            style: self.style,
        }
    }

    /// The arrows move between sections, as a toolbar's tabs do.
    fn arrows(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keys = &event.keystroke;
        if keys.modifiers.modified() {
            return;
        }
        let at = Section::ALL
            .iter()
            .position(|s| *s == self.section)
            .unwrap_or(0);
        let next = match keys.key.as_str() {
            "right" => Some(at + 1),
            "left" => at.checked_sub(1),
            _ => None,
        };
        if let Some(idx) = next
            && let Some(&section) = Section::ALL.get(idx)
        {
            let on_tab = self.tab_focus.iter().any(|h| h.is_focused(window));
            self.go(section, cx);
            if on_tab && let Some(tab) = self.tab_focus.get(idx) {
                window.focus(tab, cx);
            }
            cx.stop_propagation();
        }
    }

    fn section(&self, window: &Window, cx: &App) -> gpui::AnyElement {
        let model = self.model.read(cx);
        let active = window.is_window_active();
        if self.section == Section::Appearance {
            return appearance::render(active, cx).into_any_element();
        }
        let link = model.link(cx);
        match &link.state {
            State::Connected(_) => {}
            state => {
                let said = if link.preparing.is_some() {
                    "Ritornel is updating your library. Settings come back when it is done."
                } else if matches!(state, State::Looking) {
                    "Looking for the server…"
                } else {
                    "Ritornel cannot reach its server. Settings come back when it does."
                };
                return div()
                    .my(px(12.))
                    .mx(px(2.))
                    .text_color(theme::dim())
                    .child(said)
                    .into_any_element();
            }
        }
        let clock = self.clock();
        match self.section {
            Section::Library => {
                library::render(model, &self.model, &clock, active, cx).into_any_element()
            }
            Section::Lookups => {
                lookups::render(model, &self.model, &clock, window, cx).into_any_element()
            }
            Section::Lastfm => {
                lastfm::render(model, &self.model, &clock, &self.zones_focus, window, cx)
                    .into_any_element()
            }
            Section::About | Section::Appearance => about::render(model, cx).into_any_element(),
        }
    }
}

impl Render for Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = self.section.title();
        if self.title != title {
            // Named after the section shown, for the Window menu.
            window.set_window_title(&crate::sandbox::title(title, cx));
            self.title = title;
        }
        let (measured, fitted, quiet) = (
            Rc::clone(&self.measured),
            Rc::clone(&self.fitted),
            self.quiet,
        );
        // What the window holds, measured as it is laid out, and the
        // window fitted to it.
        let measure = canvas(
            move |bounds, _, _| measured.set(f32::from(bounds.size.height)),
            {
                let measured = Rc::clone(&self.measured);
                move |_, (), window, _| {
                    let height = measured.get().ceil();
                    crate::debug(format_args!("settings: drawn, {height} points tall"));
                    if (height - fitted.get()).abs() >= 0.5 && height >= 120. {
                        fitted.set(height);
                        platform::fit_window(window, height, quiet);
                    }
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        let settings = cx.entity().clone();
        let header = header(
            self.section,
            platform::CHROME.app_buttons,
            &self.tab_focus,
            Rc::new(move |section, _, cx| {
                settings.update(cx, |settings, cx| settings.go(section, cx));
            }),
        );
        // A section taller than the display has room for scrolls.
        let display = window.display(cx).map(|display| display.bounds().size);
        let section = ritornel_ui::tab_group(
            2,
            div()
                .id("settings-content")
                .role(gpui::Role::Main)
                .when_some(display, |content, display| {
                    content
                        .max_h(display.height - px(AROUND_SECTION))
                        .overflow_y_scroll()
                })
                .pt(px(20.))
                .px(px(24.))
                .pb(px(24.))
                .child(self.section(window, cx)),
        );
        div()
            .id("settings")
            .key_context("Settings")
            .track_focus(&self.focus)
            .capture_any_mouse_down(cx.listener(|s, event: &gpui::MouseDownEvent, w, cx| {
                if event.button != gpui::MouseButton::Left {
                    return;
                }
                let keep = |f| f == s.focus || f == s.zones_focus;
                if w.focused(cx).is_some_and(|f| !keep(f)) && crate::drawn::layer(w, cx).is_none() {
                    w.focus(&s.focus, cx);
                }
            }))
            .on_action(|_: &CloseSettings, window, _| window.remove_window())
            .on_key_down(cx.listener(|settings, event, window, cx| {
                if ritornel_ui::handle_tab_navigation(event, None, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                settings.arrows(event, window, cx);
            }))
            .size_full()
            .bg(theme::bg())
            .font_family(crate::platform::UI_FONT)
            .text_size(px(13.))
            .line_height(px(controls::LINE))
            .text_color(theme::ink())
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .child(header)
                    .child(section)
                    .child(measure),
            )
            .children(crate::sandbox::line(cx))
            .children(crate::drawn::layer(window, cx))
    }
}

/// The title row's height where the system draws its own window buttons.
const TITLE_HEIGHT: f32 = 28.;

type OnSection = Rc<dyn Fn(Section, &mut Window, &mut App)>;

/// The window's header: title, section toolbar, and on systems where the
/// app draws its own caption buttons, a close button flush in the top-right
/// corner (Settings is neither resizable nor minimizable).
fn header(
    current: Section,
    app_buttons: bool,
    tabs: &[FocusHandle; 5],
    on_select: OnSection,
) -> impl IntoElement {
    let title_height = if app_buttons {
        crate::frame::CAPTION_HEIGHT
    } else {
        TITLE_HEIGHT
    };
    div()
        .id("header")
        .relative()
        .px(px(12.))
        .border_b_1()
        .border_color(theme::line())
        // On Windows the area answers the system's hit test as the caption.
        .window_control_area(WindowControlArea::Drag)
        // Elsewhere a press here moves the window, as a title bar's does.
        .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
            window.start_window_move();
        })
        .child(
            div()
                .h(px(title_height))
                .font_weight(FontWeight(600.))
                .line_height(px(title_height))
                .text_center()
                .debug_selector(|| "settings-title".into())
                .child(current.title()),
        )
        .child(toolbar(current, tabs, on_select))
        .when(app_buttons, |header| {
            header.child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .debug_selector(|| "settings-close".into())
                    .child(crate::frame::close_button(title_height)),
            )
        })
}

fn toolbar(current: Section, tabs: &[FocusHandle; 5], on_select: OnSection) -> impl IntoElement {
    let tabs = Section::ALL.into_iter().zip(tabs).map(|(section, focus)| {
        let on = section == current;
        let group = format!("tab-{}", section.id());
        let go = Rc::clone(&on_select);
        div()
            .id(section.id())
            .track_focus(focus)
            .keyboard_tab(section.title(), on, theme::focus_ring())
            .group(group.clone())
            .debug_selector(move || format!("settings-tab-{}", section.id()))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(2.))
            .min_w(px(64.))
            .pt(px(5.))
            .px(px(8.))
            .pb(px(4.))
            .rounded(px(6.))
            .text_size(px(11.))
            .line_height(px(controls::SMALL_LINE))
            .text_color(theme::dim())
            .when(on, |tab| tab.bg(theme::fill()))
            .when(!on, |tab| {
                tab.hover(theme::hovered_ink).active(theme::pressed)
            })
            // The press must not start a window drag.
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_: &ClickEvent, window, cx| go(section, window, cx))
            .child(
                gpui::svg()
                    .path(section.icon())
                    .size(px(22.))
                    .flex_none()
                    .text_color(if on { theme::acc() } else { theme::dim() })
                    .when(!on, |icon| icon.group_hover(group, theme::hovered_ink)),
            )
            .child(
                div()
                    .when(on, |label| label.text_color(theme::ink()))
                    .child(section.title()),
            )
    });
    ritornel_ui::tab_group(
        1,
        div()
            .id("settings-tabs")
            .role(gpui::Role::TabList)
            .aria_label("Settings sections")
            .flex()
            .justify_center()
            .gap(px(4.))
            .pt(px(2.))
            .pb(px(7.))
            .children(tabs),
    )
}

#[cfg(test)]
mod tests {
    use gpui::VisualContext;

    use super::*;

    struct HeaderHost {
        section: Section,
        app_buttons: bool,
        tab_focus: [FocusHandle; 5],
    }

    impl Render for HeaderHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let host = cx.entity().clone();
            div().w(px(WIDTH)).child(header(
                self.section,
                self.app_buttons,
                &self.tab_focus,
                Rc::new(move |section, _, cx| {
                    host.update(cx, |host, cx| {
                        host.section = section;
                        cx.notify();
                    });
                }),
            ))
        }
    }

    #[gpui::test]
    fn app_buttons_lays_out_close_button_flush_top_right_and_switches_tabs(
        cx: &mut gpui::TestAppContext,
    ) {
        let (host, cx) = cx.add_window_view(|_, cx| HeaderHost {
            section: Section::Library,
            app_buttons: true,
            tab_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(WIDTH), px(FIRST_HEIGHT)));
        assert!(cx.refresh().is_ok());

        assert_eq!(
            cx.debug_bounds("settings-close").map(|bounds| (
                bounds.origin.y,
                bounds.right(),
                bounds.size
            )),
            Some((
                px(0.),
                px(WIDTH),
                size(
                    px(crate::frame::CAPTION_BUTTON_WIDTH),
                    px(crate::frame::CAPTION_HEIGHT),
                ),
            )),
        );
        assert_eq!(
            cx.debug_bounds("settings-title")
                .map(|bounds| bounds.size.height),
            Some(px(crate::frame::CAPTION_HEIGHT)),
        );

        let appearance = cx.debug_bounds("settings-tab-appearance");
        assert!(appearance.is_some(), "Appearance tab should render");
        if let Some(appearance) = appearance {
            cx.simulate_click(appearance.center(), gpui::Modifiers::none());
        }
        assert_eq!(
            host.read_with(cx, |host, _| host.section),
            Section::Appearance
        );
    }

    /// The Settings machinery on an unlinked link, with Quit installed.
    fn quittable(cx: &mut gpui::TestAppContext) -> Entity<Link> {
        cx.executor().allow_parking();
        let link = cx.update(crate::link::unlinked);
        cx.update(|cx| {
            install(link.clone(), true, cx);
            let quitting = link.read(cx).quitting.clone();
            crate::install_quit(link.read(cx).stop_started(), quitting, cx);
        });
        link
    }

    fn quit(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.dispatch_action(&crate::frame::Quit));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn quit_closes_settings(cx: &mut gpui::TestAppContext) {
        let link = quittable(cx);
        cx.update(|cx| {
            cx.global_mut::<Opener>().opening = Some(Section::Library);
            open_window(new_model(link, true, cx), true, cx);
        });
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        quit(cx);
        assert!(cx.update(|cx| cx.windows().is_empty()));
    }

    #[gpui::test]
    fn quitting_opens_no_settings(cx: &mut gpui::TestAppContext) {
        let link = quittable(cx);
        // An open waits for its section's reading when Quit comes.
        cx.update(|cx| cx.global_mut::<Opener>().opening = Some(Section::Appearance));
        quit(cx);
        cx.update(|cx| {
            open_window(new_model(link, true, cx), true, cx);
            open(Some(Section::Library), cx);
        });
        cx.run_until_parked();
        assert!(cx.update(|cx| cx.windows().is_empty()));
        assert!(cx.update(|cx| cx.global::<Opener>().opening.is_none()));
    }

    #[gpui::test]
    fn without_app_buttons_draws_no_close_button(cx: &mut gpui::TestAppContext) {
        let (_host, cx) = cx.add_window_view(|_, cx| HeaderHost {
            section: Section::Library,
            app_buttons: false,
            tab_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(WIDTH), px(FIRST_HEIGHT)));
        assert!(cx.refresh().is_ok());

        assert!(cx.debug_bounds("settings-close").is_none());
        assert_eq!(
            cx.debug_bounds("settings-title")
                .map(|bounds| bounds.size.height),
            Some(px(TITLE_HEIGHT)),
        );
    }

    #[gpui::test]
    fn settings_tab_navigation_preserves_section_arrows_and_activates_switches(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{KeyDownEvent, KeyUpEvent, Keystroke, PlatformInput};

        let link = cx.update(crate::link::unlinked);
        let model = cx.update(|cx| new_model(link, true, cx));
        let (settings, cx) = cx.add_window_view(|window, cx| {
            let mut s = Settings::new(model.clone(), Section::Appearance, false, window, cx);
            s.section = Section::Appearance;
            s
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(WIDTH), px(FIRST_HEIGHT)));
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

        // Left/Right section switching still works from Settings root.
        assert_eq!(
            settings.read_with(cx, |s, _| s.section),
            Section::Appearance
        );
        press(cx, "right");
        assert_eq!(settings.read_with(cx, |s, _| s.section), Section::Lastfm);
        press(cx, "left");
        assert_eq!(
            settings.read_with(cx, |s, _| s.section),
            Section::Appearance
        );

        // Tab traverses the 5 section tabs and reaches the Letters switch row
        // on Tab #6 with zero ghost stops, where Space toggles Letters.
        let before = cx.update(|_, cx| crate::remember::looks(cx).letters);
        for _ in 0..6 {
            press(cx, "tab");
        }
        press(cx, "space");
        assert_ne!(
            cx.update(|_, cx| crate::remember::looks(cx).letters),
            before,
            "Tab #6 + Space must land directly on the Letters switch in Settings",
        );
        // B2: Pressing Right while the Letters switch has focus unmounts that
        // switch, and on_focus_lost restores Settings focus so Left still works.
        press(cx, "right");
        assert_eq!(settings.read_with(cx, |s, _| s.section), Section::Lastfm);
        press(cx, "left");
        assert_eq!(
            settings.read_with(cx, |s, _| s.section),
            Section::Appearance,
            "keyboard must stay alive after a focused Settings switch unmounts",
        );

        // Arrow keys while focused on a toolbar tab move focus to the new tab.
        press(cx, "tab");
        assert!(cx.update(|window, cx| settings.read(cx).tab_focus[0].is_focused(window)));
        press(cx, "right");
        assert_eq!(settings.read_with(cx, |s, _| s.section), Section::Lastfm);
        assert!(
            cx.update(|window, cx| settings.read(cx).tab_focus[3].is_focused(window)),
            "Right on focused toolbar tab must move focus to the next tab",
        );

        // Right-clicking on a focused child control (such as a toolbar tab or
        // an input field) must not drop its focus back to Settings root;
        // left-clicking on the Settings background still does.
        let tab_at = cx
            .debug_bounds("settings-tab-lastfm")
            .map(|b| b.center())
            .unwrap_or_else(|| unreachable!("settings-tab-lastfm bounds missing"));
        cx.simulate_mouse_down(tab_at, gpui::MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(tab_at, gpui::MouseButton::Right, gpui::Modifiers::none());
        assert!(cx.refresh().is_ok());
        assert!(
            cx.update(|window, cx| settings.read(cx).tab_focus[3].is_focused(window)),
            "right-click in Settings must not steal focus back to Settings root",
        );
        cx.simulate_mouse_down(
            gpui::point(px(20.), px(200.)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            gpui::point(px(20.), px(200.)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        assert!(cx.refresh().is_ok());
        assert!(
            cx.update(|window, cx| settings.read(cx).focus.is_focused(window)),
            "left-click on Settings background returns focus to Settings root",
        );
    }
}
