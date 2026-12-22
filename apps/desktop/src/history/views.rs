//! Header contents, river legend, music lists, and time lists for History
//! ("History tab and Lean back" in docs/internals/desktop.md).

use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Bounds, Context, Corners, Div, FontWeight, InteractiveElement, IntoElement,
    ObjectFit, ParentElement, Rgba, SharedString, Stateful, StatefulInteractiveElement, Styled,
    StyledImage, canvas, div, fill, img, linear_color_stop, linear_gradient, point, px, size,
};
use ritornel_contract::{
    Heard, HeardAlbum, HeardArtist, HeardSong, HistorySessionPlay, HistorySpan, Id,
    NeighborDirection, NeighborSong,
};
use ritornel_ui::InteractiveExt as _;

use super::feed::{DayFeed, FeedDir, FeedItem, GapTarget};
use super::flow::{
    CalendarDate, CalendarStream, DayRow, FULL_WEEKDAYS, Month, MonthRow, RiverPalette,
    SubjectLayer, format_date_span, format_day_time_range, format_local_time,
    group_month_days_layered, group_span_years, group_year_months_layered, weekday_of,
    year_daily_counts,
};
use super::latest::render_latest_plays;
use super::{
    COLLAPSED_LIMIT, ChosenMusic, EXPANDED_LIMIT, HistoryLens, HistoryPage, HistoryWhat,
    HistoryWhen, ListError, ListKind, ProblemSource, SectionList, Slot, SpanError, SubjectCrumb,
    THUMB_PX, ViewSnapshot, WhatKind,
};
use crate::covers::ImageCache;
use crate::icons::icon;
use crate::layout::Style as WallStyle;
use crate::library_header::{
    CHIP_GAP, CHIP_HEIGHT, DISPLAY_FONT, TERMS, term_remove, terms_row, tint, tinted_text,
};
use crate::theme;
use crate::words::{plural, thousands};

/// Height of the chip row when narrow layouts (`< 535pt`) stack time above music/search.
pub(super) const TERMS_TWO_ROWS: f32 = 72.;
/// Width below which the chip row folds into two rows.
pub(super) const NARROW_CHIPS: f32 = 535.;

/// Horizontal gap between side-by-side list columns.
const COL_GAP: f32 = 44.;
/// Vertical gap between stacked list sections.
const ROW_GAP: f32 = 26.;
/// Minimum content width for 3 music lists side by side (`3 * 395 + 2 * 44`).
const THREE_COLS: f32 = 1273.;
/// Minimum content width for 2 music lists side by side (`2 * 395 + 44`).
const TWO_COLS: f32 = 834.;
/// Minimum content width for 2-column time rows.
const TIME_TWO_COLS: f32 = 1300.;
/// Minimum page width at which the All-time `Latest plays` rail sits beside the lists.
const LATEST_RAIL_MIN_WIDTH: f32 = 1020.;
/// Stacked `Latest plays` height budget below `LATEST_RAIL_MIN_WIDTH`.
const LATEST_STACKED_BUDGET: f32 = 560.;
/// Minimum page width at which the month waveform shows the year's 11 closed
/// months beside the open month.
const ROOMY_DAYS: f32 = 960.;
/// Height of the waveform bar plot inside `#days`.
const WAVE_HEIGHT: f32 = 58.;
/// Total height of one month or day slot inside `#days`.
const DAY_SLOT_HEIGHT: f32 = 78.;
/// Outer height of the pinned `#days` strip inside the compact Day header
/// (`DAY_SLOT_HEIGHT` 78 + 6 top + 4 bottom + 2 border + 12 bottom padding = 102pt).
pub(super) const PINNED_STRIP_HEIGHT: f32 = DAY_SLOT_HEIGHT + 24.;
/// Small 32pt square cover thumbnail size inside Day play rows.
const PLAY_THUMB_SIZE: f32 = 32.;

/// Quiet pending facts shown beside `History` while a newly chosen time is loading.
pub(super) fn render_pending_facts(width: f32) -> AnyElement {
    let text_size = if width < 700. { 12. } else { 13. };
    div()
        .debug_selector(|| "history-facts-pending".into())
        .text_size(px(text_size))
        .line_height(px(18.))
        .text_color(theme::faint())
        .whitespace_nowrap()
        .child("Loading…")
        .into_any_element()
}

/// Notice shown in place of the page's contents when the hub is too old for its reads.
pub(super) fn render_older_hub_notice(gutter: f32) -> Div {
    div().px(px(gutter)).pt(px(22.)).child(
        div()
            .debug_selector(|| "history-hub-too-old".into())
            .max_w(px(680.))
            .px(px(14.))
            .py(px(12.))
            .rounded(px(theme::radius::CARD_SM))
            .bg(theme::fill())
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .text_size(px(theme::text::NOTICE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::ink())
                    .child("A newer hub is needed for the full history."),
            )
            .child(
                div()
                    .text_size(px(theme::text::NOTICE))
                    .text_color(theme::dim())
                    .child("Update the hub to see your listening history."),
            ),
    )
}

/// Facts shown beside the `History` title in the header (kept visible when folded).
pub(super) fn render_facts(
    what: &HistoryWhat,
    when: HistoryWhen,
    span: &HistorySpan,
    calendar: Option<&Arc<CalendarStream>>,
    width: f32,
) -> AnyElement {
    let text_size = if width < 700. { 12. } else { 13. };
    let base = div()
        .flex()
        .items_center()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_size(px(text_size))
        .line_height(px(18.))
        .font_features(crate::bar::tabular())
        .text_color(theme::dim());

    if span.plays == 0 {
        let empty = match when.in_period() {
            None => "No plays".to_owned(),
            Some(period) => format!("No plays {period}"),
        };
        return base.child(empty).into_any_element();
    }

    let mut rest = String::new();
    if span.days > 0 {
        rest.push_str(" · ");
        rest.push_str(&plural(span.days, "day"));
    }
    if when == HistoryWhen::AllTime && *what == HistoryWhat::All {
        let range = format_date_span(
            span.first_played_date.as_deref(),
            span.last_played_date.as_deref(),
        )
        .or_else(|| calendar.map(|cal| cal.span_label.clone()));
        if let Some(range) = range {
            rest.push_str(" · ");
            rest.push_str(&range);
        }
    }

    base.child(
        div()
            .flex_none()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::ink())
            .child(plural(span.plays, "play")),
    )
    .when(!rest.is_empty(), |row| {
        row.child(div().min_w_0().truncate().child(rest))
    })
    .into_any_element()
}

/// Authoritative day facts from the year span's `by: day` bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DayBucketFacts {
    pub plays: u64,
    pub first_played_at_ms: Option<i64>,
    pub first_utc_offset_minutes: Option<i32>,
    pub last_played_at_ms: Option<i64>,
    pub last_utc_offset_minutes: Option<i32>,
}

/// Compact Day header facts: `{N} plays · {first} – {last}` (or `No plays`).
/// Returns `None` when the year span is absent or failed so the header never
/// states counts or time bounds guessed from partial loaded sessions.
pub(super) fn render_day_facts(
    what: &HistoryWhat,
    date: CalendarDate,
    facts: Option<DayBucketFacts>,
    hour12: bool,
    width: f32,
) -> Option<AnyElement> {
    let facts = facts?;
    let text_size = if width < 700. { 12. } else { 13. };
    let base = div()
        .flex()
        .items_center()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_size(px(text_size))
        .line_height(px(18.))
        .font_features(crate::bar::tabular())
        .text_color(theme::dim());

    if facts.plays == 0 {
        let msg = if *what == HistoryWhat::All {
            "No plays".to_owned()
        } else {
            format!(
                "No plays on {} {}, {}",
                date.month.full_name(),
                date.day(),
                date.year
            )
        };
        return Some(base.child(msg).into_any_element());
    }

    let time_range = day_facts_time_range(facts, hour12);

    Some(
        base.child(
            div()
                .flex_none()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::ink())
                .child(plural(facts.plays, "play")),
        )
        .when_some(time_range, |row, range| {
            row.child(
                div()
                    .debug_selector(|| "history-day-facts-time".into())
                    .min_w_0()
                    .truncate()
                    .child(format!(" · {range}")),
            )
        })
        .into_any_element(),
    )
}

pub(super) fn day_facts_time_range(facts: DayBucketFacts, hour12: bool) -> Option<String> {
    if facts.plays == 0 {
        return None;
    }
    let range = format_day_time_range(
        facts.first_played_at_ms,
        facts.first_utc_offset_minutes,
        facts.last_played_at_ms,
        facts.last_utc_offset_minutes,
        hour12,
    );
    (!range.is_empty()).then_some(range)
}

/// Time chip, music chip, and inline finder row supplied as the Library header's inline panel.
pub(super) fn render_chips_panel(
    what: &HistoryWhat,
    when: HistoryWhen,
    step_enabled: (bool, bool),
    finder: (AnyElement, bool),
    thumbs: &mut ImageCache,
    layout: (f32, f32),
    cx: &Context<HistoryPage>,
) -> AnyElement {
    let (finder_chip, finder_open) = finder;
    let (width, edge) = layout;
    let time_chip = render_time_chip(when, step_enabled, cx);
    let hide_pic = width < 600.;
    let music_chip = if finder_open {
        None
    } else {
        what.chosen()
            .map(|chosen| render_music_chip(chosen, hide_pic, thumbs, cx))
    };

    if width < NARROW_CHIPS {
        let mut second = div()
            .h(px(CHIP_HEIGHT))
            .w_full()
            .flex()
            .items_center()
            .gap(px(4.));
        if let Some(music) = music_chip {
            second = second.child(div().min_w_0().flex_shrink(1.).child(music));
        }
        second = second.child(finder_chip);
        return div()
            .h(px(TERMS_TWO_ROWS))
            .px(px(edge))
            .pb(px(10.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .h(px(CHIP_HEIGHT))
                    .flex()
                    .items_center()
                    .child(time_chip),
            )
            .child(second)
            .into_any_element();
    }

    let gap = if width < 600. { 4. } else { CHIP_GAP };
    terms_row(edge)
        .h(px(TERMS))
        .pb(px(10.))
        .gap(px(gap))
        .child(time_chip)
        .when_some(music_chip, |row, music| {
            row.child(div().min_w_0().flex_shrink(1.).child(music))
        })
        .child(finder_chip)
        .into_any_element()
}

fn render_time_chip(
    when: HistoryWhen,
    (earlier, later): (bool, bool),
    cx: &Context<HistoryPage>,
) -> AnyElement {
    let step_btn = |id: &'static str, glyph: &'static str, label: &'static str, dir: i32| {
        let enabled = if dir < 0 { earlier } else { later };
        crate::button::icon_button(id, glyph, label)
            .tooltip(label)
            .variant(crate::button::IconVariant::Subtle)
            .dimensions(22., 24.)
            .icon_size(13.)
            .radius(theme::radius::SM)
            .icon_color(tinted_text())
            .hover_bg(theme::fill2())
            .disabled(!enabled)
            .on_click(cx.listener(move |page, _, _, cx| page.step_when(dir, cx)))
    };
    let active_shell = |id: &'static str, sel: &'static str| {
        div()
            .id(id)
            .debug_selector(move || sel.to_owned())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .h(px(CHIP_HEIGHT))
            .pl(px(5.))
            .pr(px(2.))
            .rounded(px(7.))
            .bg(tint())
            .text_color(tinted_text())
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .child(step_btn("history-step-earlier", "back", "Earlier", -1))
                    .child(step_btn("history-step-later", "forward", "Later", 1)),
            )
    };
    let clear_btn = || {
        term_remove("history-time-clear", "All time", "All time").on_click(cx.listener(
            |page, _, _, cx| {
                page.choose_when(HistoryWhen::AllTime, cx);
            },
        ))
    };

    match when {
        HistoryWhen::AllTime => div()
            .id("history-time-all")
            .debug_selector(|| "history-time-all".into())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .h(px(CHIP_HEIGHT))
            .px(px(8.))
            .rounded(px(7.))
            .bg(theme::fill())
            .text_color(theme::dim())
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .child(icon("calendar", 13., theme::dim()))
            .child("All time")
            .into_any_element(),
        HistoryWhen::Year(year) => active_shell("history-time-year", "history-time-year")
            .child(
                div()
                    .font_features(crate::bar::tabular())
                    .child(year.to_string()),
            )
            .child(clear_btn())
            .into_any_element(),
        HistoryWhen::Month(year, month) => {
            let year_label = year.to_string();
            active_shell("history-time-month", "history-time-month")
                .child(
                    div()
                        .id("history-time-year-crumb")
                        .debug_selector(|| "history-time-year-crumb".into())
                        .keyboard_button(year_label.clone(), theme::focus_ring())
                        .tooltip(move |_, cx| {
                            ritornel_ui::button::tooltip_view(year.to_string(), cx)
                        })
                        .font_features(crate::bar::tabular())
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.choose_when(HistoryWhen::Year(year), cx);
                        }))
                        .child(year_label),
                )
                .child(div().flex_none().opacity(0.65).child("›"))
                .child(month.full_name())
                .child(clear_btn())
                .into_any_element()
        }
        HistoryWhen::Day(date) => {
            let year = date.year;
            let month = date.month;
            let year_label = year.to_string();
            let month_label = month.full_name().to_owned();
            active_shell("history-time-day", "history-time-day")
                .child(
                    div()
                        .id("history-time-year-crumb")
                        .debug_selector(|| "history-time-year-crumb".into())
                        .keyboard_button(year_label.clone(), theme::focus_ring())
                        .tooltip(move |_, cx| {
                            ritornel_ui::button::tooltip_view(year.to_string(), cx)
                        })
                        .font_features(crate::bar::tabular())
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.choose_when(HistoryWhen::Year(year), cx);
                        }))
                        .child(year_label),
                )
                .child(div().flex_none().opacity(0.65).child("›"))
                .child(
                    div()
                        .id("history-time-month-crumb")
                        .debug_selector(|| "history-time-month-crumb".into())
                        .keyboard_button(month_label.clone(), theme::focus_ring())
                        .tooltip(move |_, cx| {
                            ritornel_ui::button::tooltip_view(month.full_name(), cx)
                        })
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.choose_when(HistoryWhen::Month(year, month), cx);
                        }))
                        .child(month_label),
                )
                .child(div().flex_none().opacity(0.65).child("›"))
                .child(date.chip_label())
                .child(clear_btn())
                .into_any_element()
        }
    }
}

