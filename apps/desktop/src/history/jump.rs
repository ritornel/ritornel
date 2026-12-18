//! Quick date-jump popover (Year / Month / Day) and river hover readout for History.

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, Rgba,
    StatefulInteractiveElement, Styled, div, px,
};

use super::flow::{CalendarStream, FULL_MONTHS, SHORT_MONTHS, Shape, Stage, Waters, lerp};
use super::river::RiverHover;
use super::route::{HistoryPeriod, days_in_month, full_month, weekday_index};
use super::{HistoryPage, ViewFrame};
use crate::icons::icon;
use crate::theme;
use crate::words::{plural, thousands};

/// Which granularity the quick date-jump popover is currently browsing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum JumpMode {
    #[default]
    Year,
    Month,
    Day,
}

/// Floating readout pill anchored above the hovered year or month on the river.
pub(super) fn hover_readout(
    cal: &CalendarStream,
    hover: RiverHover,
    selected_year: Option<i32>,
    waters: &Waters,
    view: ViewFrame,
) -> Option<gpui::Div> {
    let top = lerp(
        theme::space::SM,
        view.pose.river + view.pose.axis + theme::space::SM,
        Stage::at(view.pose.closed).part(0.45, 0.90).eased().value(),
    );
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

/// State for rendering the quick date-jump popover.
pub(super) struct JumpState<'a> {
    pub current: HistoryPeriod,
    pub v20: bool,
    pub mode: JumpMode,
    pub browse_year: i32,
    pub browse_month: u8,
    pub day_counts: Option<&'a HashMap<u8, u64>>,
    pub day_loading: bool,
    pub query: &'a str,
    pub matched: Option<HistoryPeriod>,
    pub scroll: &'a gpui::ScrollHandle,
    pub scroll_target: Option<i32>,
    pub anchor_left: bool,
    pub anchor_top: f32,
}

