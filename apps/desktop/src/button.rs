//! The app's buttons, by what each is for ("Buttons" in
//! docs/internals/desktop.md): a capsule 36 points tall, its label at 14
//! points and 600, or a compact one, 28 and 13. Play's ink is kept for
//! starting music and nothing else, so what a page is for wears the accent
//! instead, and a button is never drawn in a status's colour but to take
//! something away.
//!
//! An icon alone is an `icon_button`. The Settings window's push buttons are
//! AppKit's (`settings/controls.rs`), and the banner's Play and Shuffle are
//! drawn over its picture (`banner.rs`).

use gpui::{
    App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, Rgba, Role as A11yRole, SharedString, StatefulInteractiveElement, Styled, Window,
    div, prelude::FluentBuilder, px,
};
use ritornel_ui::InteractiveExt as _;

use crate::icons::icon;
use crate::marks::Mark;
use crate::theme::{self, Status};

/// What a button is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// Starts music on a record, an artist or a playlist: the ink.
    #[allow(dead_code, reason = "the banner draws its own over its picture")]
    Play,
    /// What the page is for, at most one in view: the accent.
    Primary,
    /// Anything else, as Not now, Stop or Cancel: a neutral ground.
    Secondary,
    /// More of the same thing, at a row's end or in a sentence: the
    /// accent's words alone.
    Quiet,
    /// Takes something away: red words, edged in red, with a little red
    /// under the pointer.
    Destructive,
}

/// How a button of a role is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Look {
    ground: Option<Rgba>,
    words: Rgba,
    edge: Option<Rgba>,
    /// Its working arc's colour: a status's own, but on a solid ground,
    /// where that would not show, its words'.
    arc: Rgba,
}

fn look(role: Role) -> Look {
    let solid = |ground, words| Look {
        ground: Some(ground),
        words,
        edge: None,
        arc: words,
    };
    match role {
        Role::Play => solid(theme::ink(), theme::bg()),
        Role::Primary => solid(theme::acc(), theme::on_accent()),
        Role::Secondary => Look {
            ground: Some(theme::fill()),
            words: theme::ink(),
            edge: None,
            arc: theme::working(),
        },
        Role::Quiet => Look {
            ground: None,
            words: theme::acc(),
            edge: None,
            arc: theme::working(),
        },
        // No neutral ground: on a raised surface in the dark, the red words
        // would fall under 4.5:1 on one.
        Role::Destructive => Look {
            ground: None,
            words: theme::fail_text(),
            edge: Some(theme::fail()),
            arc: theme::working(),
        },
    }
}

/// What a button does when it is clicked.
type OnClick = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// How big a button's icon is, and its working arc, in points.
const GLYPH: f32 = 14.;

/// A button for `role`, saying `label`.
#[derive(IntoElement)]
pub(crate) struct Button {
    id: ElementId,
    label: SharedString,
    role: Role,
    icon: Option<&'static str>,
    busy: bool,
    disabled: bool,
    compact: bool,
    on_click: Option<OnClick>,
}

impl Button {
    pub(crate) fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        role: Role,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            role,
            icon: None,
            busy: false,
            disabled: false,
            compact: false,
            on_click: None,
        }
    }

    /// The icon before its label, by name (`icons.rs`).
    pub(crate) fn icon(mut self, name: &'static str) -> Self {
        self.icon = Some(name);
        self
    }

    /// Whether what it does is being done: it shows the working arc, in its
    /// icon's place or else its label's, at the width it has at rest, and
    /// cannot be clicked.
    pub(crate) fn busy(mut self, busy: bool) -> Self {
        self.busy = busy;
        self
    }

    /// Whether it cannot be used now.
    pub(crate) fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Smaller, for a button in a row or a box.
    pub(crate) fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub(crate) fn on_click(
        mut self,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(on_click));
        self
    }
}

