//! The Library title, controls and inline panel above a scrolling collection.
use crate::theme;
use gpui::{
    AnyElement, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px,
};
use ritornel_ui::InteractiveExt as _;

/// First row at rest, and the strip that remains above the scrolling rows.
pub(crate) const HEADER: f32 = 104.;
pub(crate) const STRIP: f32 = 56.;
const HEADER_GAP: f32 = 16.;
pub(crate) const COLLAPSE: f32 = HEADER - HEADER_GAP - STRIP;
const TITLE_WIDTH_FRACTION: f32 = 0.036;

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
    pub order: Option<&'static str>,
    pub filter: Option<(usize, bool)>,
    pub panel: Option<AnyElement>,
    pub gutter: f32,
}

impl Header {
    pub(crate) fn render(
        self,
        width: f32,
        rail: f32,
        top: f32,
        button: impl Fn(HeaderMenu, &'static str) -> gpui::Stateful<gpui::Div>,
    ) -> AnyElement {
        let compact = (top / COLLAPSE).clamp(0., 1.);
        let edge = self.gutter;
        let title = self.title;
        let size = (width * TITLE_WIDTH_FRACTION).clamp(35., 46.);
        let heading =
            crate::tracked::tracked(title, size, 48., FontWeight(650.), theme::ink(), -0.034)
                .toward(24., -0.024, compact);
        let enabled = self.enabled;
        let line = theme::line();
        let row = div()
            .h(px(header_height(top)))
            .flex()
            .items_center()
            .pt(px(8. * (1. - compact)))
            .px(px(edge))
            .child(if enabled {
                button(HeaderMenu::Collection, title)
                    .ml(px(-8.))
                    .h(px(48.))
                    .child(heading)
                    .child(crate::icons::icon("chevron", 16., theme::dim()))
                    .into_any_element()
            } else {
                heading.into_any_element()
            })
            .child(div().flex_1())
            .when_some(self.count.filter(|_| compact < 1.), |bar, count| {
                bar.child(
                    div()
                        .opacity(1. - compact)
                        .text_size(px(13.))
                        .text_color(theme::dim())
                        .child(count),
                )
            })
            .when_some(self.order, |bar, order| {
                bar.child(
                    button(HeaderMenu::Order, order)
                        .min_w(px(124.))
                        .whitespace_nowrap()
                        .justify_end()
                        .ml(px(12.))
                        .h(px(32.))
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink())
                        .child(order)
                        .child(crate::icons::icon("chevron", 12., theme::dim())),
                )
            })
            .when_some(self.filter, |bar, (count, open)| {
                let label = if count == 0 {
                    "Filters".to_string()
                } else {
                    format!("Filters {count}")
                };
                bar.child(
                    button(HeaderMenu::Filters, "Filters")
                        .aria_label(label.clone())
                        .h(px(32.))
                        .ml(px(8.))
                        .mr(px(-8.))
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .when(open || count > 0, |b| b.bg(theme::fill()))
                        .child(label),
                )
            });
        div()
            .id("library-header")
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