fn render_music_chip(
    chosen: &ChosenMusic,
    hide_pic: bool,
    thumbs: &mut ImageCache,
    cx: &Context<HistoryPage>,
) -> AnyElement {
    let round = chosen.kind() == WhatKind::Artist;
    let seed = chosen
        .album
        .as_ref()
        .map(|a| a.name.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&chosen.name);
    let pic = (!hide_pic).then(|| {
        small_pic(
            thumbs,
            chosen.image_id.map(Id::from),
            seed,
            round,
            20.,
            THUMB_PX,
        )
    });
    let ink = tinted_text();
    let crumb_btn = |id: &'static str, crumb: SubjectCrumb| {
        let label = crumb.name.clone();
        let tip = label.clone();
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .keyboard_button(label.clone(), theme::focus_ring())
            .tooltip(move |_, cx| ritornel_ui::button::tooltip_view(&tip, cx))
            .min_w_0()
            .max_w(px(180.))
            .truncate()
            .cursor_pointer()
            .hover(|s| s.underline())
            .on_click(cx.listener(move |page, _, _, cx| {
                page.choose_crumb(&crumb, cx);
            }))
            .child(label)
    };
    let sep = || div().flex_none().opacity(0.65).child("›");
    let title = chosen.name.clone();
    let title_tip = title.clone();

    div()
        .id("history-music-chip")
        .debug_selector(|| "history-music-chip".into())
        .flex()
        .items_center()
        .min_w_0()
        .max_w_full()
        .gap(px(if hide_pic { 4. } else { 6. }))
        .h(px(CHIP_HEIGHT))
        .pl(px(5.))
        .pr(px(2.))
        .rounded(px(7.))
        .bg(tint())
        .text_color(ink)
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .children(pic)
        .when_some(
            chosen.artist.clone().filter(|a| !a.name.is_empty()),
            |chip, artist| {
                chip.child(crumb_btn("history-chip-artist", artist))
                    .child(sep())
            },
        )
        .when_some(
            chosen.album.clone().filter(|a| !a.name.is_empty()),
            |chip, album| {
                chip.child(crumb_btn("history-chip-album", album))
                    .child(sep())
            },
        )
        .child(
            div()
                .id("history-chip-current")
                .min_w_0()
                .truncate()
                .tooltip(move |_, cx| ritornel_ui::button::tooltip_view(&title_tip, cx))
                .child(title),
        )
        .child(
            term_remove("history-music-clear", "All music", "All music").on_click(cx.listener(
                |page, _, _, cx| {
                    page.choose_what(HistoryWhat::All, false, cx);
                },
            )),
        )
        .into_any_element()
}

/// Inputs for the month/day daily waveform strip (`#days`).
pub(super) struct MonthStripCtx<'a> {
    pub year: i32,
    pub month: Month,
    pub selected_day: Option<u32>,
    pub head_at: Option<f32>,
    pub pinned: bool,
    pub span: &'a HistorySpan,
    pub year_span: &'a HistorySpan,
    pub river_layers: &'a [SubjectLayer],
    pub cohort_years: &'a [i32],
    pub palette: &'a RiverPalette,
    pub width: f32,
    pub content: f32,
    pub gutter: f32,
}

/// Pure daily bar heights for `#days`, scaled strictly to the parent year's
/// busiest day so strip geometry depends only on `(what, when)`.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct MonthStripGeometry {
    pub max_day_plays: f32,
    pub open_days: Vec<(u64, Vec<u64>, Option<f32>)>,
    pub year_months: [Vec<(u64, Option<f32>)>; 12],
}

pub(super) fn month_strip_geometry(
    year: i32,
    month: Month,
    span: &HistorySpan,
    year_span: &HistorySpan,
    river_layers: &[SubjectLayer],
    cohort_years: &[i32],
) -> MonthStripGeometry {
    let dim = month.days_in(year);
    let mut raw_open: Vec<(u64, Vec<u64>)> = vec![(0, Vec::new()); dim];
    for row in group_month_days_layered(year, month, span, river_layers, cohort_years) {
        if let Some(slot) = raw_open.get_mut(row.day as usize - 1) {
            *slot = (row.plays, row.layers);
        }
    }
    let year_daily = year_daily_counts(year, year_span);

    let mut max_day_plays = 1.0f32;
    for (plays, _) in &raw_open {
        max_day_plays = max_day_plays.max(*plays as f32);
    }
    for month_days in &year_daily {
        for &plays in month_days {
            max_day_plays = max_day_plays.max(plays as f32);
        }
    }
    let bar_h = |plays: u64| {
        (plays > 0).then(|| ((plays as f32 / max_day_plays).sqrt() * (WAVE_HEIGHT - 4.)).max(3.))
    };
    let open_days = raw_open
        .into_iter()
        .map(|(plays, layers)| (plays, layers, bar_h(plays)))
        .collect();
    let year_months = year_daily.map(|days| days.into_iter().map(|p| (p, bar_h(p))).collect());
    MonthStripGeometry {
        max_day_plays,
        open_days,
        year_months,
    }
}

/// Quiet fixed-height placeholder shown while a month's daily or parent-year span is loading.
pub(super) fn render_month_strip_placeholder(gutter: f32, pinned: bool) -> Div {
    let outer = if pinned {
        div().px(px(gutter)).pb(px(12.))
    } else {
        div().px(px(gutter)).pt(px(16.))
    };
    outer.child(
        div()
            .debug_selector(|| "history-month-strip-placeholder".into())
            .w_full()
            .h(px(DAY_SLOT_HEIGHT + 12.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme::line())
            .bg(theme::fill()),
    )
}

/// Quiet error notice shown in place of `#days` if the parent-year daily span
/// (or the river at Day) could not be read.
pub(super) fn render_month_strip_failed(
    problem: &crate::problem::Problem,
    river_retry: Option<ProblemSource>,
    gutter: f32,
    pinned: bool,
    cx: &Context<HistoryPage>,
) -> Div {
    let outer = if pinned {
        div().px(px(gutter)).pb(px(12.))
    } else {
        div().px(px(gutter)).pt(px(16.))
    };
    let notice = match river_retry {
        Some(source) => problem.notice(
            "Your history could not be read.",
            cx.listener(move |page, _, _, cx| page.retry_problem(source, cx)),
        ),
        None => problem.notice(
            "Could not load the year's daily activity.",
            cx.listener(|page, _, _, cx| page.retry_year_span(cx)),
        ),
    };
    outer.child(
        div()
            .debug_selector(|| "history-month-strip-notice".into())
            .when(pinned, |box_el| {
                box_el.h(px(DAY_SLOT_HEIGHT + 12.)).flex().items_center()
            })
            .child(notice),
    )
}

struct DayCellStyle {
    bar_w: f32,
    bar_radius: f32,
    label_size: f32,
    hide_label: bool,
    selected: bool,
    head_at: Option<f32>,
}

fn strip_day_cell(
    date: (i32, Month, u32),
    plays: u64,
    layers: &[u64],
    bar_h: Option<f32>,
    style: DayCellStyle,
    palette: &RiverPalette,
) -> (Stateful<Div>, String) {
    let (year, month, day) = date;
    let weekday = weekday_of(year, month, day);
    let weekend = weekday == 0 || weekday == 6;
    let day_name = FULL_WEEKDAYS.get(weekday).copied().unwrap_or_default();
    let detail = if plays > 0 {
        plural(plays, "play")
    } else {
        "No plays".to_owned()
    };
    let tip = format!("{day_name} {day} · {detail}");
    let bar = bar_h.map(|h| {
        let has_split = layers.len() > 1 && layers.iter().any(|&v| v > 0);
        if has_split {
            let sum: u64 = layers.iter().sum();
            let segs = layers
                .iter()
                .enumerate()
                .filter(|&(_, &q)| q > 0)
                .map(|(k, &q)| {
                    let color = palette.bands.get(k).copied().unwrap_or(palette.chart);
                    let seg_h = (h * q as f32 / sum.max(1) as f32).max(1.);
                    div().w_full().h(px(seg_h)).bg(color)
                });
            div()
                .w(px(style.bar_w))
                .h(px(h))
                .rounded(px(style.bar_radius))
                .overflow_hidden()
                .flex()
                .flex_col()
                .children(segs)
        } else {
            div()
                .w(px(style.bar_w))
                .h(px(h))
                .rounded(px(style.bar_radius))
                .bg(palette.chart)
        }
    });
    let label_color = if style.selected {
        tinted_text()
    } else if weekend {
        theme::faint()
    } else {
        theme::dim()
    };
    let sel = format!("history-strip-day-{day}");
    let tip_for_hover = tip.clone();
    let mut wave_box = div()
        .relative()
        .w_full()
        .h(px(WAVE_HEIGHT))
        .flex()
        .items_center()
        .justify_center()
        .children(bar);
    if style.selected
        && plays > 0
        && let Some(frac) = style.head_at
    {
        let accent = theme::acc();
        wave_box = wave_box.child(
            div()
                .debug_selector(|| "history-strip-playhead".into())
                .absolute()
                .inset_0()
                .child(
                    canvas(
                        |_, _, _| {},
                        move |bounds: Bounds<_>, (), window, _| {
                            let w = f32::from(bounds.size.width);
                            let x =
                                bounds.origin.x + px((w * frac).clamp(1., (w - 1.).max(1.)) - 1.);
                            let rect = Bounds::new(
                                point(x, bounds.origin.y),
                                size(px(2.), bounds.size.height),
                            );
                            window
                                .paint_quad(fill(rect, accent).corner_radii(Corners::all(px(1.))));
                        },
                    )
                    .size_full(),
                ),
        );
    }

    let clickable = plays > 0 || style.selected;
    let mut cell = div()
        .id(("history-strip-day", day as usize))
        .debug_selector(move || sel.clone())
        .relative()
        .flex_1()
        .min_w_0()
        .h_full()
        .rounded(px(5.))
        .flex()
        .flex_col()
        .items_center()
        .tooltip(move |_, cx| ritornel_ui::button::tooltip_view(&tip_for_hover, cx))
        .child(wave_box)
        .child(
            div()
                .h(px(DAY_SLOT_HEIGHT - WAVE_HEIGHT))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(style.label_size))
                .font_features(crate::bar::tabular())
                .text_color(label_color)
                .when(style.hide_label && !style.selected, |el| el.opacity(0.))
                .child(day.to_string()),
        );
    if style.selected {
        let on_bg = theme::mix(theme::bg(), theme::acc(), 0.14);
        cell = cell.bg(on_bg).child(
            div()
                .debug_selector(|| "history-strip-day-on".into())
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .h(px(2.))
                .bg(theme::acc()),
        );
    }
    if clickable {
        cell = cell
            .keyboard_button(tip.clone(), theme::focus_ring())
            .cursor_pointer()
            .hover(theme::hovered)
            .active(theme::pressed);
    } else {
        cell = cell.opacity(0.55);
    }
    (cell, tip)
}

