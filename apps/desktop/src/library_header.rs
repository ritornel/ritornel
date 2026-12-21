//! The Library title, controls and inline panel above a scrolling collection.
use crate::icons::icon;
use crate::theme;

use gpui::{
    AnyElement, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px,
};
use ritornel_ui::InteractiveExt as _;

pub(crate) fn tint() -> gpui::Rgba {
    theme::mix(
        theme::bg(),
        theme::acc(),
        if theme::dark() { 0.125 } else { 0.10 },
    )
}

pub(crate) fn tinted_text() -> gpui::Rgba {
    theme::mix(theme::acc(), theme::ink(), 0.28)
}

/// Height of the chip row beneath a place header.
pub(crate) const TERMS: f32 = 38.;
/// Height of one chip in the terms row.
pub(crate) const CHIP_HEIGHT: f32 = 28.;
/// Horizontal gap between chips in the terms row.
pub(crate) const CHIP_GAP: f32 = 7.;

/// Shared chip row beneath the header title (Library active filters and History controls).
pub(crate) fn terms_row(edge: f32) -> gpui::Div {
    div()
        .h(px(TERMS))
        .px(px(edge))
        .flex()
        .gap(px(CHIP_GAP))
        .items_center()
}

/// Shared tinted remove button inside an active header chip.
pub(crate) fn term_remove(
    id: impl Into<gpui::ElementId>,
    aria: impl Into<gpui::SharedString>,
    tooltip: &'static str,
) -> crate::button::IconButton {
    crate::button::icon_button(id, "close", aria)
        .tooltip(tooltip)
        .variant(crate::button::IconVariant::Subtle)
        .dimensions(22., 24.)
        .icon_size(11.)
        .radius(theme::radius::SM)
        .icon_color(tinted_text())
        .hover_bg(theme::fill2())
}

/// First row at rest, and the strip that remains above the scrolling rows.
pub(crate) const HEADER: f32 = 96.;
pub(crate) const STRIP: f32 = 56.;
const HEADER_GAP: f32 = 16.;
pub(crate) const COLLAPSE: f32 = HEADER - HEADER_GAP - STRIP;
pub(crate) const DISPLAY_FONT: &str = "Inter Tight";

pub(crate) fn header_height(top: f32) -> f32 {
    STRIP + COLLAPSE - top.clamp(0., COLLAPSE)
}

/// One menu per control, with the same targets throughout the scroll.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeaderMenu {
    Collection,
    Order,
    Filters,
}

impl HeaderMenu {
    pub(crate) fn button(
        self,
        label: &'static str,
        open: Option<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let id = match self {
            Self::Collection => "library-collection",
            Self::Order => "library-order",
            Self::Filters => "library-filters",
        };
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .keyboard_disclosure(label, open == Some(self), theme::focus_ring())
            .flex()
            .items_center()
            .gap(px(8.))
            .rounded(px(8.))
            .px(px(8.))
            .hover(theme::hovered)
            .active(theme::pressed)
    }
}

pub(crate) struct Header {
    pub title: &'static str,
    pub enabled: bool,
    pub count: Option<String>,
    /// Facts shown beside the title that stay visible when the header folds (History).
    pub facts: Option<AnyElement>,
    pub order: Option<&'static str>,
    pub filter: Option<(usize, bool)>,
    pub panel: Option<AnyElement>,
    pub gutter: f32,
    pub scroll_start: f32,
}

impl Header {
    /// Renders a header with no menus (used by History).
    pub(crate) fn render_plain(self, rail: f32, top: f32) -> AnyElement {
        self.render_inner(
            rail,
            top,
            None::<fn(HeaderMenu, &'static str) -> gpui::Stateful<gpui::Div>>,
        )
    }

    pub(crate) fn render(
        self,
        rail: f32,
        top: f32,
        button: impl Fn(HeaderMenu, &'static str) -> gpui::Stateful<gpui::Div>,
    ) -> AnyElement {
        self.render_inner(rail, top, Some(button))
    }

    fn render_inner(
        self,
        rail: f32,
        top: f32,
        button: Option<impl Fn(HeaderMenu, &'static str) -> gpui::Stateful<gpui::Div>>,
    ) -> AnyElement {
        let top = top.max(self.scroll_start);
        let compact = (top / COLLAPSE).clamp(0., 1.);
        let count_opacity = 1. - compact + self.scroll_start / COLLAPSE;
        let edge = self.gutter;
        let title = self.title;
        let heading =
            crate::tracked::tracked(title, 40., 48., FontWeight::SEMIBOLD, theme::ink(), -0.03)
                .toward(24., -0.02, compact);
        let line = theme::line();
        let row = div()
            .debug_selector(|| "library-header-row".into())
            .h(px(header_height(top)))
            .flex()
            .items_center()
            .pt(px(8. * (1. - compact)))
            .px(px(edge))
            .child(div().font_family(DISPLAY_FONT).child(
                if self.enabled
                    && let Some(button) = button.as_ref()
                {
                    button(HeaderMenu::Collection, title)
                        .ml(px(-8.))
                        .h(px(48.))
                        .child(heading)
                        .child(crate::icons::icon("chevron", 14., theme::dim()))
                        .into_any_element()
                } else {
                    heading.into_any_element()
                },
            ))
            .child(div().flex_1())
            .when_some(self.facts, |bar, facts| {
                bar.child(
                    div()
                        .debug_selector(|| "header-facts".into())
                        .min_w_0()
                        .ml(px(16.))
                        .child(facts),
                )
            })
            .when_some(self.count.filter(|_| count_opacity > 0.), |bar, count| {
                bar.child(
                    div()
                        .debug_selector(|| "library-count".into())
                        .opacity(count_opacity)
                        .mr(px(9.))
                        .pr(px(16.))
                        .h(px(18.))
                        .line_height(px(18.))
                        .border_r_1()
                        .border_color(line)
                        .font_features(crate::bar::tabular())
                        .text_size(px(13.))
                        .text_color(theme::dim())
                        .child(count),
                )
            })
            .when_some(self.order.zip(button.as_ref()), |bar, (order, button)| {
                bar.child(
                    button(HeaderMenu::Order, order)
                        .px(px(9.))
                        .whitespace_nowrap()
                        .justify_end()
                        .ml(px(4.))
                        .h(px(32.))
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::mix(theme::ink(), theme::dim(), 0.36))
                        .child(order)
                        .child(icon("sort-down", 10., theme::dim())),
                )
            })
            .when_some(
                self.filter.zip(button.as_ref()),
                |bar, ((count, open), button)| {
                    let label = if count == 0 {
                        "Filters".to_string()
                    } else {
                        format!("Filters {count}")
                    };
                    let active = open || count > 0;
                    let ink = if active { tinted_text() } else { theme::ink() };
                    bar.child(
                        button(HeaderMenu::Filters, "Filters")
                            .aria_label(label.clone())
                            .h(px(32.))
                            .ml(px(9.))
                            .px(px(11.))
                            .text_size(px(13.))
                            .line_height(px(18.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ink)
                            .bg(if active { tint() } else { theme::fill() })
                            .child(icon("filters", 16., ink))
                            .child(label),
                    )
                },
            );
        div()
            .id("library-header")
            .debug_selector(|| "library-header".into())
            .absolute()
            .top_0()
            .left_0()
            .right(px(rail))
            .bg(theme::bg())
            .block_mouse_except_scroll()
            .border_b_1()
            .border_color(gpui::Rgba {
                a: line.a * compact,
                ..line
            })
            .child(row)
            .children(self.panel)
            .into_any_element()
    }
}
