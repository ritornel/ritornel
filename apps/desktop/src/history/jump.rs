//! Quick year-jump popover and river hover readout for History.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, Rgba,
    StatefulInteractiveElement, Styled, div, px,
};

use super::flow::{CalendarStream, FULL_MONTHS, Shape, Waters, number};
use super::river::RiverHover;
use super::{HistoryPage, RIVER_OPEN, ViewFrame};
use crate::theme;
use crate::words::plural;

/// Floating readout pill anchored above the hovered year or month on the river.
pub(super) fn hover_readout(
    cal: &CalendarStream,
    hover: RiverHover,
    selected_year: Option<i32>,
    waters: &Waters,
    view: ViewFrame,
) -> Option<gpui::Div> {
    let year = cal.year_at(hover.year_idx)?;
    let spread = cal.flow.spread(&Shape {
        width: view.width,
        height: RIVER_OPEN,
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
    let top = if view.pose.closed > 0.5 {
        view.pose.river + view.pose.axis + theme::space::SM
    } else {
        theme::space::SM
    };
    Some(
        div()
            .absolute()
            .top(px(top))
            .left(px(left))
            .max_w(px(card_w))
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

/// Compact multi-column popover to jump straight to any year in the history.
pub(super) fn year_jump_popover(
    cal: &CalendarStream,
    selected_year: Option<i32>,
    query: &str,
    matched: Option<i32>,
    waters: &Waters,
    view: ViewFrame,
    cx: &mut Context<HistoryPage>,
) -> AnyElement {
    let card_w = 328f32.min((view.width - 2. * view.gutter).max(220.));
    let top_y = if selected_year.is_some() {
        (view.pose.title - 6.).max(50.)
    } else {
        (view.pose.title - 10.).max(50.)
    };
    let years: Vec<i32> = (cal.first_year..=cal.last_year).rev().collect();
    let cols = if card_w >= 300. { 4 } else { 3 };
    let lit_bg = Rgba {
        a: if theme::dark() { 0.2 } else { 0.14 },
        ..waters.lit
    };
    let mut grid = div().flex().flex_col().gap(px(theme::space::SM));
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
                    .h(px(46.))
                    .px(px(theme::space::SM))
                    .rounded(px(theme::radius::MD))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .when(active || highlighted, |el| {
                        el.bg(lit_bg).border_1().border_color(waters.lit)
                    })
                    .when(!active && !highlighted, |el| {
                        el.bg(theme::fill()).hover(theme::hovered_on_fill)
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
                                number(plays)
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
        .when(selected_year.is_some(), |c| c.left(px(view.gutter)))
        .when(selected_year.is_none(), |c| c.right(px(view.gutter)))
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
                    .rounded(px(theme::radius::MD))
                    .bg(theme::fill())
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
                            .child(format!("{} plays", number(cal.total_plays))),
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