/// Renders the month/day daily waveform strip: at wide widths (`>= 960pt`) the
/// year's eleven closed months sit beside the opened month's daily bars; on
/// narrower widths only the opened month's daily bars are shown.
///
/// All bars scale to the parent year's busiest day. Active day cells open that
/// day (or return to the month when clicking the already-selected day); closed
/// months with plays open that month at Month level, or its first active day at
/// Day level; zero-play cells stay dimmed and inert.
pub(super) fn render_month_strip(ctx: MonthStripCtx<'_>, cx: &Context<HistoryPage>) -> Div {
    let geom = month_strip_geometry(
        ctx.year,
        ctx.month,
        ctx.span,
        ctx.year_span,
        ctx.river_layers,
        ctx.cohort_years,
    );
    let dim = geom.open_days.len();
    let roomy = ctx.width >= ROOMY_DAYS;
    let narrow_chips = ctx.width < NARROW_CHIPS;
    let compact_days = ctx.width < 600.;
    let pad_x = if narrow_chips { 2. } else { 6. };
    let inner_w = (ctx.content - 2. * pad_x).max(160.);
    let open_w = if roomy {
        (inner_w - 22.) * (dim as f32 / (dim as f32 + 11. * 1.6))
    } else {
        inner_w
    };
    let day_gap = if compact_days { 0. } else { 2. };
    let day_w = ((open_w - 6. - day_gap * dim.saturating_sub(1) as f32) / dim as f32).max(4.);
    let bar_w = (day_w - 4.).clamp(2., 16.);
    let bar_radius = (bar_w / 2.).min(3.);
    let label_size = if compact_days { 10. } else { 12. };

    let mut row = div().w_full().flex().items_center().gap(px(2.));

    for target_month in Month::all() {
        let j = target_month.index();
        if target_month == ctx.month {
            let mut open_box = div()
                .debug_selector(|| "history-month-open-strip".into())
                .flex()
                .items_stretch()
                .gap(px(day_gap))
                .flex_grow(dim as f32)
                .flex_basis(px(0.))
                .min_w_0()
                .h(px(DAY_SLOT_HEIGHT))
                .px(px(3.))
                .rounded(px(6.))
                .bg(theme::fill());

            for (idx, (plays, layers, bar_h)) in geom.open_days.iter().enumerate() {
                let day = idx as u32 + 1;
                let selected = ctx.selected_day == Some(day);
                let style = DayCellStyle {
                    bar_w,
                    bar_radius,
                    label_size,
                    hide_label: narrow_chips && day.is_multiple_of(2),
                    selected,
                    head_at: selected.then_some(ctx.head_at).flatten(),
                };
                let (mut cell, _) = strip_day_cell(
                    (ctx.year, ctx.month, day),
                    *plays,
                    layers,
                    *bar_h,
                    style,
                    ctx.palette,
                );
                if *plays > 0 || selected {
                    let year = ctx.year;
                    let month = ctx.month;
                    let target = if selected {
                        HistoryWhen::Month(year, month)
                    } else if let Some(d) = CalendarDate::new(year, month, day) {
                        HistoryWhen::Day(d)
                    } else {
                        HistoryWhen::Month(year, month)
                    };
                    cell = cell.on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_when(target, cx);
                    }));
                }
                open_box = open_box.child(cell);
            }
            row = row.child(open_box);
        } else if roomy {
            let closed_days = geom.year_months.get(j).cloned().unwrap_or_default();
            let plays: u64 = closed_days.iter().map(|(p, _)| *p).sum();
            let first_active_day = closed_days
                .iter()
                .position(|(p, _)| *p > 0)
                .map(|idx| idx as u32 + 1);
            let detail = if plays > 0 {
                plural(plays, "play")
            } else {
                "No plays".to_owned()
            };
            let tip = format!("{} {} · {detail}", target_month.full_name(), ctx.year);
            let ink = Rgba {
                a: 0.5,
                ..ctx.palette.chart
            };
            let wave = canvas(
                |_, _, _| {},
                move |bounds: Bounds<_>, (), window, _| {
                    let w = f32::from(bounds.size.width);
                    let mid = f32::from(bounds.origin.y) + WAVE_HEIGHT / 2.;
                    let count = closed_days.len().max(1) as f32;
                    let slot = w / count;
                    let bw = (slot - 0.6).max(1.);
                    let rad = (bw / 2.).min(1.);
                    for (d, &(_, bar_h)) in closed_days.iter().enumerate() {
                        let Some(h) = bar_h else {
                            continue;
                        };
                        let rect = Bounds::new(
                            point(bounds.origin.x + px(d as f32 * slot), px(mid - h / 2.)),
                            size(px(bw), px(h)),
                        );
                        window.paint_quad(fill(rect, ink).corner_radii(Corners::all(px(rad))));
                    }
                },
            )
            .w_full()
            .h(px(WAVE_HEIGHT));

            let year = ctx.year;
            let sel = format!("history-strip-month-{year}-{:02}", target_month.number());
            let mut slot = div()
                .id(("history-strip-month", j))
                .debug_selector(move || sel.clone())
                .flex_grow(1.6)
                .flex_basis(px(0.))
                .min_w_0()
                .h(px(DAY_SLOT_HEIGHT))
                .rounded(px(5.))
                .flex()
                .flex_col()
                .items_center()
                .child(wave)
                .child(
                    div()
                        .h(px(DAY_SLOT_HEIGHT - WAVE_HEIGHT))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .font_features(crate::bar::tabular())
                        .text_color(theme::dim())
                        .child(target_month.short_name()),
                );
            if plays > 0 {
                let label = tip.clone();
                let target = if ctx.selected_day.is_some()
                    && let Some(d) =
                        first_active_day.and_then(|day| CalendarDate::new(year, target_month, day))
                {
                    HistoryWhen::Day(d)
                } else {
                    HistoryWhen::Month(year, target_month)
                };
                slot = slot
                    .keyboard_button(label, theme::focus_ring())
                    .tooltip(move |_, cx| ritornel_ui::button::tooltip_view(&tip, cx))
                    .cursor_pointer()
                    .hover(theme::hovered)
                    .active(theme::pressed)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_when(target, cx);
                    }));
            } else {
                slot = slot
                    .opacity(0.55)
                    .tooltip(move |_, cx| ritornel_ui::button::tooltip_view(&tip, cx));
            }
            row = row.child(slot);
        }
    }

    let outer = if ctx.pinned {
        div().px(px(ctx.gutter)).pb(px(12.))
    } else {
        div().px(px(ctx.gutter)).pt(px(16.))
    };
    outer.child(
        div()
            .id("history-month-strip")
            .debug_selector(|| "history-month-strip".into())
            .role(gpui::Role::Region)
            .aria_label("Daily listening waveform")
            .relative()
            .w_full()
            .px(px(pad_x))
            .pt(px(6.))
            .pb(px(4.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme::line())
            .child(
                div()
                    .absolute()
                    .left(px(pad_x))
                    .right(px(pad_x))
                    .top(px(6. + WAVE_HEIGHT / 2.))
                    .h(px(1.))
                    .bg(theme::line()),
            )
            .child(row),
    )
}

/// Colour ramp key beneath the all-music river, or clickable album legend beneath
/// a multi-album artist river.
pub(super) fn render_river_legend(
    what: &HistoryWhat,
    cal: &CalendarStream,
    palette: &RiverPalette,
    cx: &Context<HistoryPage>,
) -> Option<Div> {
    if *what == HistoryWhat::All {
        let stride = if palette.bands.len() > 12 { 2 } else { 1 };
        let swatches = palette
            .bands
            .iter()
            .enumerate()
            .filter(|(k, _)| k % stride == 0)
            .map(|(_, &color)| div().w(px(7.)).h(px(9.)).bg(color));
        return Some(
            div()
                .mt(px(4.))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .text_size(px(12.5))
                .line_height(px(18.))
                .text_color(theme::faint())
                .font_features(crate::bar::tabular())
                .child(format!("Artist first played {}", cal.first_year))
                .child(div().flex().items_center().children(swatches))
                .when(cal.last_year > cal.first_year, |row| {
                    row.child(cal.last_year.to_string())
                }),
        );
    }

    if cal.layers.len() <= 1 {
        return None;
    }

    let items = cal.layers.iter().enumerate().map(|(idx, layer)| {
        let swatch = palette.bands.get(idx).copied().unwrap_or(palette.chart);
        let box_el = div().flex_none().size(px(9.)).rounded(px(2.)).bg(swatch);
        match &layer.series {
            Some(series) if series.subject.is_some() => {
                let label = series.name.clone();
                let series = series.clone();
                let id = SharedString::from(format!("history-legend-{idx}"));
                div()
                    .id(id)
                    .keyboard_button(label.clone(), theme::focus_ring())
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .hover(theme::hovered_ink)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_legend_series(&series, cx);
                    }))
                    .child(box_el)
                    .child(label)
                    .into_any_element()
            }
            Some(series) => div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(box_el)
                .child(series.name.clone())
                .into_any_element(),
            None => div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(box_el)
                .child("Everything else")
                .into_any_element(),
        }
    });

    Some(
        div()
            .debug_selector(|| "history-subject-legend".into())
            .mt(px(4.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(16.))
            .gap_y(px(4.))
            .text_size(px(12.5))
            .line_height(px(18.))
            .text_color(theme::faint())
            .children(items),
    )
}

/// Renders the music lists and time list below the river for the current view snapshot.
pub(super) fn render_body(
    page: &mut HistoryPage,
    view: &Arc<ViewSnapshot>,
    calendar: Option<&Arc<CalendarStream>>,
    palette: &RiverPalette,
    content: f32,
    gutter: f32,
    cx: &mut Context<HistoryPage>,
) -> Div {
    let span_matches = view.what == page.what && view.when == page.when;
    if span_matches && matches!(view.span, Slot::Failed(SpanError::NotFound)) {
        return render_subject_gone(&page.what, gutter, cx);
    }
    if span_matches
        && let Slot::Ready(span) = &view.span
        && span.plays == 0
    {
        return div().px(px(gutter)).pt(px(22.)).child(
            div()
                .debug_selector(|| "history-empty-period".into())
                .py(px(18.))
                .text_size(px(theme::text::BODY))
                .text_color(theme::dim())
                .child(empty_period_message(&page.what, page.when)),
        );
    }

    let kind = page.what.kind();
    let lens = page.lens;
    let lists_match = view.matches(&page.what, page.when, lens);
    let current_album = page
        .what
        .chosen()
        .filter(|c| c.kind() == WhatKind::Album)
        .cloned();

    let show_latest = page.when == HistoryWhen::AllTime && !page.hub_too_old();
    let has_river_notice = page.has_river_problem();
    let has_latest_rail = show_latest
        && (page
            .latest_for_current()
            .is_some_and(|s| !s.sessions.is_empty())
            || (page.latest_problem().is_some() && !has_river_notice)
            || page.latest_loading());
    let wide_latest = has_latest_rail && page.last_width >= LATEST_RAIL_MIN_WIDTH;
    let rail_w = (content * 0.27).clamp(300., 440.);
    let left_w = if wide_latest {
        (content - rail_w - COL_GAP).max(320.)
    } else {
        content
    };

    let when = page.when;
    let has_lens_bar = kind != WhatKind::Song && !HistoryLens::for_when(when, false).is_empty();
    let music_section = {
        let grid = match kind {
            WhatKind::Song if when == HistoryWhen::AllTime => {
                let next = render_neighbor_list(NeighborDirection::Next, page, cx);
                let before = render_neighbor_list(NeighborDirection::Previous, page, cx);
                Some(if left_w >= TWO_COLS {
                    div()
                        .flex()
                        .items_start()
                        .gap(px(COL_GAP))
                        .child(next.flex_1().min_w_0())
                        .child(before.flex_1().min_w_0())
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(ROW_GAP))
                        .child(next)
                        .child(before)
                })
            }
            WhatKind::Song => None,
            WhatKind::All => {
                let two_row_songs = (TWO_COLS..THREE_COLS).contains(&left_w);
                let artists = render_music_list(
                    ListKind::Artists,
                    page,
                    view,
                    lists_match,
                    false,
                    current_album.as_deref(),
                    cx,
                );
                let albums = render_music_list(
                    ListKind::Albums,
                    page,
                    view,
                    lists_match,
                    false,
                    current_album.as_deref(),
                    cx,
                );
                let songs = render_music_list(
                    ListKind::Songs,
                    page,
                    view,
                    lists_match,
                    two_row_songs,
                    current_album.as_deref(),
                    cx,
                );
                Some(if left_w >= THREE_COLS {
                    div()
                        .flex()
                        .items_start()
                        .gap(px(COL_GAP))
                        .child(artists.flex_1().min_w_0())
                        .child(albums.flex_1().min_w_0())
                        .child(songs.flex_1().min_w_0())
                } else if two_row_songs {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(ROW_GAP))
                        .child(
                            div()
                                .flex()
                                .items_start()
                                .gap(px(COL_GAP))
                                .child(artists.flex_1().min_w_0())
                                .child(albums.flex_1().min_w_0()),
                        )
                        .child(songs)
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(ROW_GAP))
                        .child(artists)
                        .child(albums)
                        .child(songs)
                })
            }
            WhatKind::Artist => {
                let albums = render_music_list(
                    ListKind::Albums,
                    page,
                    view,
                    lists_match,
                    false,
                    current_album.as_deref(),
                    cx,
                );
                let songs = render_music_list(
                    ListKind::Songs,
                    page,
                    view,
                    lists_match,
                    false,
                    current_album.as_deref(),
                    cx,
                );
                Some(if left_w >= TWO_COLS {
                    div()
                        .flex()
                        .items_start()
                        .gap(px(COL_GAP))
                        .child(albums.flex_1().min_w_0())
                        .child(songs.flex_1().min_w_0())
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(ROW_GAP))
                        .child(albums)
                        .child(songs)
                })
            }
            WhatKind::Album => Some(render_music_list(
                ListKind::Songs,
                page,
                view,
                lists_match,
                false,
                current_album.as_deref(),
                cx,
            )),
        };
        grid.map(|g| {
            div()
                .flex()
                .flex_col()
                .when(has_lens_bar, |col| {
                    col.child(render_lens_bar(lens, page.when, cx))
                })
                .child(g)
        })
    };

    let river_layers: &[SubjectLayer] = calendar.map_or(&[], |c| c.layers.as_slice());
    let time_section = match (&view.span, span_matches) {
        (Slot::Ready(span), true) => match page.when {
            HistoryWhen::AllTime => render_years_section(span, calendar, palette, content, cx),
            HistoryWhen::Year(year) => {
                render_months_section(year, span, river_layers, palette, content, cx)
            }
            HistoryWhen::Month(year, month) => render_days_section(
                year,
                month,
                span,
                calendar,
                palette,
                (content, page.hour12),
                cx,
            ),
            HistoryWhen::Day(_) => None,
        },
        (Slot::Failed(SpanError::Problem(problem)), true) => {
            (!has_river_notice).then(|| render_time_failed(page.when, problem, cx))
        }
        (Slot::Failed(SpanError::NotFound), true) => None,
        _ => Some(render_time_placeholders(page.when, calendar, content)),
    };

    let has_music = music_section.is_some();
    let latest_budget = if wide_latest {
        estimate_lists_height(page, view, left_w)
    } else {
        LATEST_STACKED_BUDGET
    };
    let latest_section = if has_latest_rail {
        render_latest_plays(page, latest_budget, cx)
    } else {
        None
    };

    if wide_latest && let Some(rail) = latest_section {
        let top_band = div()
            .flex()
            .items_start()
            .gap(px(COL_GAP))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .children(music_section),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(rail_w))
                    .when(has_lens_bar, |col| col.pt(px(46.)))
                    .child(rail),
            );
        return div()
            .px(px(gutter))
            .pt(px(22.))
            .flex()
            .flex_col()
            .child(top_band)
            .children(time_section.map(|sec| sec.mt(px(38.))));
    }

    div()
        .px(px(gutter))
        .pt(px(22.))
        .flex()
        .flex_col()
        .children(music_section)
        .children(latest_section.map(|sec| if has_music { sec.mt(px(32.)) } else { sec }))
        .children(time_section.map(|sec| {
            if has_music || has_latest_rail {
                sec.mt(px(38.))
            } else {
                sec
            }
        }))
}

fn empty_period_message(what: &HistoryWhat, when: HistoryWhen) -> String {
    match (what, when.in_period()) {
        (HistoryWhat::All, None) => "Nothing was played.".to_owned(),
        (HistoryWhat::All, Some(period)) => format!("Nothing was played {period}."),
        (HistoryWhat::Subject(chosen), None) => match chosen.kind() {
            WhatKind::Artist => format!("Nothing by {} has been played.", chosen.name),
            _ => format!("No plays of {}.", chosen.name),
        },
        (HistoryWhat::Subject(chosen), Some(period)) => match chosen.kind() {
            WhatKind::Artist => format!("Nothing by {} was played {period}.", chosen.name),
            _ => format!("No plays of {} {period}.", chosen.name),
        },
    }
}