/// Compact popover to jump straight to any year, month, or day in the history.
pub(super) fn date_jump_popover(
    cal: &CalendarStream,
    state: JumpState<'_>,
    waters: &Waters,
    width: f32,
    viewport: f32,
    gutter: f32,
    cx: &mut Context<HistoryPage>,
) -> AnyElement {
    let JumpState {
        current,
        v20,
        mode,
        browse_year,
        browse_month,
        day_counts,
        day_loading,
        query,
        matched,
        scroll,
        scroll_target,
        anchor_left,
        anchor_top,
    } = state;
    let effective_mode = if v20 { mode } else { JumpMode::Year };
    let upnext_w = crate::upnext::overlay_inset(cx);
    let avail_right = if upnext_w > 0. {
        (width - upnext_w).max(240. + gutter)
    } else {
        width
    };
    let card_w = 336f32.min((avail_right - 2. * gutter).max(240.));
    let card_left = if anchor_left {
        gutter.min((avail_right - card_w - 12.).max(12.))
    } else {
        (avail_right - gutter - card_w).max(12.)
    };
    let has_all_btn = !current.is_lifetime();
    let has_matched = matched.is_some() && !query.is_empty();
    let chrome_h = 84.
        + if v20 { 42. } else { 0. }
        + if has_all_btn { 44. } else { 0. }
        + if has_matched { 44. } else { 0. };
    let desired_body_h = match effective_mode {
        JumpMode::Year => 220.,
        JumpMode::Month => 182.,
        JumpMode::Day => 240.,
    };
    let top_y = anchor_top
        .min((viewport - (chrome_h + desired_body_h) - 12.).max(12.))
        .clamp(12., (viewport - chrome_h - 96.).max(12.));
    let grid_max_h = (viewport - top_y - chrome_h - 12.).max(88.);
    let lit_bg = Rgba {
        a: if theme::dark() { 0.18 } else { 0.13 },
        ..waters.lit
    };
    let cell_rest = Rgba {
        a: if theme::dark() { 0.04 } else { 0.035 },
        ..theme::ink()
    };

    let mode_strip = v20.then(|| {
        let mut bar = div()
            .flex()
            .items_center()
            .gap(px(theme::space::SM))
            .p(px(3.))
            .rounded(px(theme::radius::SM))
            .bg(cell_rest)
            .border_1()
            .border_color(theme::line());
        for (m, label, id) in [
            (JumpMode::Year, "Year", "jump-mode-year"),
            (JumpMode::Month, "Month", "jump-mode-month"),
            (JumpMode::Day, "Day", "jump-mode-day"),
        ] {
            let active = effective_mode == m;
            bar = bar.child(
                div()
                    .id(id)
                    .debug_selector(move || id.to_owned())
                    .flex_1()
                    .h(px(26.))
                    .rounded(px(theme::radius::SM))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .when(active, |el| el.bg(lit_bg))
                    .when(!active, |el| el.hover(theme::hovered_on_fill))
                    .on_click(cx.listener(move |page, _, _, cx| page.set_jump_mode(m, cx)))
                    .child(
                        div()
                            .text_size(px(theme::text::LABEL))
                            .font_weight(if active {
                                theme::text::WEIGHT_SEMIBOLD
                            } else {
                                theme::text::WEIGHT_MEDIUM
                            })
                            .text_color(if active { waters.lit } else { theme::dim() })
                            .child(label),
                    ),
            );
        }
        bar
    });

    let matched_banner = (!query.is_empty())
        .then_some(matched)
        .flatten()
        .map(|period| {
            let label = format!("Open {}", period.short_label());
            div()
                .id("jump-matched-period")
                .debug_selector(|| "jump-matched-period".into())
                .h(px(theme::control::REGULAR))
                .px(px(theme::space::LG))
                .rounded(px(theme::radius::SM))
                .bg(lit_bg)
                .border_1()
                .border_color(waters.lit)
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_between()
                .on_click(cx.listener(move |page, _, _, cx| page.choose_period(period, cx)))
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .font_weight(theme::text::WEIGHT_SEMIBOLD)
                        .text_color(waters.lit)
                        .child(label),
                )
                .child(div().text_size(px(11.5)).text_color(waters.lit).child("↵"))
        });

    let pal = GridPalette {
        lit_bg,
        cell_rest,
        waters,
    };
    let body: AnyElement = match effective_mode {
        JumpMode::Year => render_year_grid(
            cal,
            (current, matched),
            (scroll, scroll_target),
            (card_w, grid_max_h),
            &pal,
            cx,
        ),
        JumpMode::Month => render_month_grid(cal, current, browse_year, grid_max_h, &pal, cx),
        JumpMode::Day => render_day_grid(
            cal,
            current,
            (browse_year, browse_month),
            (day_counts, day_loading, grid_max_h),
            &pal,
            cx,
        ),
    };

    let heading_label = if !query.is_empty() {
        format!("Date: {query}")
    } else if v20 {
        "Jump to date".to_owned()
    } else {
        "Jump to year".to_owned()
    };

    let card = theme::card(theme::radius::CARD)
        .id("year-jump-popover")
        .role(gpui::Role::Dialog)
        .aria_label(if v20 { "Jump to date" } else { "Jump to year" })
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
                        .child(heading_label),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::faint())
                        .font_features(crate::bar::tabular())
                        .child(format!("{}–{}", cal.first_year, cal.last_year)),
                ),
        )
        .children(mode_strip)
        .children(matched_banner)
        .when(has_all_btn, |card| {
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
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.choose_period(HistoryPeriod::Lifetime, cx);
                    }))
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
        .child(body);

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

struct GridPalette<'a> {
    lit_bg: Rgba,
    cell_rest: Rgba,
    waters: &'a Waters,
}

fn render_year_grid(
    cal: &CalendarStream,
    (current, matched): (HistoryPeriod, Option<HistoryPeriod>),
    (scroll, scroll_target): (&gpui::ScrollHandle, Option<i32>),
    (card_w, grid_max_h): (f32, f32),
    pal: &GridPalette<'_>,
    cx: &mut Context<HistoryPage>,
) -> AnyElement {
    let (lit_bg, cell_rest, waters) = (pal.lit_bg, pal.cell_rest, pal.waters);
    let years: Vec<i32> = (cal.first_year..=cal.last_year).rev().collect();
    let cols = if card_w >= 296. { 4 } else { 3 };
    if let Some(target) = scroll_target
        && target >= cal.first_year
        && target <= cal.last_year
    {
        scroll.scroll_to_item(((cal.last_year - target) as usize) / cols);
    }
    let active_year = current.year();
    let matched_year = matched.and_then(HistoryPeriod::year);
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
            let active = active_year == Some(year);
            let highlighted = matched_year == Some(year);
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
                        page.choose_period(HistoryPeriod::Year(year), cx);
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
    grid.into_any_element()
}