impl RenderOnce for Button {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self { id, role, busy, .. } = self;
        let Look {
            ground,
            words,
            edge,
            arc,
        } = look(role);
        let (height, pad, text) = if self.compact {
            (28., 12., 13.)
        } else {
            (36., 18., 14.)
        };
        let selector = id.to_string();
        let part = |part: &'static str| {
            let selector = selector.clone();
            move || format!("{selector}-{part}")
        };
        let working = || {
            div()
                .debug_selector(part("arc"))
                .flex_none()
                .child(Mark::here(Status::Working).draw_in(GLYPH, arc))
        };
        let glyph = self.icon.map(|name| {
            if busy {
                working()
            } else {
                div()
                    .debug_selector(part("icon"))
                    .flex_none()
                    .child(icon(name, GLYPH, words))
            }
        });
        // With no icon to stand in for, the arc takes the label's place, and
        // the label, unseen, keeps its width.
        let over = (busy && glyph.is_none()).then(|| {
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(working())
        });
        div()
            .id(id)
            .debug_selector(|| selector.clone())
            .relative()
            .h(px(height))
            .px(px(pad))
            .rounded_full()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(7.))
            .whitespace_nowrap()
            .text_size(px(text))
            .font_weight(FontWeight(600.))
            .text_color(words)
            .when_some(ground, |button, ground| button.bg(ground))
            .when_some(edge, |button, edge| button.border_1().border_color(edge))
            .when(self.disabled, |button| button.opacity(theme::DISABLED))
            .role(A11yRole::Button)
            .aria_label(self.label.clone())
            .when(!busy && !self.disabled, |button| {
                let ring = if role == Role::Primary {
                    theme::on_accent()
                } else {
                    theme::focus_ring()
                };
                button
                    .keyboard_focus(ring)
                    .hover(move |style| match role {
                        Role::Play => theme::hovered_solid(style),
                        // Darker in the light and lighter in the dark, away
                        // from its words, rather than fading toward the page.
                        Role::Primary => style.bg(theme::primary_hover()),
                        Role::Secondary => theme::hovered_on_fill(style),
                        Role::Quiet => theme::hovered(style),
                        Role::Destructive => style.bg(theme::fail_hover()),
                    })
                    .active(theme::pressed)
                    .when_some(self.on_click, |button, on_click| button.on_click(on_click))
            })
            .children(glyph)
            .child(
                div()
                    .when(over.is_some(), |label| label.invisible())
                    .child(self.label),
            )
            .children(over)
    }
}

/// A button that is an icon alone, by name (`icons.rs`): its icon turns to
/// the ink under the pointer, and to the accent on its tint while lit.
pub(crate) fn icon_button(id: impl Into<ElementId>, name: &'static str) -> IconButton {
    IconButton {
        id: id.into(),
        name,
        aria_label: None,
        size: 28.,
        lit: false,
        enabled: true,
        on_click: None,
    }
}

#[derive(IntoElement)]
pub(crate) struct IconButton {
    id: ElementId,
    name: &'static str,
    aria_label: Option<SharedString>,
    size: f32,
    lit: bool,
    enabled: bool,
    on_click: Option<OnClick>,
}