pub(super) fn render_subject_gone(
    what: &HistoryWhat,
    gutter: f32,
    cx: &Context<HistoryPage>,
) -> Div {
    let headline = match what.chosen() {
        Some(chosen) => format!("{} is no longer in the library.", chosen.name),
        None => "This item is no longer in the library.".to_owned(),
    };
    div().px(px(gutter)).pt(px(22.)).child(
        div()
            .debug_selector(|| "history-subject-gone".into())
            .max_w(px(680.))
            .px(px(14.))
            .py(px(12.))
            .rounded(px(theme::radius::CARD_SM))
            .bg(theme::fill())
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .text_size(px(theme::text::NOTICE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::ink())
                    .child(headline),
            )
            .child(
                div()
                    .text_size(px(theme::text::NOTICE))
                    .text_color(theme::dim())
                    .child("It may have been removed or merged with another entry."),
            )
            .child(
                div().pt(px(4.)).flex().child(
                    div()
                        .id("history-gone-all-music")
                        .keyboard_button("Show all music", theme::focus_ring())
                        .px(px(10.))
                        .h(px(28.))
                        .rounded(px(7.))
                        .bg(tint())
                        .text_color(tinted_text())
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::fill2()))
                        .on_click(cx.listener(|page, _, _, cx| {
                            page.choose_what(HistoryWhat::All, false, cx);
                        }))
                        .child("Show all music"),
                ),
            ),
    )
}

fn render_lens_bar(active: HistoryLens, when: HistoryWhen, cx: &Context<HistoryPage>) -> Div {
    let lenses = HistoryLens::for_when(when, false);
    let buttons = lenses.iter().copied().map(|lens| {
        let on = active == lens;
        let id = lens.id();
        let label = lens.label();
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .keyboard_button(label, theme::focus_ring())
            .aria_toggled(on.into())
            .when_some(lens.tooltip(), |el, text| {
                el.tooltip(move |_, cx| ritornel_ui::button::tooltip_view(text, cx))
            })
            .h(px(32.))
            .px(px(11.))
            .rounded(px(8.))
            .flex()
            .items_center()
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .when(on, |el| el.bg(tint()).text_color(tinted_text()))
            .when(!on, |el| {
                el.text_color(theme::dim())
                    .hover(|s| s.bg(theme::fill()).text_color(theme::ink()))
                    .active(theme::pressed)
            })
            .on_click(cx.listener(move |page, _, _, cx| page.set_lens(lens, cx)))
            .child(label)
    });

    div()
        .debug_selector(|| "history-lens-bar".into())
        .flex()
        .flex_wrap()
        .gap(px(4.))
        .mb(px(14.))
        .children(buttons)
}

/// Computes the expand/collapse toggle label for a music list.
pub(crate) fn expand_label(total: u64, expanded: bool) -> Option<String> {
    if total <= COLLAPSED_LIMIT as u64 {
        return None;
    }
    if expanded {
        Some("Show fewer".to_owned())
    } else if total > EXPANDED_LIMIT as u64 {
        Some(format!("Show {EXPANDED_LIMIT} of {}", thousands(total)))
    } else {
        Some(format!("Show all {}", thousands(total)))
    }
}

fn row_limit(expanded: bool) -> usize {
    if expanded {
        EXPANDED_LIMIT as usize
    } else {
        COLLAPSED_LIMIT as usize
    }
}

fn list_heading(
    title: &'static str,
    total: Option<u64>,
    unfiltered_total: Option<u64>,
    kind: Option<(SectionList, bool)>,
    cx: Option<&Context<HistoryPage>>,
) -> Div {
    let right: Option<AnyElement> =
        total.map(
            |total| match (kind, cx, expand_label(total, kind.is_some_and(|(_, e)| e))) {
                (Some((section, expanded)), Some(cx), Some(label)) => {
                    let id = SharedString::from(format!("history-expand-{}", section.noun()));
                    let sel = id.to_string();
                    div()
                        .id(id)
                        .debug_selector(move || sel.clone())
                        .keyboard_button(label.clone(), theme::focus_ring())
                        .aria_expanded(expanded)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::acc())
                        .cursor_pointer()
                        .hover(theme::hovered_ink)
                        .active(theme::pressed)
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.toggle_expand_section(section, cx);
                        }))
                        .child(label)
                        .into_any_element()
                }
                _ => {
                    let count_text = match unfiltered_total.filter(|&u| u > total) {
                        Some(u) => format!("{} of {}", thousands(total), thousands(u)),
                        None => thousands(total),
                    };
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::faint())
                        .font_features(crate::bar::tabular())
                        .child(count_text)
                        .into_any_element()
                }
            },
        );

    div()
        .flex()
        .items_baseline()
        .justify_between()
        .gap(px(8.))
        .pb(px(8.))
        .border_b_1()
        .border_color(theme::line())
        .child(
            div()
                .font_family(DISPLAY_FONT)
                .child(theme::text::PANEL_TITLE.tracked(title, theme::ink())),
        )
        .children(right)
}

fn list_section(
    title: &'static str,
    total: u64,
    kind: SectionList,
    list: ListView,
    body: Div,
    cx: &Context<HistoryPage>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .child(list_heading(
            title,
            Some(total),
            list.unfiltered_total,
            Some((kind, list.expanded)),
            Some(cx),
        ))
        .child(body)
        .when(list.expand_failed, |col| {
            col.child(list_error_row(kind, true, cx))
        })
}

pub(super) fn placeholder_row(
    thumb_round: Option<bool>,
    title_w: f32,
    sub_w: f32,
    count_w: f32,
) -> Div {
    let shade = theme::fill();
    let mut row = div()
        .h(px(WallStyle::List.row_height()))
        .flex()
        .items_center()
        .gap(px(12.));
    let bars = div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(div().w(px(title_w)).h(px(12.)).rounded(px(4.)).bg(shade))
        .child(div().w(px(sub_w)).h(px(10.)).rounded(px(4.)).bg(shade));
    if let Some(round) = thumb_round {
        row = row
            .child(
                div()
                    .size(px(48.))
                    .flex_none()
                    .rounded(px(if round { 24. } else { 6. }))
                    .bg(shade),
            )
            .child(bars.flex_1().min_w_0());
    } else {
        row = row.child(bars.w(px(120.))).child(div().flex_1().min_w_0());
    }
    lined_row(row.child(div().w(px(count_w)).h(px(12.)).rounded(px(4.)).bg(shade)))
}

pub(super) fn music_placeholder_rows(expanded: bool, known_total: Option<u64>) -> usize {
    match known_total {
        Some(total) => (total as usize).min(row_limit(expanded)),
        None => COLLAPSED_LIMIT as usize,
    }
}

pub(super) fn time_placeholder_rows(when: HistoryWhen, calendar: Option<&CalendarStream>) -> usize {
    match when {
        HistoryWhen::AllTime => calendar
            .map(|c| c.active_years().len())
            .filter(|&n| n > 0)
            .unwrap_or(4),
        HistoryWhen::Year(year) => calendar
            .map(|c| {
                c.year_month_bars(year)
                    .into_iter()
                    .filter(|&p| p > 0)
                    .count()
            })
            .filter(|&n| n > 0)
            .unwrap_or(12),
        HistoryWhen::Month(year, month) => calendar
            .map(|c| c.month_plays(year, month.index()))
            .map(|plays| {
                if plays == 0 {
                    0
                } else {
                    (plays as usize).min(month.days_in(year)).min(8)
                }
            })
            .unwrap_or(6),
        HistoryWhen::Day(_) => 0,
    }
}

fn render_music_placeholders(
    title: &'static str,
    kind: SectionList,
    page: &HistoryPage,
    two_columns: bool,
) -> Div {
    let selector = format!("history-placeholder-{}", kind.noun());
    let round = kind == SectionList::Heard(ListKind::Artists);
    let count = music_placeholder_rows(
        page.expanded.get_section(kind),
        page.known_section_total(kind),
    );
    let rows: Vec<Div> = (0..count)
        .map(|idx| {
            let title_w = match idx % 3 {
                0 => 136.,
                1 => 112.,
                _ => 156.,
            };
            let sub_w = if idx % 2 == 0 { 88. } else { 72. };
            placeholder_row(Some(round), title_w, sub_w, 36.)
        })
        .collect();

    let body = if two_columns {
        two_column_flow(rows)
    } else {
        div().flex().flex_col().children(rows)
    };

    div()
        .debug_selector(move || selector.clone())
        .flex()
        .flex_col()
        .child(list_heading(title, None, None, None, None))
        .child(body)
}

fn render_time_placeholders(
    when: HistoryWhen,
    calendar: Option<&Arc<CalendarStream>>,
    content: f32,
) -> Div {
    let unit = when.finer_unit();
    let count = time_placeholder_rows(when, calendar.map(Arc::as_ref));
    let rows: Vec<Div> = (0..count)
        .map(|_| placeholder_row(None, 54., 72., 42.))
        .collect();
    let body = if content >= TIME_TWO_COLS && rows.len() > 1 {
        two_column_flow(rows)
    } else {
        div().flex().flex_col().children(rows)
    };
    div()
        .debug_selector(|| "history-placeholder-times".into())
        .flex()
        .flex_col()
        .child(list_heading(unit.heading, None, None, None, None))
        .child(body)
}

fn render_time_failed(
    when: HistoryWhen,
    problem: &crate::problem::Problem,
    cx: &Context<HistoryPage>,
) -> Div {
    let unit = when.finer_unit();
    let what = format!("Could not load {}.", unit.noun);
    div()
        .debug_selector(|| "history-span-notice".into())
        .flex()
        .flex_col()
        .child(list_heading(unit.heading, None, None, None, None))
        .child(
            div()
                .mt(px(8.))
                .child(problem.notice(what, cx.listener(|page, _, _, cx| page.retry_span(cx)))),
        )
}

fn render_list_failed(title: &'static str, kind: SectionList, cx: &Context<HistoryPage>) -> Div {
    div()
        .flex()
        .flex_col()
        .child(list_heading(title, None, None, None, None))
        .child(list_error_row(kind, false, cx))
}

fn render_list_unavailable(title: &'static str, kind: ListKind) -> Div {
    let selector = format!("history-list-unavailable-{}", kind.noun());
    div()
        .flex()
        .flex_col()
        .child(list_heading(title, None, None, None, None))
        .child(
            div()
                .debug_selector(move || selector.clone())
                .py(px(18.))
                .text_size(px(theme::text::BODY))
                .text_color(theme::dim())
                .child("Not available here."),
        )
}

fn list_error_row(kind: SectionList, more: bool, cx: &Context<HistoryPage>) -> Div {
    let noun = kind.noun();
    let label = kind.error_label();
    let scope = if more { "expand" } else { "list" };
    let selector = format!("history-{scope}-error-{noun}");
    let retry_id = SharedString::from(format!("history-{scope}-retry-{noun}"));
    let qualifier = if more { "more " } else { "" };
    div()
        .debug_selector(move || selector.clone())
        .mt(px(8.))
        .px(px(10.))
        .py(px(8.))
        .rounded(px(theme::radius::SM))
        .bg(theme::fill())
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .text_size(px(12.5))
        .line_height(px(16.))
        .child(
            div()
                .text_color(theme::dim())
                .child(format!("Could not load {qualifier}{label}.")),
        )
        .child(
            div()
                .id(retry_id)
                .keyboard_button(
                    format!("Try loading {qualifier}{label} again"),
                    theme::focus_ring(),
                )
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::acc())
                .cursor_pointer()
                .hover(theme::hovered_ink)
                .active(theme::pressed)
                .on_click(cx.listener(move |page, _, _, cx| {
                    if more {
                        page.toggle_expand_section(kind, cx);
                    } else {
                        page.retry_section(kind, cx);
                    }
                }))
                .child("Try again"),
        )
}

fn render_music_list(
    kind: ListKind,
    page: &mut HistoryPage,
    view: &ViewSnapshot,
    lists_match: bool,
    two_row_songs: bool,
    current_album: Option<&ChosenMusic>,
    cx: &Context<HistoryPage>,
) -> Div {
    let what_kind = page.what.kind();
    let section = SectionList::Heard(kind);
    let list = ListView {
        lens: page.lens,
        expanded: page.expanded.get(kind),
        expand_failed: page.expand_failed(kind),
        unfiltered_total: page.unfiltered_list_total(kind),
    };
    match kind {
        ListKind::Artists => match (&view.artists, lists_match) {
            (Slot::Ready(slice), true) => render_artists_list(slice, list, &mut page.thumbs, cx),
            (Slot::Failed(ListError::NotAvailable), true) => {
                render_list_unavailable("Artists", kind)
            }
            (Slot::Failed(ListError::Failed), true) => render_list_failed("Artists", section, cx),
            _ => render_music_placeholders("Artists", section, page, false),
        },
        ListKind::Albums => match (&view.albums, lists_match) {
            (Slot::Ready(slice), true) => render_albums_list(
                slice,
                list,
                what_kind == WhatKind::All,
                &mut page.thumbs,
                cx,
            ),
            (Slot::Failed(ListError::NotAvailable), true) => {
                render_list_unavailable("Albums", kind)
            }
            (Slot::Failed(ListError::Failed), true) => render_list_failed("Albums", section, cx),
            _ => render_music_placeholders("Albums", section, page, false),
        },
        ListKind::Songs => match (&view.songs, lists_match) {
            (Slot::Ready(slice), true) => render_songs_list(
                slice,
                SongListOpts {
                    list,
                    two_columns: two_row_songs,
                    show_artist: matches!(what_kind, WhatKind::All | WhatKind::Album),
                    show_album: what_kind == WhatKind::Artist,
                },
                current_album,
                &mut page.thumbs,
                cx,
            ),
            (Slot::Failed(ListError::NotAvailable), true) => render_list_unavailable("Songs", kind),
            (Slot::Failed(ListError::Failed), true) => render_list_failed("Songs", section, cx),
            _ => render_music_placeholders("Songs", section, page, two_row_songs),
        },
    }
}

