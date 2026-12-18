//! Quick year-jump popover and river hover readout for History.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, Rgba,
    StatefulInteractiveElement, Styled, div, px,
};

use super::flow::{CalendarStream, FULL_MONTHS, Shape, Waters, ramp};
use super::river::RiverHover;
use super::{HistoryPage, ViewFrame};
use crate::theme;
use crate::words::{plural, thousands};

/// Floating readout pill anchored above the hovered year or month on the river.
pub(super) fn hover_readout(
    cal: &CalendarStream,
    hover: RiverHover,
    selected_year: Option<i32>,
    waters: &Waters,
    view: ViewFrame,
) -> Option<gpui::Div> {
    let closed = view.pose.closed;
    let (top, opacity) = if closed < 0.6 {
        (theme::space::SM, 1. - ramp(closed, 0.25, 0.55))
    } else {
        (
            view.pose.river + view.pose.axis + theme::space::SM,
            ramp(closed, 0.68, 0.92),
        )
    };
    if opacity <= 0.02 {
        return None;
    }
    let year = cal.year_at(hover.year_idx)?;
    let spread = cal.flow.spread(&Shape {
        width: view.width,
        height: view.pose.river_open,
        closed: 0.,
        column: view.column,
        open: view.open,
    });
    let (headline, detail, anchor_x) = if let (Some(sel), Some(month)) =
        (selected_year, hover.month)
        && sel == year
    {
        let plays = cal.month_plays(year, month);
        let month_name = FULL_MONTHS.get(month).copied().unwrap_or_default();
        let artists = cal.month_artists(year, month, 3);
        let base = (hover.year_idx * 12 + month) as f32;
        let x = (spread.x(base) + spread.x(base + 1.)) / 2.;
        (
            format!("{month_name} {year} · {}", plural(plays, "play")),
            (!artists.is_empty()).then(|| artists.join(", ")),
            x,
        )
    } else {
        let plays = cal.year_plays(year);
        let artists = cal.year_artists(year, 3);
        let (x0, x1) = spread.column(hover.year_idx as f32);
        (
            format!("{year} · {}", plural(plays, "play")),
            (!artists.is_empty()).then(|| artists.join(", ")),
            (x0 + x1) / 2.,
        )
    };
    let card_w = 260f32.min((view.width - 2. * view.gutter).max(160.));
    let left = (anchor_x - card_w / 2.).clamp(
        view.gutter,
        (view.width - view.gutter - card_w).max(view.gutter),
    );
    Some(
        div()
            .absolute()
            .top(px(top))
            .left(px(left))
            .max_w(px(card_w))
            .opacity(opacity)
            .px(px(theme::space::LG))
            .py(px(theme::space::MD))
            .rounded(px(theme::radius::CARD_SM))
            .bg(theme::raised())
            .shadow(theme::shadow())
            .flex()
            .flex_col()
            .gap(px(theme::space::XXS))
            .child(
                div()
                    .text_size(px(theme::text::CONTROL))
                    .font_weight(theme::text::WEIGHT_SEMIBOLD)
                    .text_color(theme::ink())
                    .font_features(crate::bar::tabular())
                    .whitespace_nowrap()
                    .child(headline),
            )
            .when_some(detail, |card, artists| {
                card.child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .text_color(waters.lit)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(artists),
                )
            }),
    )
}

/// State for rendering the year-jump popover grid and keeping the active row visible.
pub(super) struct JumpState<'a> {
    pub selected_year: Option<i32>,
    pub query: &'a str,
    pub matched: Option<i32>,
    pub scroll: &'a gpui::ScrollHandle,
    pub scroll_target: Option<i32>,
}