impl IconButton {
    /// Accessible label announced for this icon button.
    pub(crate) fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.aria_label = Some(label.into());
        self
    }

    /// How big it is, in points square: 28 unless said. Its icon is half that.
    pub(crate) fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    /// Whether what it turns on is on.
    #[allow(dead_code, reason = "the player bar's own are drawn in `bar.rs`")]
    pub(crate) fn lit(mut self, lit: bool) -> Self {
        self.lit = lit;
        self
    }

    /// Whether it can be used now.
    pub(crate) fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub(crate) fn on_click(
        mut self,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(on_click));
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        // A name is the nearest element's that has it, so every icon button
        // can have the same.
        const GROUP: &str = "icon-button";
        let selector = self.id.to_string();
        let label = self.aria_label.unwrap_or_else(|| self.name.into());
        let color = if self.lit { theme::acc() } else { theme::dim() };
        div()
            .id(self.id)
            .debug_selector(|| selector)
            .group(GROUP)
            .size(px(self.size))
            .flex_none()
            .rounded(px(8.))
            .flex()
            .items_center()
            .justify_center()
            .role(A11yRole::Button)
            .aria_label(label)
            .when(self.lit, |button| button.bg(theme::lit()))
            .when(!self.enabled, |button| button.opacity(theme::DISABLED))
            .when(self.enabled, |button| {
                button
                    .keyboard_focus(theme::focus_ring())
                    .active(theme::pressed)
                    .when_some(self.on_click, |button, on_click| button.on_click(on_click))
            })
            .child(
                icon(self.name, (self.size / 2.).round(), color).when(self.enabled, |icon| {
                    icon.group_hover(GROUP, theme::hovered_ink)
                }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_and_primary_are_told_apart_and_only_taking_away_is_red() {
        let looks = [
            Role::Play,
            Role::Primary,
            Role::Secondary,
            Role::Quiet,
            Role::Destructive,
        ]
        .map(look);
        let [play, primary, secondary, quiet, destructive] = looks;
        assert_ne!(play.ground, primary.ground);
        assert_eq!(primary.ground, Some(theme::acc()));
        assert_eq!(secondary.ground, Some(theme::fill()));
        assert_eq!((quiet.ground, destructive.ground), (None, None));
        assert_eq!(destructive.words, theme::fail_text());
        for look in [play, primary, secondary, quiet] {
            assert_eq!(look.edge, None);
            assert!(look.words != theme::fail_text() && look.ground != Some(theme::fail()));
        }
    }

    #[derive(Default)]
    struct Host {
        icon: bool,
        busy: bool,
        disabled: bool,
        compact: bool,
        clicks: usize,
    }

    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let mut button = Button::new("sync", "Sync now", Role::Primary)
                .busy(self.busy)
                .disabled(self.disabled)
                .on_click(cx.listener(|host, _, _, _| host.clicks += 1));
            if self.icon {
                button = button.icon("plus");
            }
            if self.compact {
                button = button.compact();
            }
            div().flex().child(button)
        }
    }

    /// The button drawn as `host` has it, and what a click on it counts.
    fn drawn(
        host: Host,
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Bounds<gpui::Pixels>, [bool; 2], usize) {
        let (host, cx) = cx.add_window_view(|_, _| host);
        assert!(cx.refresh().is_ok());
        let bounds = cx.debug_bounds("sync");
        assert!(bounds.is_some(), "the button is drawn");
        let bounds = bounds.unwrap_or_default();
        let parts = ["sync-icon", "sync-arc"].map(|part| cx.debug_bounds(part).is_some());
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        (bounds, parts, host.read_with(cx, |host, _| host.clicks))
    }

    #[gpui::test]
    fn a_button_at_work_keeps_its_width_shows_the_arc_and_takes_no_click(
        cx: &mut gpui::TestAppContext,
    ) {
        for icon in [false, true] {
            for compact in [false, true] {
                let host = |busy, disabled| Host {
                    icon,
                    busy,
                    disabled,
                    compact,
                    clicks: 0,
                };
                let height = if compact { 28. } else { 36. };
                let (rest, parts, clicks) = drawn(host(false, false), cx);
                assert_eq!(rest.size.height, px(height));
                assert_eq!((parts, clicks), ([icon, false], 1));

                let (busy, parts, clicks) = drawn(host(true, false), cx);
                assert_eq!(busy, rest, "icon {icon}, compact {compact}");
                assert_eq!((parts, clicks), ([false, true], 0));

                let (disabled, parts, clicks) = drawn(host(false, true), cx);
                assert_eq!(disabled, rest);
                assert_eq!((parts, clicks), ([icon, false], 0));

                let (both, _, clicks) = drawn(host(true, true), cx);
                assert_eq!((both, clicks), (rest, 0));
            }
        }
    }

    #[gpui::test]
    fn an_icon_and_a_compact_button_change_its_width(cx: &mut gpui::TestAppContext) {
        let plain = drawn(Host::default(), cx).0.size.width;
        let icon = Host {
            icon: true,
            ..Host::default()
        };
        assert_eq!(
            drawn(icon, cx).0.size.width,
            plain + px(GLYPH) + px(7.),
            "the icon and its gap"
        );
        let compact = Host {
            compact: true,
            ..Host::default()
        };
        assert!(drawn(compact, cx).0.size.width < plain);
    }

    #[test]
    fn the_arc_shows_on_a_solid_button_and_keeps_its_own_colour_on_the_others() {
        for role in [Role::Play, Role::Primary] {
            assert_eq!(look(role).arc, look(role).words);
        }
        for role in [Role::Secondary, Role::Quiet, Role::Destructive] {
            assert_eq!(look(role).arc, theme::working());
        }
    }

    struct Icons {
        lit: bool,
        enabled: bool,
        clicks: usize,
    }

    impl gpui::Render for Icons {
        fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let click = cx.listener(|icons: &mut Self, _, _, _| icons.clicks += 1);
            div().flex().child(icon_button("plain", "dots")).child(
                icon_button("close", "close")
                    .size(32.)
                    .lit(self.lit)
                    .enabled(self.enabled)
                    .on_click(click),
            )
        }
    }

    #[test]
    fn an_icon_button_is_lit_on_its_tint_and_fades_where_it_cannot_be_used() {
        // The icons are drawn, so their colours are the scene's.
        let mut app = gpui::TestApp::with_text_system_and_assets(
            std::sync::Arc::new(gpui::NoopTextSystem::new()),
            std::sync::Arc::new(crate::icons::Icons),
        );
        for (lit, enabled) in [(false, true), (true, true), (false, false), (true, false)] {
            let mut window = app.open_window(|_, _| Icons {
                lit,
                enabled,
                clicks: 0,
            });
            let drawn = |window: &mut gpui::TestAppWindow<Icons>| {
                window.draw();
                window.update(|_, window, _| {
                    let scene = window.rendered_scene();
                    let icons: Vec<_> = scene.monochrome_sprites.iter().map(|s| s.color).collect();
                    let grounds: Vec<_> = scene
                        .quads
                        .iter()
                        .filter_map(|quad| quad.background.as_solid())
                        .collect();
                    (icons, grounds)
                })
            };
            let faded = |color: Rgba| {
                gpui::Hsla::from(color).opacity(if enabled { 1. } else { theme::DISABLED })
            };
            let rest = if lit { theme::acc() } else { theme::dim() };
            // The pointer starts in the window's corner, on the other button.
            window.simulate_mouse_move(gpui::point(px(300.), px(300.)));
            let (shown, grounds) = drawn(&mut window);
            assert_eq!(shown, [theme::dim().into(), faded(rest)]);
            assert_eq!(grounds.contains(&faded(theme::lit())), lit);

            // Under the pointer it alone turns to the ink, where it can be
            // used. It stands after the other, which is 28 points wide.
            let at = gpui::point(px(28. + 16.), px(16.));
            window.simulate_mouse_move(at);
            let (hovered, _) = drawn(&mut window);
            let expected = if enabled {
                theme::ink().into()
            } else {
                faded(rest)
            };
            assert_eq!(hovered, [theme::dim().into(), expected]);

            window.simulate_click(at, gpui::MouseButton::Left);
            assert_eq!(window.read(|icons, _| icons.clicks), usize::from(enabled));
        }
    }

    #[gpui::test]
    fn an_icon_button_is_28_points_square_unless_said(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| Icons {
            lit: false,
            enabled: true,
            clicks: 0,
        });
        assert!(cx.refresh().is_ok());
        let mut sized = |name| cx.debug_bounds(name).map(|bounds| bounds.size);
        assert_eq!(sized("plain"), Some(gpui::size(px(28.), px(28.))));
        assert_eq!(sized("close"), Some(gpui::size(px(32.), px(32.))));
    }
}