fn render_neighbor_list(
    dir: NeighborDirection,
    page: &mut HistoryPage,
    cx: &Context<HistoryPage>,
) -> Div {
    let title = match dir {
        NeighborDirection::Next => "Played next",
        NeighborDirection::Previous => "Played before",
    };
    let section = SectionList::Neighbor(dir);
    let list = ListView {
        lens: HistoryLens::MostPlayed,
        expanded: page.expanded.get_neighbor(dir),
        expand_failed: page.neighbor_expand_failed(dir),
        unfiltered_total: None,
    };
    let snapshot = page.neighbors_for_current().cloned();
    match snapshot.as_ref().map(|snap| snap.slot(dir)) {
        Some(Slot::Ready(slice)) => {
            render_neighbors_list(title, dir, slice, list, &mut page.thumbs, cx)
        }
        Some(Slot::Failed(())) => render_list_failed(title, section, cx),
        _ => render_music_placeholders(title, section, page, false),
    }
}

fn render_artists_list(
    slice: &super::ListSlice<HeardArtist>,
    list: ListView,
    thumbs: &mut ImageCache,
    cx: &Context<HistoryPage>,
) -> Div {
    let limit = row_limit(list.expanded);
    let mut rows = div().flex().flex_col();
    if slice.items.is_empty() {
        rows = rows.child(empty_list_note());
    } else {
        for (idx, artist) in slice.items.iter().take(limit).enumerate() {
            let art = artist.image_id.map(Id::from);
            let pic = music_pic(thumbs, art, &artist.name, true);
            let sub = lens_subtitle("", &artist.heard, list.lens);
            let metric = primary_metric(artist.heard.plays, artist.heard.days, list.lens);
            let chosen = ChosenMusic::from_artist(artist);
            let clickable = chosen.is_some();
            let title = artist.name.clone();
            let row = music_row(
                ("hist-artist", idx),
                pic,
                title.clone(),
                sub,
                metric,
                clickable,
            )
            .when_some(chosen, |el, music| {
                el.keyboard_button(format!("Show history for {title}"), theme::focus_ring())
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_what(HistoryWhat::Subject(Arc::new(music.clone())), false, cx);
                    }))
            });
            rows = rows.child(lined_row(row));
        }
    }
    list_section(
        "Artists",
        slice.total,
        SectionList::Heard(ListKind::Artists),
        list,
        rows,
        cx,
    )
}

#[derive(Clone, Copy)]
struct ListView {
    lens: HistoryLens,
    expanded: bool,
    expand_failed: bool,
    unfiltered_total: Option<u64>,
}

#[derive(Clone, Copy)]
struct SongListOpts {
    list: ListView,
    two_columns: bool,
    show_artist: bool,
    show_album: bool,
}

fn render_albums_list(
    slice: &super::ListSlice<HeardAlbum>,
    list: ListView,
    show_artist: bool,
    thumbs: &mut ImageCache,
    cx: &Context<HistoryPage>,
) -> Div {
    let limit = row_limit(list.expanded);
    let mut rows = div().flex().flex_col();
    if slice.items.is_empty() {
        rows = rows.child(empty_list_note());
    } else {
        for (idx, album) in slice.items.iter().take(limit).enumerate() {
            let art = album.image_id.map(Id::from);
            let pic = music_pic(thumbs, art, &album.name, false);
            let lead = if show_artist {
                album.artist_name.as_str()
            } else {
                ""
            };
            let sub = lens_subtitle(lead, &album.heard, list.lens);
            let metric = primary_metric(album.heard.plays, album.heard.days, list.lens);
            let chosen = ChosenMusic::from_album(album);
            let clickable = chosen.is_some();
            let title = album.name.clone();
            let row = music_row(
                ("hist-album", idx),
                pic,
                title.clone(),
                sub,
                metric,
                clickable,
            )
            .when_some(chosen, |el, music| {
                el.keyboard_button(format!("Show history for {title}"), theme::focus_ring())
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_what(HistoryWhat::Subject(Arc::new(music.clone())), false, cx);
                    }))
            });
            rows = rows.child(lined_row(row));
        }
    }
    list_section(
        "Albums",
        slice.total,
        SectionList::Heard(ListKind::Albums),
        list,
        rows,
        cx,
    )
}

fn render_songs_list(
    slice: &super::ListSlice<HeardSong>,
    opts: SongListOpts,
    current_album: Option<&ChosenMusic>,
    thumbs: &mut ImageCache,
    cx: &Context<HistoryPage>,
) -> Div {
    let limit = row_limit(opts.list.expanded);
    let shown: Vec<Div> = slice
        .items
        .iter()
        .take(limit)
        .enumerate()
        .map(|(idx, song)| {
            let art = song.image_id.map(Id::from);
            let seed = song
                .albums
                .first()
                .map(|a| a.name.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&song.artist_name);
            let pic = music_pic(thumbs, art, seed, false);
            let lead = if opts.show_artist {
                let same_as_album =
                    current_album
                        .and_then(|al| al.artist.as_ref())
                        .is_some_and(|aa| {
                            song.artist_subject.as_ref() == Some(&aa.subject)
                                || song.artist_name.eq_ignore_ascii_case(&aa.name)
                        });
                if same_as_album {
                    ""
                } else {
                    song.artist_name.as_str()
                }
            } else if opts.show_album {
                song.albums.first().map(|a| a.name.as_str()).unwrap_or("")
            } else {
                ""
            };
            let sub = lens_subtitle(lead, &song.heard, opts.list.lens);
            let metric = primary_metric(song.heard.plays, song.heard.days, opts.list.lens);
            let music = ChosenMusic::from_song(song, current_album);
            let title = song.title.clone();
            let row = music_row(("hist-song", idx), pic, title.clone(), sub, metric, true)
                .keyboard_button(format!("Show history for {title}"), theme::focus_ring())
                .on_click(cx.listener(move |page, _, _, cx| {
                    page.choose_what(HistoryWhat::Subject(Arc::new(music.clone())), false, cx);
                }));
            lined_row(row)
        })
        .collect();

    let body = if shown.is_empty() {
        div().child(empty_list_note())
    } else if opts.two_columns && shown.len() > 1 {
        two_column_flow(shown)
    } else {
        div().flex().flex_col().children(shown)
    };

    list_section(
        "Songs",
        slice.total,
        SectionList::Heard(ListKind::Songs),
        opts.list,
        body,
        cx,
    )
}

fn render_neighbors_list(
    title: &'static str,
    dir: NeighborDirection,
    slice: &super::ListSlice<NeighborSong>,
    list: ListView,
    thumbs: &mut ImageCache,
    cx: &Context<HistoryPage>,
) -> Div {
    let prefix = match dir {
        NeighborDirection::Next => "hist-played-next",
        NeighborDirection::Previous => "hist-played-before",
    };
    let limit = row_limit(list.expanded);
    let mut rows = div().flex().flex_col();
    if slice.items.is_empty() {
        rows = rows.child(empty_list_note());
    } else {
        for (idx, song) in slice.items.iter().take(limit).enumerate() {
            let art = song.image_id.map(Id::from);
            let seed = if song.artist_name.is_empty() {
                song.title.as_str()
            } else {
                song.artist_name.as_str()
            };
            let pic = music_pic(thumbs, art, seed, false);
            let sub = RowSubtitle::dim(song.artist_name.clone());
            let music = ChosenMusic::from_neighbor_song(song);
            let song_title = song.title.clone();
            let row = music_row(
                (prefix, idx),
                pic,
                song_title.clone(),
                sub,
                Some((song.transitions, "time")),
                true,
            )
            .keyboard_button(
                format!("Show history for {song_title}"),
                theme::focus_ring(),
            )
            .on_click(cx.listener(move |page, _, _, cx| {
                page.choose_what(HistoryWhat::Subject(Arc::new(music.clone())), false, cx);
            }));
            rows = rows.child(lined_row(row));
        }
    }
    let neighbor_list = ListView {
        unfiltered_total: None,
        ..list
    };
    list_section(
        title,
        slice.total,
        SectionList::Neighbor(dir),
        neighbor_list,
        rows,
        cx,
    )
}

fn render_years_section(
    span: &HistorySpan,
    calendar: Option<&Arc<CalendarStream>>,
    palette: &RiverPalette,
    content: f32,
    cx: &Context<HistoryPage>,
) -> Option<Div> {
    let two_cols = content >= TIME_TWO_COLS;
    let col_w = if two_cols {
        (content - COL_GAP) / 2.
    } else {
        content
    };
    let year_rows = group_span_years(span);
    let rows: Vec<Div> = year_rows
        .iter()
        .map(|entry| {
            let year = entry.year;
            let split = calendar.and_then(|cal| cal.year_month_split_bars(year));
            let bars = calendar.map_or([0u64; 12], |cal| cal.year_month_bars(year));
            let row = time_row(
                ("history-year", year as usize),
                Some(format!("history-year-{year}")),
                year.to_string(),
                plural(entry.days, "day"),
                &bars,
                split.as_deref(),
                entry.plays,
                palette,
                col_w,
                true,
            )
            .keyboard_button(format!("Open {year}"), theme::focus_ring())
            .on_click(cx.listener(move |page, _, _, cx| {
                page.choose_when(HistoryWhen::Year(year), cx);
            }));
            lined_row(row)
        })
        .collect();

    if rows.is_empty() {
        return None;
    }
    let count = rows.len() as u64;
    let body = if two_cols && rows.len() > 1 {
        two_column_flow(rows)
    } else {
        div().flex().flex_col().children(rows)
    };
    Some(
        div()
            .debug_selector(|| "history-years-section".into())
            .flex()
            .flex_col()
            .child(list_heading("Years", Some(count), None, None, None))
            .child(body),
    )
}

fn render_months_section(
    year: i32,
    span: &HistorySpan,
    river_layers: &[SubjectLayer],
    palette: &RiverPalette,
    content: f32,
    cx: &Context<HistoryPage>,
) -> Option<Div> {
    let months: Vec<MonthRow> = group_year_months_layered(year, span, river_layers);
    if months.is_empty() {
        return None;
    }
    let two_cols = content >= TIME_TWO_COLS;
    let col_w = if two_cols {
        (content - COL_GAP) / 2.
    } else {
        content
    };
    let rows: Vec<Div> = months
        .iter()
        .map(|m| {
            let label = m.month.full_name();
            let month = m.month;
            let split = (!m.daily_layers.is_empty()).then_some(m.daily_layers.as_slice());
            let row = time_row(
                ("history-month", month.index()),
                Some(format!("history-month-{year}-{:02}", month.number())),
                label.to_owned(),
                plural(m.days, "day"),
                &m.daily,
                split,
                m.plays,
                palette,
                col_w,
                true,
            )
            .keyboard_button(format!("Open {label} {year}"), theme::focus_ring())
            .on_click(cx.listener(move |page, _, _, cx| {
                page.choose_when(HistoryWhen::Month(year, month), cx);
            }));
            lined_row(row)
        })
        .collect();

    let count = rows.len() as u64;
    let body = if two_cols && rows.len() > 1 {
        two_column_flow(rows)
    } else {
        div().flex().flex_col().children(rows)
    };
    Some(
        div()
            .flex()
            .flex_col()
            .child(list_heading("Months", Some(count), None, None, None))
            .child(body),
    )
}

fn day_row(
    year: i32,
    month: Month,
    entry: &DayRow,
    palette: &RiverPalette,
    col_w: f32,
    hour12: bool,
) -> (Stateful<Div>, String) {
    let weekday = FULL_WEEKDAYS
        .get(weekday_of(year, month, entry.day))
        .copied()
        .unwrap_or_default();
    let label = format!("{weekday} {}", entry.day);
    let subtitle = format_day_time_range(
        entry.first_played_at_ms,
        entry.first_utc_offset_minutes,
        entry.last_played_at_ms,
        entry.last_utc_offset_minutes,
        hour12,
    );
    let bars: &[u64] = if entry.has_hours { &entry.hours } else { &[] };
    let split =
        (entry.has_hours && !entry.hour_layers.is_empty()).then_some(entry.hour_layers.as_slice());
    let row = time_row(
        ("history-day", entry.day as usize),
        Some(format!(
            "history-day-{year}-{:02}-{:02}",
            month.number(),
            entry.day
        )),
        label.clone(),
        subtitle,
        bars,
        split,
        entry.plays,
        palette,
        col_w,
        true,
    );
    (row, label)
}

fn render_days_section(
    year: i32,
    month: Month,
    span: &HistorySpan,
    calendar: Option<&Arc<CalendarStream>>,
    palette: &RiverPalette,
    (content, hour12): (f32, bool),
    cx: &Context<HistoryPage>,
) -> Option<Div> {
    let river_layers = calendar.map_or(&[][..], |c| c.layers.as_slice());
    let cohort_years = calendar.map_or(&[][..], |c| c.cohort_years.as_slice());
    let days: Vec<DayRow> = group_month_days_layered(year, month, span, river_layers, cohort_years);
    if days.is_empty() {
        return None;
    }
    let two_cols = content >= TIME_TWO_COLS;
    let col_w = if two_cols {
        (content - COL_GAP) / 2.
    } else {
        content
    };
    let rows: Vec<Div> = days
        .iter()
        .map(|entry| {
            let (mut row, label) = day_row(year, month, entry, palette, col_w, hour12);
            if let Some(date) = CalendarDate::new(year, month, entry.day) {
                row = row
                    .keyboard_button(label, theme::focus_ring())
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_when(HistoryWhen::Day(date), cx);
                    }));
            }
            lined_row(row)
        })
        .collect();

    let count = rows.len() as u64;
    let body = if two_cols && rows.len() > 1 {
        two_column_flow(rows)
    } else {
        div().flex().flex_col().children(rows)
    };
    Some(
        div()
            .flex()
            .flex_col()
            .child(list_heading("Days", Some(count), None, None, None))
            .child(body),
    )
}

/// Viewport and responsive layout geometry for [`render_day_feed`].
pub(super) struct DayFeedLayout {
    pub scroll_top: f32,
    pub viewport: f32,
    pub pinned_h: f32,
    pub width: f32,
    pub gutter: f32,
    pub hour12: bool,
}

#[derive(Clone, Copy)]
struct FeedRowStyle {
    narrow_chips: bool,
    compact: bool,
    hide_album: bool,
    hour12: bool,
}