fn render_month_grid(
    cal: &CalendarStream,
    current: HistoryPeriod,
    year: i32,
    max_h: f32,
    pal: &GridPalette<'_>,
    cx: &mut Context<HistoryPage>,
) -> AnyElement {
    let (lit_bg, cell_rest, waters) = (pal.lit_bg, pal.cell_rest, pal.waters);
    let cell_h = if max_h < 176. { 34. } else { 40. };
    let can_prev = year > cal.first_year;
    let can_next = year < cal.last_year;
    let nav = stepper_row(
        "jump-month-prev",
        "jump-month-next",
        year.to_string(),
        can_prev,
        can_next,
        cx.listener(|page, _, _, cx| page.step_jump_year(-1, cx)),
        cx.listener(|page, _, _, cx| page.step_jump_year(1, cx)),
    );
    let mut grid = div().flex().flex_col().gap(px(theme::space::SM));
    for row_idx in 0..3 {
        let mut row = div().flex().gap(px(theme::space::SM));
        for col_idx in 0..4 {
            let m0 = row_idx * 4 + col_idx;
            let month = (m0 + 1) as u8;
            let plays = cal.month_plays(year, m0);
            let active = matches!(
                current,
                HistoryPeriod::Month(y, m) | HistoryPeriod::Day(y, m, _) if y == year && m == month
            );
            let enabled = plays > 0 || active;
            row = row.child(
                div()
                    .id(("jump-month", m0))
                    .debug_selector(move || format!("jump-month-{year}-{month:02}"))
                    .flex_1()
                    .min_w_0()
                    .h(px(cell_h))
                    .px(px(theme::space::SM))
                    .rounded(px(theme::radius::SM))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .when(enabled, |el| el.cursor_pointer())
                    .when(active, |el| {
                        el.bg(lit_bg).border_1().border_color(waters.lit)
                    })
                    .when(!active && enabled, |el| {
                        el.bg(cell_rest)
                            .border_1()
                            .border_color(theme::line())
                            .hover(theme::hovered_on_fill)
                            .active(theme::pressed)
                    })
                    .when(!enabled, |el| {
                        el.border_1().border_color(theme::line()).opacity(0.45)
                    })
                    .when(enabled, |el| {
                        el.on_click(cx.listener(move |page, _, _, cx| {
                            page.choose_period(HistoryPeriod::Month(year, month), cx);
                        }))
                    })
                    .child(
                        div()
                            .text_size(px(theme::text::CONTROL))
                            .font_weight(if active {
                                FontWeight::BOLD
                            } else {
                                theme::text::WEIGHT_SEMIBOLD
                            })
                            .text_color(if active {
                                waters.lit
                            } else if enabled {
                                theme::ink()
                            } else {
                                theme::faint()
                            })
                            .child(SHORT_MONTHS.get(m0).copied().unwrap_or_default()),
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
        grid = grid.child(row);
    }
    div()
        .id("jump-month-scroll")
        .max_h(px(max_h))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(theme::space::MD))
        .child(nav)
        .child(grid)
        .into_any_element()
}

fn render_day_grid(
    cal: &CalendarStream,
    current: HistoryPeriod,
    (year, month): (i32, u8),
    (day_counts, day_loading, max_h): (Option<&HashMap<u8, u64>>, bool, f32),
    pal: &GridPalette<'_>,
    cx: &mut Context<HistoryPage>,
) -> AnyElement {
    let (lit_bg, cell_rest, waters) = (pal.lit_bg, pal.cell_rest, pal.waters);
    let cell_h = if max_h < 224. { 23. } else { 29. };
    let can_prev = year > cal.first_year || month > 1;
    let can_next = year < cal.last_year || month < 12;
    let nav = stepper_row(
        "jump-day-prev",
        "jump-day-next",
        format!("{} {year}", full_month(month)),
        can_prev,
        can_next,
        cx.listener(|page, _, _, cx| page.step_jump_month(-1, cx)),
        cx.listener(|page, _, _, cx| page.step_jump_month(1, cx)),
    );
    let mut dow_row = div().flex().gap(px(4.));
    for label in ["S", "M", "T", "W", "T", "F", "S"] {
        dow_row = dow_row.child(
            div()
                .flex_1()
                .text_center()
                .text_size(px(10.5))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .text_color(theme::faint())
                .child(label),
        );
    }
    let first_dow = weekday_index(year, month, 1);
    let total_days = days_in_month(year, month);
    let peak = day_counts
        .and_then(|map| map.values().copied().max())
        .unwrap_or(0);

    let mut weeks = div().flex().flex_col().gap(px(3.));
    let mut day_num: u8 = 1;
    let mut slot: usize = 0;
    while day_num <= total_days {
        let mut week = div().flex().gap(px(4.));
        for col in 0..7 {
            if (slot == 0 && col < first_dow) || day_num > total_days {
                week = week.child(div().flex_1().h(px(cell_h)));
            } else {
                let d = day_num;
                day_num += 1;
                let plays = day_counts.and_then(|m| m.get(&d).copied()).unwrap_or(0);
                let active = current == HistoryPeriod::Day(year, month, d);
                let enabled = plays > 0 || active || day_loading;
                let fill_alpha = if peak > 0 && plays > 0 {
                    let frac = (plays as f32 / peak as f32).sqrt();
                    if theme::dark() {
                        0.08 + frac * 0.24
                    } else {
                        0.06 + frac * 0.20
                    }
                } else {
                    0.
                };
                week = week.child(
                    div()
                        .id(("jump-day", usize::from(d)))
                        .debug_selector(move || format!("jump-day-{year}-{month:02}-{d:02}"))
                        .flex_1()
                        .h(px(cell_h))
                        .rounded(px(theme::radius::SM))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(enabled, |el| el.cursor_pointer())
                        .when(active, |el| {
                            el.bg(lit_bg).border_1().border_color(waters.lit)
                        })
                        .when(!active && plays > 0, |el| {
                            el.bg(Rgba {
                                a: fill_alpha,
                                ..waters.lit
                            })
                            .hover(theme::hovered_on_fill)
                            .active(theme::pressed)
                        })
                        .when(!active && plays == 0, |el| el.bg(cell_rest).opacity(0.45))
                        .when(enabled, |el| {
                            el.on_click(cx.listener(move |page, _, _, cx| {
                                page.choose_period(HistoryPeriod::Day(year, month, d), cx);
                            }))
                        })
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(if active || plays > 0 {
                                    theme::text::WEIGHT_SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .font_features(crate::bar::tabular())
                                .text_color(if active {
                                    waters.lit
                                } else if plays > 0 {
                                    theme::ink()
                                } else {
                                    theme::faint()
                                })
                                .child(d.to_string()),
                        ),
                );
            }
        }
        slot += 1;
        weeks = weeks.child(week);
    }

    div()
        .id("jump-day-scroll")
        .max_h(px(max_h))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(theme::space::SM))
        .child(nav)
        .child(dow_row)
        .child(weeks)
        .into_any_element()
}

type ClickCb = Box<dyn Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App)>;

fn stepper_row(
    prev_id: &'static str,
    next_id: &'static str,
    title: String,
    can_prev: bool,
    can_next: bool,
    on_prev: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    on_next: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> gpui::Div {
    let nav_btn = |id: &'static str, ic_name: &'static str, enabled: bool, handler: ClickCb| {
        div()
            .id(id)
            .size(px(26.))
            .rounded(px(theme::radius::SM))
            .flex()
            .items_center()
            .justify_center()
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(theme::hovered_on_fill)
                    .active(theme::pressed)
                    .on_click(move |ev, w, cx| handler(ev, w, cx))
            })
            .when(!enabled, |el| el.opacity(0.3))
            .child(icon(ic_name, 12., theme::ink()))
    };
    div()
        .flex()
        .items_center()
        .justify_between()
        .child(nav_btn(prev_id, "back", can_prev, Box::new(on_prev)))
        .child(
            div()
                .text_size(px(theme::text::CONTROL))
                .font_weight(theme::text::WEIGHT_SEMIBOLD)
                .font_features(crate::bar::tabular())
                .text_color(theme::ink())
                .child(title),
        )
        .child(nav_btn(next_id, "forward", can_next, Box::new(on_next)))
}
