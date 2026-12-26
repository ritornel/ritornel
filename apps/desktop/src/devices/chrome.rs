//! What a device's page and a CD drive's share: a tab of the column, the pill
//! beside the name, and a tile. Each is only drawn here, and its page says what
//! it does.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Role as A11yRole,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, div, px,
};
use ritornel_ui::InteractiveExt as _;

use super::lit_edge;
use crate::theme::{self, Status};

/// A tab of the column, for its drawing and then its [`tab_words`].
pub(super) fn tab(id: String, name: String, chosen: bool, quiet: bool) -> Stateful<Div> {
    div()
        .id(SharedString::from(id))
        .flex()
        .items_center()
        .gap(px(10.))
        .px(px(9.))
        .py(px(8.))
        .rounded(px(10.))
        .border_1()
        .when(chosen, |tab| {
            tab.bg(theme::fill()).border_color(theme::line())
        })
        .when(!chosen, |tab| {
            tab.border_color(gpui::transparent_black())
                .hover(theme::hovered)
                .active(theme::pressed)
        })
        .when(quiet, |tab| tab.text_color(theme::dim()))
        .keyboard_focus(theme::focus_ring())
        .role(A11yRole::ListBoxOption)
        .aria_label(name)
        .aria_selected(chosen)
}

/// A tab's name over its state. A long name wraps rather than being cut.
pub(super) fn tab_words(name: String, state: impl IntoElement) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .child(
            div()
                .text_size(px(13.5))
                .line_height(px(18.))
                .font_weight(FontWeight(600.))
                .child(name),
        )
        .child(
            div()
                .debug_selector(|| "device-tab-state".into())
                .mt(px(1.))
                .text_size(px(12.))
                .line_height(px(16.))
                .text_color(theme::dim())
                .child(state),
        )
}

/// The ground of the pill that says how a thing stands.
pub(super) fn pill(status: Status) -> Div {
    let (ground, words) = status.pill();
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(6.))
        .h(px(22.))
        .pl(px(8.))
        .pr(px(10.))
        .rounded_full()
        .whitespace_nowrap()
        .text_size(px(12.5))
        .font_weight(FontWeight(600.))
        .bg(ground)
        .text_color(words)
}

/// A tile: its label, with what `waits` beside it, a figure, and a few words.
pub(super) struct Tile {
    pub(super) label: &'static str,
    /// What its debug selectors begin with.
    pub(super) of: &'static str,
    pub(super) on: bool,
    pub(super) quiet: bool,
    pub(super) waits: Option<Div>,
    pub(super) value: String,
    pub(super) sub: Div,
}

impl Tile {
    pub(super) fn draw(self) -> Stateful<Div> {
        let Self { label, of, on, .. } = self;
        div()
            .id(label)
            .debug_selector(move || format!("{of}-{label}"))
            .relative()
            .flex_1()
            .min_w_0()
            // With its edge, 13 points at its sides, 9 over and 10 under.
            .px(px(12.))
            .pt(px(8.))
            .pb(px(9.))
            .rounded(px(10.))
            .border_1()
            .cursor_pointer()
            .keyboard_tab(label, on, theme::focus_ring())
            .when(on, |tile| tile.bg(theme::lit()).border_color(lit_edge()))
            .when(!on, |tile| {
                tile.bg(theme::fill())
                    .border_color(gpui::transparent_black())
                    .hover(|tile| tile.bg(theme::fill2()).border_color(theme::line()))
                    .active(theme::pressed)
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.5))
                    .line_height(px(17.))
                    .when(on, |title| {
                        title
                            .debug_selector(move || format!("{of}-{label}-on"))
                            .text_color(theme::lit_words())
                            .font_weight(FontWeight(600.))
                    })
                    .when(!on, |title| {
                        title.text_color(theme::dim()).font_weight(FontWeight(500.))
                    })
                    .child(label)
                    .children(self.waits),
            )
            .child(
                div()
                    .debug_selector(move || format!("{of}-{label}-value"))
                    .mt(px(1.))
                    .truncate()
                    .text_size(px(19.))
                    .line_height(px(26.))
                    .font_weight(theme::text::WEIGHT_DEMI)
                    .when(self.quiet, |value| value.text_color(theme::dim()))
                    .child(self.value),
            )
            .child(self.sub.h(px(17.)).text_size(px(12.5)).line_height(px(17.)))
    }
}