/// Renders the virtualized visible slice of the two-ended Day scroll.
pub(super) fn render_day_feed(
    feed: &DayFeed,
    thumbs: &mut ImageCache,
    layout: DayFeedLayout,
    cx: &Context<HistoryPage>,
) -> Div {
    let style = FeedRowStyle {
        narrow_chips: layout.width < NARROW_CHIPS,
        compact: layout.width < 600.,
        hide_album: layout.width < 760.,
        hour12: layout.hour12,
    };
    let bottom_pad = (layout.viewport - layout.pinned_h - 44.).max(72.);

    if let Some(problem) = feed.initial.problem_for(&())
        && feed.is_empty()
    {
        return div()
            .px(px(layout.gutter))
            .pt(px(layout.pinned_h + 24.))
            .pb(px(bottom_pad))
            .child(
                div()
                    .debug_selector(|| "history-feed-error".into())
                    .child(problem.notice(
                        "Could not load plays for this day.",
                        cx.listener(|page, _, _, cx| page.retry_feed_initial(cx)),
                    )),
            );
    }

    if feed.is_empty() && feed.initial.is_reading() {
        return div()
            .px(px(layout.gutter))
            .pt(px(layout.pinned_h + 64.))
            .pb(px(bottom_pad))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .text_size(px(theme::text::BODY))
            .text_color(theme::dim())
            .child(crate::marks::Mark::here(theme::Status::Working).draw(14.))
            .child("Loading plays");
    }

    let range = feed.visible_range(
        layout.scroll_top,
        layout.viewport,
        super::feed::FEED_OVERSCAN,
    );
    let top_spacer = feed.offsets.get(range.start).copied().unwrap_or(0.);
    let visible_end = feed
        .offsets
        .get(range.end)
        .copied()
        .unwrap_or(feed.total_height);
    let bottom_spacer = (feed.total_height - visible_end).max(0.) + bottom_pad;

    let mut rows = Vec::with_capacity(range.len());
    for idx in range {
        let Some(item) = feed.items.get(idx) else {
            continue;
        };
        rows.push(render_feed_item(item, idx, feed, thumbs, style, cx));
    }

    div()
        .debug_selector(|| "history-day-feed".into())
        .w_full()
        .px(px(layout.gutter))
        .flex()
        .flex_col()
        .child(div().h(px(layout.pinned_h + top_spacer)))
        .children(rows)
        .child(div().h(px(bottom_spacer)))
}

fn render_feed_item(
    item: &FeedItem,
    idx: usize,
    feed: &DayFeed,
    thumbs: &mut ImageCache,
    style: FeedRowStyle,
    cx: &Context<HistoryPage>,
) -> AnyElement {
    let narrow_chips = style.narrow_chips;
    let compact = style.compact;
    let hide_album = style.hide_album;
    let hour12 = style.hour12;
    let h = item.height(narrow_chips);
    match item {
        FeedItem::EdgeTopLoading | FeedItem::EdgeBottomLoading => {
            let label = if matches!(item, FeedItem::EdgeTopLoading) {
                "Loading earlier sessions…"
            } else {
                "Loading later sessions…"
            };
            div()
                .h(px(h))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .text_size(px(12.5))
                .text_color(theme::faint())
                .child(crate::marks::Mark::here(theme::Status::Working).draw(12.))
                .child(label)
                .into_any_element()
        }
        FeedItem::EdgeTopFailed(problem) => div()
            .debug_selector(|| "history-feed-older-error".into())
            .h(px(h))
            .flex()
            .items_center()
            .child(problem.notice(
                "Could not load earlier sessions.",
                cx.listener(|page, _, _, cx| page.retry_feed_edge(FeedDir::Older, cx)),
            ))
            .into_any_element(),
        FeedItem::EdgeBottomFailed(problem) => div()
            .debug_selector(|| "history-feed-newer-error".into())
            .h(px(h))
            .flex()
            .items_center()
            .child(problem.notice(
                "Could not load later sessions.",
                cx.listener(|page, _, _, cx| page.retry_feed_edge(FeedDir::Newer, cx)),
            ))
            .into_any_element(),
        FeedItem::EdgeTopBeginning => div()
            .debug_selector(|| "history-feed-beginning".into())
            .h(px(h))
            .flex()
            .items_center()
            .text_size(px(12.5))
            .text_color(theme::faint())
            .child("Beginning of history")
            .into_any_element(),
        FeedItem::DayHeading {
            date,
            plays,
            first_in_feed,
        } => {
            let top_gap = if *first_in_feed { 24. } else { 42. };
            let title_size = if narrow_chips { 19. } else { 24. };
            let line_h = if narrow_chips { 26. } else { 30. };
            let sel = format!("history-feed-day-{}", date.format_ymd());
            div()
                .debug_selector(move || sel.clone())
                .h(px(h))
                .pt(px(top_gap))
                .pb(px(10.))
                .border_b_1()
                .border_color(theme::line())
                .flex()
                .items_baseline()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(DISPLAY_FONT)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(title_size))
                        .line_height(px(line_h))
                        .text_color(theme::ink())
                        .child(date.long_label()),
                )
                .when_some(*plays, |row, n| {
                    row.child(
                        div()
                            .flex_none()
                            .text_size(px(12.5))
                            .font_features(crate::bar::tabular())
                            .text_color(theme::faint())
                            .child(plural(n, "play")),
                    )
                })
                .into_any_element()
        }
        FeedItem::EmptyDayNotice { date } => {
            let sel = format!("history-feed-empty-{}", date.format_ymd());
            div()
                .debug_selector(move || sel.clone())
                .h(px(h))
                .flex()
                .items_center()
                .border_b_1()
                .border_color(theme::line())
                .text_size(px(theme::text::BODY))
                .text_color(theme::dim())
                .child(empty_period_message(&feed.what, HistoryWhen::Day(*date)))
                .into_any_element()
        }
        FeedItem::SessionHeader { label, count, .. } => div()
            .h(px(h))
            .pt(px(20.))
            .pb(px(8.))
            .flex()
            .items_baseline()
            .gap(px(10.))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(15.))
                    .line_height(px(20.))
                    .font_features(crate::bar::tabular())
                    .text_color(theme::ink())
                    .child(label.clone()),
            )
            .when_some(count.clone(), |row, count_str| {
                row.child(
                    div()
                        .text_size(px(12.5))
                        .line_height(px(20.))
                        .font_features(crate::bar::tabular())
                        .text_color(theme::faint())
                        .child(count_str),
                )
            })
            .into_any_element(),
        FeedItem::SessionContinuation { date, label, .. } => {
            let sel = format!("history-feed-continuation-{}-{idx}", date.format_ymd());
            div()
                .debug_selector(move || sel.clone())
                .h(px(h))
                .pt(px(10.))
                .pb(px(6.))
                .flex()
                .items_center()
                .text_size(px(12.5))
                .line_height(px(18.))
                .font_features(crate::bar::tabular())
                .text_color(theme::faint())
                .child(label.clone())
                .into_any_element()
        }
        FeedItem::MidnightDivider { date } => {
            let left_pad = if compact { 106. } else { 128. };
            let sel = format!("history-feed-midnight-{}", date.format_ymd());
            div()
                .debug_selector(move || sel.clone())
                .h(px(h))
                .pt(px(12.))
                .pb(px(6.))
                .pl(px(left_pad))
                .text_size(px(11.))
                .line_height(px(16.))
                .text_color(theme::faint())
                .child(date.long_label().to_uppercase())
                .into_any_element()
        }
        FeedItem::MoreRow {
            session_key,
            target,
            omitted,
            loading,
            error,
            ..
        } => {
            let left_pad = if compact { 106. } else { 128. };
            let key = *session_key;
            let target = *target;
            let target_tag = match target {
                GapTarget::Before => "before",
                GapTarget::Middle { .. } => "middle",
                GapTarget::After => "after",
            };
            let sel = format!("history-feed-more-{target_tag}-{idx}");
            let label = if *loading {
                "Loading more plays…".to_owned()
            } else if error.is_some() {
                "Could not load more plays — Try again".to_owned()
            } else if let Some(n) = omitted {
                plural(*n, "more play")
            } else {
                "More plays".to_owned()
            };
            let text_color = if error.is_some() {
                theme::ink()
            } else {
                theme::faint()
            };
            let mut row = div()
                .id(("history-feed-more", idx))
                .debug_selector(move || sel.clone())
                .w_full()
                .h(px(h))
                .pl(px(left_pad))
                .border_b_1()
                .border_color(theme::line())
                .flex()
                .items_center()
                .text_size(px(12.5))
                .text_color(text_color)
                .child(label.clone());
            if !*loading {
                row = row
                    .keyboard_button(label, theme::focus_ring())
                    .cursor_pointer()
                    .hover(|s| s.text_color(theme::ink()))
                    .active(theme::pressed)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.open_gap(key, target, cx);
                    }));
            }
            row.into_any_element()
        }
        FeedItem::PlayRow { loc, play_id, .. } => {
            let Some(entry) = feed.play_at(*loc) else {
                return div().h(px(h)).into_any_element();
            };
            let play = &entry.play.play;
            let track = &play.track;
            let play_id = *play_id;
            let is_context = feed.what != HistoryWhat::All && entry.matched == Some(false);
            let is_marked = feed.marked_play == Some(play_id);
            let time_str = play
                .played_at_ms
                .and_then(|ms| format_local_time(ms, play.utc_offset_minutes, hour12))
                .unwrap_or_default();
            let title = track
                .title
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Untitled".to_owned());
            let artist = track.artist.clone().unwrap_or_default();
            let album = track.album.clone().unwrap_or_default();
            let seed = if !album.is_empty() {
                album.as_str()
            } else if !artist.is_empty() {
                artist.as_str()
            } else {
                title.as_str()
            };
            let thumb = small_pic(
                thumbs,
                track.image_id.map(Id::from),
                seed,
                false,
                PLAY_THUMB_SIZE,
                THUMB_PX,
            );
            let tag = play_mark_label(entry);
            let time_w = if compact { 58. } else { 64. };
            let gap = if compact { 8. } else { 16. };

            let title_el = if let Some(music) = play_song_music(track, &title, &artist, &album) {
                div()
                    .id(("history-play-song", idx))
                    .keyboard_button(title.clone(), theme::focus_ring())
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .text_size(px(14.))
                    .text_color(theme::ink())
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_what_at_play(
                            HistoryWhat::Subject(Arc::clone(&music)),
                            play_id,
                            cx,
                        );
                    }))
                    .child(title)
                    .into_any_element()
            } else {
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .text_size(px(14.))
                    .text_color(theme::ink())
                    .child(title)
                    .into_any_element()
            };

            let artist_el = if let Some(artist_sub) = track.artist_subject.clone()
                && !artist.is_empty()
            {
                let music = Arc::new(ChosenMusic::new(artist_sub, artist.clone(), None, None));
                div()
                    .id(("history-play-artist", idx))
                    .keyboard_button(artist.clone(), theme::focus_ring())
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.))
                    .text_color(theme::dim())
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_what_at_play(
                            HistoryWhat::Subject(Arc::clone(&music)),
                            play_id,
                            cx,
                        );
                    }))
                    .child(artist)
                    .into_any_element()
            } else {
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.))
                    .text_color(theme::dim())
                    .child(artist)
                    .into_any_element()
            };

            let album_el = (!hide_album).then(|| {
                if let Some(music) = play_album_music(track, &album) {
                    div()
                        .id(("history-play-album", idx))
                        .keyboard_button(album.clone(), theme::focus_ring())
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .text_color(theme::dim())
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.choose_what_at_play(
                                HistoryWhat::Subject(Arc::clone(&music)),
                                play_id,
                                cx,
                            );
                        }))
                        .child(album)
                        .into_any_element()
                } else {
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .text_color(theme::dim())
                        .child(album)
                        .into_any_element()
                }
            });

            let sel = format!("history-play-{play_id}");
            let mut row = div()
                .debug_selector(move || sel.clone())
                .w_full()
                .h(px(h))
                .px(px(6.))
                .border_b_1()
                .border_color(theme::line())
                .when(is_context, |r| r.opacity(0.5))
                .when(is_marked, |r| r.bg(tint()).rounded(px(6.)))
                .flex()
                .items_center()
                .gap(px(gap))
                .child(
                    div()
                        .flex_none()
                        .w(px(time_w))
                        .text_size(px(12.5))
                        .font_features(crate::bar::tabular())
                        .whitespace_nowrap()
                        .text_color(theme::faint())
                        .child(time_str),
                )
                .child(thumb)
                .child(
                    div()
                        .flex_grow(if compact { 1. } else { 1.3 })
                        .flex_basis(px(0.))
                        .min_w_0()
                        .flex()
                        .child(title_el),
                )
                .child(
                    div()
                        .flex_grow(if compact { 0.7 } else { 1. })
                        .flex_basis(px(0.))
                        .min_w_0()
                        .flex()
                        .child(artist_el),
                );
            if let Some(al) = album_el {
                row = row.child(
                    div()
                        .flex_grow(1.)
                        .flex_basis(px(0.))
                        .min_w_0()
                        .flex()
                        .child(al),
                );
            }
            if !compact {
                let mut tag_el = div()
                    .flex_none()
                    .w(px(76.))
                    .flex()
                    .justify_end()
                    .text_size(px(12.))
                    .whitespace_nowrap()
                    .text_color(theme::acc())
                    .child(tag);
                if !tag.is_empty() {
                    tag_el = tag_el.debug_selector(move || format!("history-play-tag-{play_id}"));
                }
                row = row.child(tag_el);
            }
            row.into_any_element()
        }
    }
}

fn play_mark_label(entry: &HistorySessionPlay) -> &'static str {
    if entry.play.first_artist_play {
        "New artist"
    } else if entry.play.first_song_play {
        "First play"
    } else {
        ""
    }
}

pub(super) fn play_song_music(
    track: &ritornel_contract::PlayedTrack,
    title: &str,
    artist: &str,
    album: &str,
) -> Option<Arc<ChosenMusic>> {
    let song_sub = track.song_subject.clone()?;
    let mut music = ChosenMusic::new(
        song_sub,
        title.to_owned(),
        track.image_id,
        track.dominant_color,
    );
    let artist_crumb = track.artist_subject.clone().map(|sub| SubjectCrumb {
        subject: sub,
        name: artist.to_owned(),
        image_id: None,
        dominant_color: None,
        artist: None,
    });
    if let Some(album_sub) = track.album_subject.clone()
        && !album.is_empty()
    {
        music.album = Some(SubjectCrumb {
            subject: album_sub,
            name: album.to_owned(),
            image_id: track.image_id,
            dominant_color: track.dominant_color,
            artist: None,
        });
    }
    music.artist = artist_crumb;
    Some(Arc::new(music))
}