/// Compact multi-column popover to jump straight to any year in the history.
pub(super) fn year_jump_popover(
    cal: &CalendarStream,
    state: JumpState<'_>,
    waters: &Waters,
    view: ViewFrame,
    cx: &mut Context<HistoryPage>,
) -> AnyElement {
    let JumpState {
        selected_year,
        query,
        matched,
        scroll,
        scroll_target,
    } = state;
    let card_w = 320f32.min((view.width - 2. * view.gutter).max(220.));
    let top_y = if selected_year.is_some() {
        (view.pose.title - 6.).max(50.)
    } else {
        (view.pose.title - 10.).max(50.)
    };
    let card_left = if selected_year.is_some() {
        view.gutter
    } else {
        (view.width - view.gutter - card_w).max(view.gutter)
    };
    let chrome_h = if selected_year.is_some() { 112. } else { 70. };
    let grid_max_h = (view.viewport - top_y - chrome_h - 16.).max(88.);
    let years: Vec<i32> = (cal.first_year..=cal.last_year).rev().collect();
    let cols = if card_w >= 296. { 4 } else { 3 };
    if let Some(target) = scroll_target
        && target >= cal.first_year
        && target <= cal.last_year
    {
        scroll.scroll_to_item(((cal.last_year - target) as usize) / cols);
    }
    let lit_bg = Rgba {
        a: if theme::dark() { 0.18 } else { 0.13 },
        ..waters.lit
    };
    let cell_rest = Rgba {
        a: if theme::dark() { 0.04 } else { 0.035 },
        ..theme::ink()
    };
    let mut grid = div()
        .id("year-jump-grid")
        .track_scroll(scroll)
        .max_h(px(grid_max_h))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(theme::space::SM));
    for chunk in years.chunks(cols) {
        let mut row = div().flex().gap(px(theme::space::SM));
        for &year in chunk {
            let plays = cal.year_plays(year);
            let active = selected_year == Some(year);
            let highlighted = matched == Some(year);
            let muted = plays == 0 && !active;
            row = row.child(
                div()
                    .id(("jump-year", year as usize))
                    .debug_selector(move || format!("jump-year-{year}"))
                    .flex_1()
                    .min_w_0()
                    .h(px(40.))
                    .px(px(theme::space::SM))
                    .rounded(px(theme::radius::SM))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .when(active || highlighted, |el| {
                        el.bg(lit_bg).border_1().border_color(waters.lit)
                    })
                    .when(!active && !highlighted, |el| {
                        el.bg(cell_rest)
                            .border_1()
                            .border_color(theme::line())
                            .hover(theme::hovered_on_fill)
                    })
                    .active(theme::pressed)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_year(Some(year), cx);
                    }))
                    .child(
                        div()
                            .text_size(px(theme::text::CONTROL))
                            .font_weight(if active {
                                FontWeight::BOLD
                            } else {
                                theme::text::WEIGHT_SEMIBOLD
                            })
                            .font_features(crate::bar::tabular())
                            .text_color(if active {
                                waters.lit
                            } else if muted {
                                theme::faint()
                            } else {
                                theme::ink()
                            })
                            .child(year.to_string()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_features(crate::bar::tabular())
                            .text_color(if active { waters.lit } else { theme::faint() })
                            .child(if plays > 0 {
                                thousands(plays)
                            } else {
                                "–".to_owned()
                            }),
                    ),
            );
        }
        for _ in chunk.len()..cols {
            row = row.child(div().flex_1().min_w_0());
        }
        grid = grid.child(row);
    }

    let card = theme::card(theme::radius::CARD)
        .id("year-jump-popover")
        .role(gpui::Role::Dialog)
        .aria_label("Jump to year")
        .debug_selector(|| "year-jump-popover".into())
        .absolute()
        .top(px(top_y))
        .left(px(card_left))
        .w(px(card_w))
        .p(px(theme::space::LG))
        .occlude()
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .flex()
        .flex_col()
        .gap(px(theme::space::MD))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .font_weight(theme::text::WEIGHT_SEMIBOLD)
                        .text_color(theme::dim())
                        .child(if query.is_empty() {
                            "Jump to year".to_owned()
                        } else {
                            format!("Year: {query}")
                        }),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::faint())
                        .font_features(crate::bar::tabular())
                        .child(format!("{}–{}", cal.first_year, cal.last_year)),
                ),
        )
        .when(selected_year.is_some(), |card| {
            card.child(
                div()
                    .id("jump-all-years")
                    .h(px(theme::control::REGULAR))
                    .px(px(theme::space::LG))
                    .rounded(px(theme::radius::SM))
                    .bg(cell_rest)
                    .border_1()
                    .border_color(theme::line())
                    .hover(theme::hovered_on_fill)
                    .active(theme::pressed)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .on_click(cx.listener(|page, _, _, cx| page.choose_year(None, cx)))
                    .child(
                        div()
                            .text_size(px(theme::text::CONTROL))
                            .font_weight(theme::text::WEIGHT_SEMIBOLD)
                            .text_color(theme::ink())
                            .child("All years"),
                    )
                    .child(
                        div()
                            .text_size(px(theme::text::LABEL))
                            .text_color(theme::dim())
                            .font_features(crate::bar::tabular())
                            .child(plural(cal.total_plays, "play")),
                    ),
            )
        })
        .child(grid);

    let veil = div()
        .id("year-jump-backdrop")
        .absolute()
        .inset_0()
        .occlude()
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(|page, _, _, cx| {
                page.close_jump(cx);
            }),
        );

    div()
        .absolute()
        .inset_0()
        .child(veil)
        .child(card)
        .into_any_element()
}