fn play_album_music(
    track: &ritornel_contract::PlayedTrack,
    album: &str,
) -> Option<Arc<ChosenMusic>> {
    if album.is_empty() {
        return None;
    }
    let album_sub = track.album_subject.clone()?;
    Some(Arc::new(ChosenMusic::new(
        album_sub,
        album.to_owned(),
        track.image_id,
        track.dominant_color,
    )))
}

fn estimate_lists_height(page: &HistoryPage, view: &ViewSnapshot, left_w: f32) -> f32 {
    let row_h = WallStyle::List.row_height();
    let list_rows = |kind: ListKind| -> usize {
        let limit = row_limit(page.expanded.get(kind));
        let ready_len = match kind {
            ListKind::Artists => view.artists.ready().map(|s| s.items.len()),
            ListKind::Albums => view.albums.ready().map(|s| s.items.len()),
            ListKind::Songs => view.songs.ready().map(|s| s.items.len()),
        };
        ready_len
            .map(|n| n.min(limit).max(1))
            .unwrap_or_else(|| music_placeholder_rows(page.expanded.get(kind), None))
    };
    let neighbor_rows = |dir: NeighborDirection| -> usize {
        let expanded = page.expanded.get_neighbor(dir);
        let limit = row_limit(expanded);
        let ready_len = page
            .neighbors_for_current()
            .and_then(|snap| snap.slot(dir).ready())
            .map(|s| s.items.len());
        ready_len
            .map(|n| n.min(limit).max(1))
            .unwrap_or_else(|| music_placeholder_rows(expanded, None))
    };
    let list_h = |rows: usize| 34. + rows as f32 * row_h;
    let lists_h = match page.what.kind() {
        WhatKind::Song if page.when == HistoryWhen::AllTime => {
            let next = list_h(neighbor_rows(NeighborDirection::Next));
            let before = list_h(neighbor_rows(NeighborDirection::Previous));
            if left_w >= TWO_COLS {
                next.max(before)
            } else {
                next + ROW_GAP + before
            }
        }
        WhatKind::Song => 0.,
        WhatKind::All => {
            let a = list_h(list_rows(ListKind::Artists));
            let al = list_h(list_rows(ListKind::Albums));
            let s_rows = list_rows(ListKind::Songs);
            if left_w >= THREE_COLS {
                a.max(al).max(list_h(s_rows))
            } else if left_w >= TWO_COLS {
                a.max(al) + ROW_GAP + list_h(s_rows.div_ceil(2))
            } else {
                a + al + list_h(s_rows) + 2. * ROW_GAP
            }
        }
        WhatKind::Artist => {
            let al = list_h(list_rows(ListKind::Albums));
            let s = list_h(list_rows(ListKind::Songs));
            if left_w >= TWO_COLS {
                al.max(s)
            } else {
                al + ROW_GAP + s
            }
        }
        WhatKind::Album => list_h(list_rows(ListKind::Songs)),
    };
    lists_h.max(330.)
}

/// Splits `items` into two columns flowing top-to-bottom (matching CSS `columns: 2`).
fn two_column_flow(mut items: Vec<Div>) -> Div {
    let mid = items.len().div_ceil(2);
    let right = items.split_off(mid);
    div()
        .flex()
        .items_start()
        .gap(px(COL_GAP))
        .child(div().flex_1().min_w_0().flex().flex_col().children(items))
        .child(div().flex_1().min_w_0().flex().flex_col().children(right))
}

fn empty_list_note() -> Div {
    div()
        .py(px(18.))
        .text_size(px(theme::text::BODY))
        .text_color(theme::dim())
        .child("None.")
}

fn lined_row(inner: impl IntoElement) -> Div {
    div().border_b_1().border_color(theme::line()).child(inner)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RowSubtitle {
    dim: String,
    accent: Option<String>,
}

impl RowSubtitle {
    fn dim(text: String) -> Self {
        Self {
            dim: text,
            accent: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.dim.is_empty() && self.accent.as_deref().is_none_or(str::is_empty)
    }
}

fn music_row(
    (prefix, idx): (&'static str, usize),
    pic: Div,
    title: String,
    subtitle: RowSubtitle,
    metric: Option<(u64, &'static str)>,
    clickable: bool,
) -> Stateful<Div> {
    let row_h = WallStyle::List.row_height();
    let sub_el = (!subtitle.is_empty()).then(|| match (subtitle.dim.is_empty(), subtitle.accent) {
        (false, Some(note)) => div()
            .flex()
            .items_center()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(theme::text::LABEL))
            .line_height(px(17.))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(theme::dim())
                    .child(subtitle.dim),
            )
            .child(div().flex_none().text_color(theme::dim()).child(" · "))
            .child(div().flex_none().text_color(theme::acc()).child(note)),
        (true, Some(note)) => div()
            .text_size(px(theme::text::LABEL))
            .line_height(px(17.))
            .text_color(theme::acc())
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .child(note),
        (_, None) => div()
            .text_size(px(theme::text::LABEL))
            .line_height(px(17.))
            .text_color(theme::dim())
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .child(subtitle.dim),
    });
    div()
        .id((prefix, idx))
        .debug_selector(move || format!("{prefix}-{idx}"))
        .h(px(row_h))
        .px(px(6.))
        .mx(px(-6.))
        .flex()
        .items_center()
        .gap(px(12.))
        .when(clickable, |row| {
            row.cursor_pointer()
                .rounded(px(8.))
                .hover(theme::hovered)
                .active(theme::pressed)
        })
        .child(pic)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(theme::text::ROW_TITLE))
                        .line_height(px(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::ink())
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(title),
                )
                .children(sub_el),
        )
        .when_some(metric, |row, (count, unit)| {
            row.child(metric_column(count, unit))
        })
}

#[allow(clippy::too_many_arguments)]
fn time_row(
    id: impl Into<gpui::ElementId>,
    selector: Option<String>,
    label: String,
    days_label: String,
    bars: &[u64],
    split_bars: Option<&[Vec<u64>]>,
    plays: u64,
    palette: &RiverPalette,
    col_width: f32,
    clickable: bool,
) -> Stateful<Div> {
    let row_h = WallStyle::List.row_height();
    let show_spark = col_width >= 380. && !bars.is_empty();
    let label_w = if col_width < 600. { 120. } else { 150. };
    let spark_w = (col_width * 0.28).clamp(86., 190.);
    div()
        .id(id)
        .when_some(selector, |el, sel| el.debug_selector(move || sel.clone()))
        .h(px(row_h))
        .px(px(6.))
        .mx(px(-6.))
        .flex()
        .items_center()
        .gap(px(12.))
        .when(clickable, |row| {
            row.cursor_pointer()
                .rounded(px(8.))
                .hover(theme::hovered)
                .active(theme::pressed)
        })
        .child(
            div()
                .w(px(label_w))
                .flex_none()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(theme::text::ROW_TITLE))
                        .line_height(px(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_features(crate::bar::tabular())
                        .text_color(theme::ink())
                        .child(label),
                )
                .when(!days_label.is_empty(), |col| {
                    col.child(
                        div()
                            .text_size(px(theme::text::LABEL))
                            .line_height(px(17.))
                            .font_features(crate::bar::tabular())
                            .text_color(theme::dim())
                            .child(days_label),
                    )
                }),
        )
        .child(div().flex_1().min_w_0())
        .when(show_spark, |row| {
            row.child(spark_bars(bars, split_bars, palette, spark_w))
        })
        .child(metric_column(plays, "play"))
}

fn spark_bars(
    values: &[u64],
    split_bars: Option<&[Vec<u64>]>,
    palette: &RiverPalette,
    width: f32,
) -> Div {
    const HEIGHT: f32 = 26.;
    let peak = values.iter().copied().max().unwrap_or(0);
    let mut row = div()
        .flex_none()
        .w(px(width))
        .h(px(HEIGHT))
        .flex()
        .items_end()
        .gap(px(1.))
        .border_b_1()
        .border_color(theme::line());
    for (bin_idx, &value) in values.iter().enumerate() {
        let bar_h = if peak > 0 && value > 0 {
            ((value as f32 / peak as f32) * (HEIGHT - 1.))
                .round()
                .max(2.)
        } else {
            0.
        };
        let split = split_bars
            .and_then(|bins| bins.get(bin_idx))
            .filter(|layers| bar_h > 0. && layers.iter().any(|&v| v > 0));
        row = row.child(
            div()
                .flex_1()
                .min_w(px(1.))
                .h_full()
                .flex()
                .items_end()
                .when_some(split, |slot, layers| {
                    let sum: u64 = layers.iter().sum();
                    let segments = layers
                        .iter()
                        .enumerate()
                        .rev()
                        .filter(|&(_, &q)| q > 0)
                        .map(|(k, &q)| {
                            let color = palette.bands.get(k).copied().unwrap_or(palette.chart);
                            let seg_h = (bar_h * q as f32 / sum.max(1) as f32).max(1.);
                            div().w_full().h(px(seg_h)).bg(color)
                        });
                    slot.child(
                        div()
                            .w_full()
                            .h(px(bar_h))
                            .rounded_t(px(1.5))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .children(segments),
                    )
                })
                .when(split.is_none() && bar_h > 0., |slot| {
                    slot.child(
                        div()
                            .w_full()
                            .h(px(bar_h))
                            .rounded_t(px(1.5))
                            .bg(palette.chart),
                    )
                }),
        );
    }
    row
}

fn metric_column(count: u64, unit: &'static str) -> Div {
    let label = if count == 1 {
        unit.to_owned()
    } else {
        format!("{unit}s")
    };
    div()
        .flex_none()
        .min_w(px(56.))
        .flex()
        .flex_col()
        .items_end()
        .font_features(crate::bar::tabular())
        .child(
            div()
                .text_size(px(17.))
                .line_height(px(20.))
                .font_weight(FontWeight::BOLD)
                .text_color(theme::ink())
                .child(thousands(count)),
        )
        .child(
            div()
                .text_size(px(11.))
                .line_height(px(13.))
                .text_color(theme::faint())
                .child(label),
        )
}

fn primary_metric(plays: u64, days: Option<u64>, lens: HistoryLens) -> Option<(u64, &'static str)> {
    match lens {
        HistoryLens::MostDays => days.map(|d| (d, "day")),
        HistoryLens::MostPlayed
        | HistoryLens::New
        | HistoryLens::CameBack
        | HistoryLens::OnlyThen
        | HistoryLens::GoneQuiet => Some((plays, "play")),
    }
}

fn format_away_span(days: i64) -> Option<String> {
    if days <= 0 {
        return None;
    }
    if days < 60 {
        return Some(plural(days as u64, "day"));
    }
    if days < 345 {
        let months = ((days as f64 / 30.4375).round() as u64).clamp(2, 11);
        return Some(plural(months, "month"));
    }
    let half_years = ((days as f64 / 182.625).round() as u64).max(2);
    Some(match half_years {
        2 => "a year".to_owned(),
        3 => "a year and a half".to_owned(),
        h if h.is_multiple_of(2) => plural(h / 2, "year"),
        h => format!("{}½ years", h / 2),
    })
}

fn lens_subtitle(lead: &str, heard: &Heard, lens: HistoryLens) -> RowSubtitle {
    match lens {
        HistoryLens::MostPlayed => {
            let tail = heard
                .days
                .filter(|&d| d > 0)
                .map_or_else(String::new, |d| plural(d, "day"));
            RowSubtitle::dim(join_subtitle(lead, tail))
        }
        HistoryLens::MostDays => RowSubtitle::dim(join_subtitle(lead, plural(heard.plays, "play"))),
        HistoryLens::New => {
            let note = heard
                .lifetime_first_played_date
                .as_deref()
                .or(heard.first_played_date.as_deref())
                .and_then(CalendarDate::parse_ymd)
                .map(|d| format!("First played {}", d.short_month_day()));
            RowSubtitle {
                dim: lead.to_owned(),
                accent: note,
            }
        }
        HistoryLens::CameBack => {
            let earlier = heard
                .last_played_before_scope
                .as_deref()
                .and_then(CalendarDate::parse_ymd);
            let later = heard
                .first_played_date
                .as_deref()
                .and_then(CalendarDate::parse_ymd);
            let note = earlier
                .zip(later)
                .and_then(|(a, b)| format_away_span(CalendarDate::days_between(a, b)))
                .map(|span| format!("After {span} away"));
            RowSubtitle {
                dim: lead.to_owned(),
                accent: note,
            }
        }
        HistoryLens::OnlyThen => {
            let note = match heard.days.filter(|&d| d > 0) {
                Some(d) => format!("{}, never since", plural(d, "day")),
                None => "Never since".to_owned(),
            };
            RowSubtitle {
                dim: lead.to_owned(),
                accent: Some(note),
            }
        }
        HistoryLens::GoneQuiet => {
            let note = heard
                .lifetime_last_played_date
                .as_deref()
                .or(heard.last_played_date.as_deref())
                .and_then(CalendarDate::parse_ymd)
                .map(|d| format!("Last played {}", d.short_month_year()));
            RowSubtitle {
                dim: lead.to_owned(),
                accent: note,
            }
        }
    }
}

fn join_subtitle(lead: &str, tail: String) -> String {
    match (lead.is_empty(), tail.is_empty()) {
        (true, true) => String::new(),
        (false, true) => lead.to_owned(),
        (true, false) => tail,
        (false, false) => format!("{lead} · {tail}"),
    }
}

fn music_pic(thumbs: &mut ImageCache, art: Option<Id>, seed: &str, round: bool) -> Div {
    small_pic(thumbs, art, seed, round, WallStyle::List.side(), THUMB_PX)
}

/// Renders a square or round artwork thumbnail at `side` points with gradient+initial fallback.
pub(super) fn small_pic(
    thumbs: &mut ImageCache,
    art: Option<Id>,
    seed: &str,
    round: bool,
    side: f32,
    px_size: u32,
) -> Div {
    let radius = if round {
        side / 2.
    } else if side >= 40. {
        6.
    } else {
        4.
    };
    let picture = art.and_then(|id| {
        thumbs.protect(id);
        thumbs.get(id, px_size)
    });
    let has_picture = picture.is_some();
    let (top, bottom) = theme::soft(seed);
    let initial: String = seed
        .chars()
        .find(|ch| ch.is_alphanumeric())
        .map(|ch| ch.to_uppercase().collect())
        .unwrap_or_default();
    let initial_size = if side >= 40. {
        14.
    } else if side >= 28. {
        11.5
    } else {
        9.5
    };

    div()
        .relative()
        .flex_none()
        .size(px(side))
        .rounded(px(radius))
        .overflow_hidden()
        .bg(linear_gradient(
            135.,
            linear_color_stop(top, 0.),
            linear_color_stop(bottom, 1.),
        ))
        .flex()
        .items_center()
        .justify_center()
        .when_some(picture, |box_el, pic| {
            box_el.child(
                img(pic)
                    .absolute()
                    .inset_0()
                    .size(px(side))
                    .rounded(px(radius))
                    .object_fit(ObjectFit::Cover),
            )
        })
        .when(!has_picture && !initial.is_empty(), |box_el| {
            box_el.child(
                div()
                    .text_size(px(initial_size))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::on_media::initial())
                    .child(initial),
            )
        })
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded(px(radius))
                .border_1()
                .border_color(theme::on_media::art_edge()),
        )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn expand_label_handles_collapsed_expanded_and_small_lists() {
        assert_eq!(expand_label(0, false), None);
        assert_eq!(expand_label(6, false), None);
        assert_eq!(expand_label(6, true), None);
        assert_eq!(expand_label(18, false).as_deref(), Some("Show all 18"));
        assert_eq!(expand_label(60, false).as_deref(), Some("Show all 60"));
        assert_eq!(
            expand_label(10_199, false).as_deref(),
            Some("Show 60 of 10,199")
        );
        assert_eq!(expand_label(10_199, true).as_deref(), Some("Show fewer"));
    }

    #[test]
    fn primary_and_lens_subtitles_match_each_lens() {
        let base = Heard {
            plays: 120,
            days: Some(45),
            first_played_date: Some("2024-04-14".into()),
            last_played_date: Some("2024-09-02".into()),
            lifetime_plays: Some(150),
            lifetime_first_played_date: Some("2019-01-12".into()),
            lifetime_last_played_date: Some("2019-11-08".into()),
            last_played_before_scope: Some("2021-10-01".into()),
            ..Default::default()
        };
        assert_eq!(
            primary_metric(120, Some(45), HistoryLens::MostPlayed),
            Some((120, "play"))
        );
        assert_eq!(
            lens_subtitle("", &base, HistoryLens::MostPlayed),
            RowSubtitle::dim("45 days".into())
        );
        assert_eq!(
            primary_metric(120, Some(45), HistoryLens::MostDays),
            Some((45, "day"))
        );
        assert_eq!(
            primary_metric(120, None, HistoryLens::MostDays),
            None,
            "unknown days under MostDays must draw nothing rather than 0"
        );
        assert_eq!(
            lens_subtitle("Ada", &base, HistoryLens::MostDays),
            RowSubtitle::dim("Ada · 120 plays".into())
        );
        assert_eq!(
            lens_subtitle("Ada", &base, HistoryLens::New),
            RowSubtitle {
                dim: "Ada".into(),
                accent: Some("First played Jan 12".into()),
            }
        );
        assert_eq!(
            lens_subtitle("", &base, HistoryLens::CameBack),
            RowSubtitle {
                dim: String::new(),
                accent: Some("After 2½ years away".into()),
            }
        );
        assert_eq!(
            lens_subtitle("Ada", &base, HistoryLens::OnlyThen),
            RowSubtitle {
                dim: "Ada".into(),
                accent: Some("45 days, never since".into()),
            }
        );
        assert_eq!(
            lens_subtitle("", &base, HistoryLens::GoneQuiet),
            RowSubtitle {
                dim: String::new(),
                accent: Some("Last played Nov 2019".into()),
            }
        );

        let zero_days = Heard {
            plays: 3,
            days: Some(0),
            ..Default::default()
        };
        assert_eq!(
            lens_subtitle("", &zero_days, HistoryLens::MostPlayed),
            RowSubtitle::dim(String::new())
        );
        assert_eq!(
            lens_subtitle("", &zero_days, HistoryLens::OnlyThen),
            RowSubtitle {
                dim: String::new(),
                accent: Some("Never since".into()),
            }
        );
        assert_eq!(format_away_span(0), None);
        assert_eq!(format_away_span(1).as_deref(), Some("1 day"));
        assert_eq!(format_away_span(45).as_deref(), Some("45 days"));
        assert_eq!(format_away_span(59).as_deref(), Some("59 days"));
        assert_eq!(format_away_span(60).as_deref(), Some("2 months"));
        assert_eq!(format_away_span(120).as_deref(), Some("4 months"));
        assert_eq!(format_away_span(344).as_deref(), Some("11 months"));
        assert_eq!(format_away_span(345).as_deref(), Some("a year"));
        assert_eq!(format_away_span(364).as_deref(), Some("a year"));
        assert_eq!(format_away_span(365).as_deref(), Some("a year"));
        assert_eq!(format_away_span(456).as_deref(), Some("a year"));
        assert_eq!(format_away_span(457).as_deref(), Some("a year and a half"));
        assert_eq!(format_away_span(639).as_deref(), Some("a year and a half"));
        assert_eq!(format_away_span(640).as_deref(), Some("2 years"));
        assert_eq!(format_away_span(729).as_deref(), Some("2 years"));
        assert_eq!(format_away_span(730).as_deref(), Some("2 years"));
        assert_eq!(format_away_span(821).as_deref(), Some("2 years"));
        assert_eq!(format_away_span(822).as_deref(), Some("2½ years"));
        assert_eq!(format_away_span(1005).as_deref(), Some("3 years"));
        assert_eq!(join_subtitle("Ada", "12 days".into()), "Ada · 12 days");
        assert_eq!(join_subtitle("Ada", String::new()), "Ada");
    }

    #[test]
    fn placeholder_row_counts_respect_known_totals_and_active_years() {
        use ritornel_contract::{HistorySpan, SpanBucket, SpanLayerPlays, SpanSeries};

        assert_eq!(music_placeholder_rows(true, Some(8)), 8);
        assert_eq!(music_placeholder_rows(true, Some(200)), 60);
        assert_eq!(music_placeholder_rows(true, None), 6);
        assert_eq!(music_placeholder_rows(false, Some(200)), 6);
        assert_eq!(music_placeholder_rows(false, Some(3)), 3);

        assert_eq!(time_placeholder_rows(HistoryWhen::AllTime, None), 4);
        assert_eq!(time_placeholder_rows(HistoryWhen::Year(2020), None), 12);

        let mk = |period: &str, plays: u64| SpanBucket {
            period: period.to_owned(),
            plays,
            days: 1,
            first_played_at_ms: None,
            first_utc_offset_minutes: None,
            last_played_at_ms: None,
            last_utc_offset_minutes: None,
            layers: vec![SpanLayerPlays { series: 0, plays }],
            top: None,
        };
        let span = HistorySpan {
            about: None,
            today_date: "2021-12-31".into(),
            plays: 12,
            days: 3,
            first_played_date: Some("2020-02-01".into()),
            last_played_date: Some("2021-05-01".into()),
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets: vec![mk("2020-02", 5), mk("2020-08", 3), mk("2021-05", 4)],
            series: vec![SpanSeries {
                subject: None,
                name: "2020".into(),
                cohort_year: Some(2020),
                plays: 100,
                image_id: None,
                dominant_color: None,
            }],
            library_revision: 1,
        };
        let cal = CalendarStream::from_all_music_span(&span);
        assert_eq!(
            cal.as_ref()
                .map(|c| time_placeholder_rows(HistoryWhen::AllTime, Some(c))),
            Some(2)
        );
        assert_eq!(
            cal.as_ref()
                .map(|c| time_placeholder_rows(HistoryWhen::Year(2020), Some(c))),
            Some(2)
        );
        let feb_2020 = HistoryWhen::month(2020, 2).unwrap();
        let jan_2020 = HistoryWhen::month(2020, 1).unwrap();
        let nov_2020 = HistoryWhen::month(2020, 11).unwrap();
        assert_eq!(time_placeholder_rows(feb_2020, None), 6);
        assert_eq!(
            cal.as_ref()
                .map(|c| time_placeholder_rows(feb_2020, Some(c))),
            Some(5)
        );
        assert_eq!(
            cal.as_ref()
                .map(|c| time_placeholder_rows(jan_2020, Some(c))),
            Some(0)
        );
        assert_eq!(
            empty_period_message(&HistoryWhat::All, nov_2020),
            "Nothing was played in November 2020."
        );
    }

    #[gpui::test]
    fn active_day_row_and_strip_cell_are_clickable_while_silent_strip_cell_is_inert(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{CursorStyle, Modifiers, MouseButton, Render, VisualContext as _, Window};

        struct Probe;

        impl Render for Probe {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let palette = RiverPalette::from_accent(theme::acc(), theme::bg(), 1, true);
                let march = Month::new(3).unwrap();
                let entry = DayRow {
                    day: 4,
                    plays: 10,
                    first_played_at_ms: None,
                    first_utc_offset_minutes: None,
                    last_played_at_ms: None,
                    last_utc_offset_minutes: None,
                    has_hours: false,
                    hours: [0; 24],
                    hour_layers: Vec::new(),
                    layers: Vec::new(),
                };
                let (mut day_el, _) = day_row(2016, march, &entry, &palette, 600., false);
                let (mut active_strip, _) = strip_day_cell(
                    (2016, march, 4),
                    10,
                    &[],
                    Some(30.),
                    DayCellStyle {
                        bar_w: 10.,
                        bar_radius: 3.,
                        label_size: 12.,
                        hide_label: false,
                        selected: false,
                        head_at: None,
                    },
                    &palette,
                );
                let (mut zero_strip, _) = strip_day_cell(
                    (2016, march, 5),
                    0,
                    &[],
                    None,
                    DayCellStyle {
                        bar_w: 10.,
                        bar_radius: 3.,
                        label_size: 12.,
                        hide_label: false,
                        selected: false,
                        head_at: None,
                    },
                    &palette,
                );
                assert_eq!(
                    day_el.interactivity().base_style.mouse_cursor,
                    Some(CursorStyle::PointingHand)
                );
                assert_eq!(
                    active_strip.interactivity().base_style.mouse_cursor,
                    Some(CursorStyle::PointingHand)
                );
                assert_eq!(zero_strip.interactivity().base_style.mouse_cursor, None);

                div()
                    .w(px(640.))
                    .h(px(320.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(div().debug_selector(|| "probe-day".into()).child(day_el))
                    .child(
                        div()
                            .debug_selector(|| "probe-active-strip".into())
                            .w(px(40.))
                            .h(px(DAY_SLOT_HEIGHT))
                            .child(active_strip),
                    )
                    .child(
                        div()
                            .debug_selector(|| "probe-zero-strip".into())
                            .w(px(40.))
                            .h(px(DAY_SLOT_HEIGHT))
                            .child(zero_strip),
                    )
            }
        }

        let (_, cx) = cx.add_window_view(|_, _| Probe);
        cx.simulate_window_resize(cx.window_handle(), size(px(640.), px(320.)));
        assert!(cx.refresh().is_ok());

        let day_box = cx.debug_bounds("probe-day").unwrap();
        let active_box = cx.debug_bounds("probe-active-strip").unwrap();
        let zero_box = cx.debug_bounds("probe-zero-strip").unwrap();

        let quads_in = |cx: &mut gpui::VisualTestContext, region: Bounds<gpui::Pixels>| {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let scaled = region.scale(window.scale_factor());
                window
                    .rendered_scene()
                    .quads
                    .iter()
                    .filter(|q| scaled.contains(&q.bounds.center()))
                    .map(|q| (q.bounds, q.background))
                    .collect::<Vec<_>>()
            })
        };

        cx.simulate_mouse_move(point(px(600.), px(300.)), None, Modifiers::none());
        let day_idle = quads_in(cx, day_box);
        let active_idle = quads_in(cx, active_box);
        let zero_idle = quads_in(cx, zero_box);

        // Active Days row paints hover + press styles.
        cx.simulate_mouse_move(day_box.center(), None, Modifiers::none());
        let day_hover = quads_in(cx, day_box);
        assert_ne!(day_hover, day_idle, "Days row must paint hover style");
        cx.simulate_mouse_down(day_box.center(), MouseButton::Left, Modifiers::none());
        assert_ne!(
            quads_in(cx, day_box),
            day_hover,
            "Days row must paint press style"
        );
        cx.simulate_mouse_up(day_box.center(), MouseButton::Left, Modifiers::none());

        // Active strip day cell paints hover + press styles.
        cx.simulate_mouse_move(active_box.center(), None, Modifiers::none());
        let active_hover = quads_in(cx, active_box);
        assert_ne!(
            active_hover, active_idle,
            "active strip day cell must paint hover style"
        );
        cx.simulate_mouse_down(active_box.center(), MouseButton::Left, Modifiers::none());
        assert_ne!(
            quads_in(cx, active_box),
            active_hover,
            "active strip day cell must paint press style"
        );
        cx.simulate_mouse_up(active_box.center(), MouseButton::Left, Modifiers::none());

        // Zero-play strip day cell stays inert on hover and press.
        cx.simulate_mouse_move(zero_box.center(), None, Modifiers::none());
        assert_eq!(
            quads_in(cx, zero_box),
            zero_idle,
            "zero-play strip day cell must not paint hover style"
        );
        cx.simulate_mouse_down(zero_box.center(), MouseButton::Left, Modifiers::none());
        assert_eq!(
            quads_in(cx, zero_box),
            zero_idle,
            "zero-play strip day cell must not paint press style"
        );
        cx.simulate_mouse_up(zero_box.center(), MouseButton::Left, Modifiers::none());
    }
}
