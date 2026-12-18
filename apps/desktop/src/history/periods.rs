//! Month and Day period views, async track rankings, and Contract 19 fallback for History.

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, Rgba,
    StatefulInteractiveElement, Styled, div, linear_color_stop, linear_gradient, px,
};
use ritornel_contract::{
    AlbumTile, ArtistId, HeardAlbum, HeardArtist, HeardSong, HeardSongs, HistoryPlay, HistorySpan,
    Id, ReleaseGroupId,
};
use ritornel_ui::InteractiveExt as _;

use super::flow::{CalendarStream, Stage, Waters, lerp, mix_rgba, ramp};
use super::route::{
    DaySession, DirectoryKind, HistoryPeriod, HistorySubjectRef, days_in_month,
    format_clock_from_play, format_short_date, group_sessions, parse_ymd,
};
use super::views::{
    jump_date_button, lined_row, loading_notice, mini_sparkline, play_count_column, row_inner,
    section_heading, section_heading_all, split_columns, thumb, trailing_chevron, two_columns,
};
use super::{HistoryEvent, HistoryPage};
use crate::covers::ImageCache;
use crate::icons::icon;
use crate::library_header::DISPLAY_FONT;
use crate::theme;
use crate::words::{plural, thousands};

/// Expanded and compact pinned header heights for Month and Day screens.
pub(super) const PERIOD_TITLE_OPEN: f32 = 122.;
pub(super) const PERIOD_TITLE_COMPACT: f32 = 48.;

/// Primary Contract 20 read snapshot for a Year, Month, or Day period.
#[derive(Default)]
pub(super) struct PeriodRead {
    pub period: HistoryPeriod,
    pub span: Option<HistorySpan>,
    pub artists: Vec<HeardArtist>,
    pub artists_total: u64,
    pub albums: Vec<HeardAlbum>,
    pub albums_total: u64,
    pub plays: Vec<HistoryPlay>,
    /// Daily play counts keyed by day of month (`1..=31`), populated for Month views.
    pub day_counts: HashMap<u8, u64>,
    /// Per-artist daily play sparklines for Month views (or 12-month for Year views).
    pub artist_series: HashMap<String, Vec<u64>>,
    pub artist_art: HashMap<ArtistId, Id>,
    pub album_tiles: HashMap<ReleaseGroupId, AlbumTile>,
    pub loading: bool,
}

impl PeriodRead {
    pub(super) fn from_span_and_lists(
        period: HistoryPeriod,
        span: Option<HistorySpan>,
        artists: Vec<HeardArtist>,
        artists_total: u64,
        albums: Vec<HeardAlbum>,
        albums_total: u64,
        plays: Vec<HistoryPlay>,
    ) -> Self {
        let mut day_counts = HashMap::new();
        if let Some(sp) = &span {
            for bucket in &sp.buckets {
                if let Some((_, _, d)) = parse_ymd(&bucket.period) {
                    day_counts.insert(d, bucket.plays);
                }
            }
        }
        Self {
            period,
            span,
            artists,
            artists_total,
            albums,
            albums_total,
            plays,
            day_counts,
            artist_series: HashMap::new(),
            artist_art: HashMap::new(),
            album_tiles: HashMap::new(),
            loading: false,
        }
    }
}

/// Async song-ranking snapshot, loaded independently so slow lifetime queries never block.
#[derive(Default)]
pub(super) struct SongsRead {
    pub period: HistoryPeriod,
    pub data: Option<HeardSongs>,
    pub loading: bool,
}

/// Quiet fallback shown when visiting a Contract 20 period against a Contract 19 hub.
pub(super) fn render_v20_required(
    period: HistoryPeriod,
    waters: &Waters,
    gutter: f32,
    cx: &mut Context<HistoryPage>,
) -> Div {
    let parent = period.parent().unwrap_or(HistoryPeriod::Lifetime);
    let back_label = format!("Back to {}", parent.short_label());
    div()
        .px(px(gutter))
        .pt(px(56.))
        .flex()
        .flex_col()
        .gap(px(theme::space::LG))
        .max_w(px(520.))
        .child(
            div()
                .font_family(DISPLAY_FONT)
                .text_size(px(26.))
                .font_weight(theme::text::WEIGHT_SEMIBOLD)
                .text_color(theme::ink())
                .child(period.title()),
        )
        .child(
            div()
                .text_size(px(theme::text::BODY))
                .line_height(px(22.))
                .text_color(theme::dim())
                .child(
                    "This History view needs a newer Ritornel server. Update the hub to browse \
                     months, days, listening context, and artist, album, or track histories.",
                ),
        )
        .child(
            div()
                .id("history-v20-back")
                .mt(px(theme::space::SM))
                .w(px(180.))
                .h(px(theme::control::REGULAR))
                .px(px(theme::space::LG))
                .rounded(px(theme::radius::MD))
                .bg(theme::fill())
                .hover(theme::hovered_on_fill)
                .active(theme::pressed)
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(theme::space::SM))
                .on_click(cx.listener(move |page, _, _, cx| page.choose_period(parent, cx)))
                .child(icon("back", 12., waters.lit))
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(theme::ink())
                        .child(back_label),
                ),
        )
}

/// Scroll-coupled header for Month and Day screens.
pub(super) fn render_period_header(
    period: HistoryPeriod,
    cal: &CalendarStream,
    period_read: Option<&PeriodRead>,
    waters: &Waters,
    (fold_top, width, gutter): (f32, f32, f32),
    jump_open: bool,
    cx: &mut Context<HistoryPage>,
) -> (gpui::Stateful<Div>, f32) {
    let travel = (PERIOD_TITLE_OPEN - PERIOD_TITLE_COMPACT) * 1.4;
    let compact = Stage::at(ramp(fold_top, 0., travel)).eased().value();
    let header_h = lerp(PERIOD_TITLE_OPEN, PERIOD_TITLE_COMPACT, compact);
    let sub_opacity = (1. - ramp(compact, 0.06, 0.55)).clamp(0., 1.);
    let bg = theme::bg();
    let line = theme::line();
    let wash = linear_gradient(
        180.,
        linear_color_stop(waters.wash_top, 0.),
        linear_color_stop(bg, 1.),
    );

    let parent = period.parent().unwrap_or(HistoryPeriod::Lifetime);
    let parent_label = period
        .parent_label()
        .unwrap_or_else(|| "Lifetime".to_owned());
    let back_link = div()
        .id("history-period-back")
        .debug_selector(|| "history-period-back".into())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(theme::space::XXS))
        .px(px(theme::space::SM))
        .ml(px(-theme::space::SM))
        .h(px(22.))
        .rounded(px(theme::radius::SM))
        .cursor_pointer()
        .hover(theme::hovered)
        .active(theme::pressed)
        .on_click(cx.listener(move |page, _, _, cx| page.choose_period(parent, cx)))
        .child(icon("back", 12., waters.lit))
        .child(
            div()
                .text_size(px(theme::text::CONTROL))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .text_color(waters.lit)
                .whitespace_nowrap()
                .child(parent_label.clone()),
        );

    let display_size = match period {
        HistoryPeriod::Day(..) => {
            if width >= 1100. {
                42.
            } else if width >= 860. {
                34.
            } else {
                26.
            }
        }
        _ => {
            if width >= 1100. {
                50.
            } else if width >= 860. {
                42.
            } else {
                32.
            }
        }
    };
    let title_size = lerp(display_size, 18., compact);
    let title_h = lerp(display_size + 4., 24., compact);
    let title_track = lerp(-0.032, -0.018, compact);
    let heading = crate::tracked::tracked(
        period.title(),
        title_size,
        title_h,
        FontWeight::BOLD,
        theme::ink(),
        title_track,
    );

    let title_node = div()
        .id("history-period-title")
        .debug_selector(|| "history-period-title".into())
        .flex()
        .items_center()
        .gap(px(theme::space::SM))
        .px(px(theme::space::SM))
        .ml(px(-theme::space::SM))
        .rounded(px(theme::radius::MD))
        .cursor_pointer()
        .keyboard_disclosure("Jump to date", jump_open, theme::focus_ring())
        .hover(theme::hovered)
        .active(theme::pressed)
        .on_click(cx.listener(|page, _, _, cx| page.toggle_jump(cx)))
        .child(div().font_family(DISPLAY_FONT).child(heading))
        .child(icon("chevron", 14., theme::dim()));

    let jump_btn = jump_date_button("history-date-jump", true, waters, jump_open, cx);
    let day_by_day_btn = matches!(period, HistoryPeriod::Month(..)).then(|| {
        div()
            .id("month-jump-days")
            .debug_selector(|| "month-jump-days".into())
            .flex_none()
            .h(px(theme::control::POP_UP))
            .px(px(theme::space::MD))
            .rounded(px(theme::radius::MD))
            .bg(theme::fill())
            .hover(theme::hovered_on_fill)
            .active(theme::pressed)
            .cursor_pointer()
            .flex()
            .items_center()
            .text_size(px(theme::text::CONTROL))
            .font_weight(theme::text::WEIGHT_MEDIUM)
            .text_color(theme::dim())
            .whitespace_nowrap()
            .on_click(cx.listener(|page, _, _, cx| page.scroll_to_day_table(cx)))
            .child("Day by day")
    });

    let (primary_stat, secondary_stat) = period_stats(period, cal, period_read);
    let back_width = (parent_label.len() as f32 * 8.2 + 28.).clamp(78., 176.);
    let back_shift = Stage::at(compact).part(0., 0.45).eased().of(0., back_width);
    let lift = Stage::at(compact).part(0.35, 1.).eased().value();
    let row_top = lerp(34., (PERIOD_TITLE_COMPACT - 28.) / 2., lift);
    let sub_top = row_top + title_h + 2.;
    let back_top = lerp(10., (PERIOD_TITLE_COMPACT - 22.) / 2., compact);
    let rule_alpha = ramp(compact, 0.78, 1.);

    let header = div()
        .id("history-period-header")
        .absolute()
        .top_0()
        .left_0()
        .w(px(width))
        .h(px(header_h))
        .bg(wash)
        .block_mouse_except_scroll()
        .border_b_1()
        .border_color(Rgba {
            a: line.a * rule_alpha,
            ..line
        })
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .top(px(back_top))
                .left(px(gutter))
                .child(back_link),
        )
        .child(
            div()
                .absolute()
                .top(px(row_top))
                .left(px(gutter + back_shift))
                .right(px(gutter))
                .flex()
                .items_center()
                .gap(px(theme::space::MD))
                .child(title_node)
                .child(div().flex_1())
                .children(day_by_day_btn)
                .child(jump_btn),
        )
        .child(
            div()
                .absolute()
                .top(px(sub_top))
                .left(px(gutter))
                .right(px(gutter))
                .opacity(sub_opacity)
                .flex()
                .items_center()
                .gap(px(theme::space::MD))
                .text_size(px(15.))
                .font_features(crate::bar::tabular())
                .child(
                    div()
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(theme::ink())
                        .child(primary_stat),
                )
                .when_some(secondary_stat, |row, rest| {
                    row.child(div().text_color(theme::faint()).child("·"))
                        .child(div().text_color(theme::dim()).child(rest))
                }),
        );
    (header, header_h)
}

fn period_stats(
    period: HistoryPeriod,
    cal: &CalendarStream,
    read: Option<&PeriodRead>,
) -> (String, Option<String>) {
    match period {
        HistoryPeriod::Month(year, month) => {
            let plays = read
                .and_then(|r| r.span.as_ref().map(|s| s.plays))
                .unwrap_or_else(|| cal.month_plays(year, usize::from(month.saturating_sub(1))));
            let days = read.and_then(|r| r.span.as_ref().map(|s| s.days));
            (
                plural(plays, "play"),
                days.map(|d| plural(d, "listening day")),
            )
        }
        HistoryPeriod::Day(..) => {
            let plays = read
                .map(|r| {
                    r.span
                        .as_ref()
                        .map_or(r.plays.len() as u64, |s| s.plays.max(r.plays.len() as u64))
                })
                .unwrap_or(0);
            let time_span = read.and_then(|r| {
                let first = r.plays.first()?;
                let last = r.plays.last()?;
                let (s, _) = format_clock_from_play(&first.play);
                let (e, _) = format_clock_from_play(&last.play);
                if s == "–" {
                    None
                } else if r.plays.len() <= 1 || s == e {
                    Some(s)
                } else {
                    Some(format!("{s} – {e}"))
                }
            });
            (plural(plays, "play"), time_span)
        }
        _ => (String::new(), None),
    }
}

/// Renders the Month view: daily bar chart, period rankings, async tracks, and Day by day.
pub(super) fn render_month(
    page: &mut HistoryPage,
    (year, month): (i32, u8),
    waters: &Waters,
    (content, gutter, viewport): (f32, f32, f32),
    cx: &mut Context<HistoryPage>,
) -> Div {
    let loading = page
        .period_read
        .as_ref()
        .is_none_or(|r| r.period != HistoryPeriod::Month(year, month) || r.loading);
    if loading {
        return loading_notice(gutter, "Loading month…");
    }

    let day_table_y = std::rc::Rc::clone(&page.day_table_y);
    let HistoryPage {
        period_read: Some(read),
        songs_read,
        thumbs,
        day_hover,
        ..
    } = page
    else {
        return div();
    };

    let hovered_day = *day_hover;
    let total_days = days_in_month(year, month);
    let chart = render_month_chart(
        (year, month, total_days),
        &read.day_counts,
        hovered_day,
        waters,
        (content, viewport),
        cx,
    );

    let (two, left_w, right_w) = split_columns(content, 0.58);
    let heading_size = if two { 23. } else { 20. };

    let artists_col = (!read.artists.is_empty()).then(|| {
        render_period_artists(
            (&read.artists, read.artists_total),
            (&read.artist_art, &read.artist_series),
            thumbs,
            waters,
            (left_w, two, heading_size, usize::from(total_days)),
            (hovered_day.map(|d| usize::from(d.saturating_sub(1))), true),
            cx,
        )
    });

    let albums_block = (!read.albums.is_empty()).then(|| {
        render_period_albums(
            (&read.albums, read.albums_total),
            &read.album_tiles,
            thumbs,
            waters,
            true,
            (right_w, two, heading_size),
            cx,
        )
    });

    let songs_block = render_songs_section(
        songs_read,
        HistoryPeriod::Month(year, month),
        waters,
        heading_size,
        (false, None),
        cx,
    );

    let has_right = albums_block.is_some() || songs_block.is_some();
    let right_col = has_right.then(|| {
        div()
            .w(px(right_w))
            .flex()
            .flex_col()
            .gap(px(theme::space::XXL))
            .children(albums_block)
            .children(songs_block)
    });

    let rankings = match (artists_col, right_col) {
        (Some(left), Some(right)) => Some(two_columns(two, left, right)),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    };

    let day_table = render_day_table(
        (year, month, total_days),
        &read.day_counts,
        hovered_day,
        waters,
        content,
        heading_size,
        cx,
    )
    .map(|tbl| {
        let marker = gpui::canvas(
            move |bounds, _, _| {
                day_table_y.set(Some(f32::from(bounds.origin.y)));
            },
            |_, (), _, _| {},
        )
        .h(px(0.))
        .w_full();
        div().flex().flex_col().child(marker).child(tbl)
    });

    div()
        .px(px(gutter))
        .pt(px(theme::space::LG))
        .flex()
        .flex_col()
        .gap(px(36.))
        .child(chart)
        .children(rankings)
        .children(day_table)
}

fn render_month_chart(
    (year, month, total_days): (i32, u8, u8),
    day_counts: &HashMap<u8, u64>,
    hovered_day: Option<u8>,
    waters: &Waters,
    (content, viewport): (f32, f32),
    cx: &mut Context<HistoryPage>,
) -> Div {
    let peak = day_counts.values().copied().max().unwrap_or(0);
    let chart_h = (viewport * 0.22).clamp(104., 156.);
    let bar_gap = if content >= 900. { 6. } else { 3. };
    let bar_grad = linear_gradient(
        0.,
        linear_color_stop(mix_rgba(waters.lit, waters.ground, 0.30), 0.),
        linear_color_stop(waters.lit, 1.),
    );
    let muted_grad = linear_gradient(
        0.,
        linear_color_stop(
            Rgba {
                a: 0.48,
                ..mix_rgba(waters.lit, waters.ground, 0.35)
            },
            0.,
        ),
        linear_color_stop(
            Rgba {
                a: 0.56,
                ..waters.lit
            },
            1.,
        ),
    );
    let empty_fill = Rgba {
        a: if theme::dark() { 0.05 } else { 0.04 },
        ..theme::ink()
    };

    let mut bars = div()
        .w_full()
        .h(px(chart_h))
        .flex()
        .items_end()
        .gap(px(bar_gap));
    let mut axis = div()
        .w_full()
        .pt(px(theme::space::SM))
        .flex()
        .gap(px(bar_gap));

    for d in 1..=total_days {
        let plays = day_counts.get(&d).copied().unwrap_or(0);
        let active = plays > 0;
        let is_hovered = hovered_day == Some(d);
        let dimmed = hovered_day.is_some() && !is_hovered;
        let h = if peak > 0 && plays > 0 {
            ((plays as f32 / peak as f32) * (chart_h - 10.)).max(6.)
        } else {
            3.
        };
        bars = bars.child(
            div()
                .id(("month-day-bar", usize::from(d)))
                .debug_selector(move || format!("month-day-{year}-{month:02}-{d:02}"))
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .items_end()
                .when(active, |el| el.cursor_pointer())
                .on_hover(cx.listener(move |page, is_over: &bool, _, cx| {
                    if *is_over {
                        if page.day_hover != Some(d) {
                            page.day_hover = Some(d);
                            cx.notify();
                        }
                    } else if page.day_hover == Some(d) {
                        page.day_hover = None;
                        cx.notify();
                    }
                }))
                .when(active, |el| {
                    el.on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_period(HistoryPeriod::Day(year, month, d), cx);
                    }))
                })
                .child(
                    div()
                        .w_full()
                        .h(px(h))
                        .rounded_t(px(4.))
                        .when(active && !dimmed, |b| b.bg(bar_grad))
                        .when(active && dimmed, |b| b.bg(muted_grad))
                        .when(!active, |b| b.bg(empty_fill)),
                ),
        );

        let show_tick = d == 1 || d == total_days || (d % 5 == 0 && total_days - d >= 2);
        axis = axis.child(
            div()
                .flex_1()
                .min_w_0()
                .text_center()
                .text_size(px(11.5))
                .font_features(crate::bar::tabular())
                .text_color(if is_hovered {
                    waters.lit
                } else {
                    theme::faint()
                })
                .child(if show_tick || is_hovered {
                    d.to_string()
                } else {
                    String::new()
                }),
        );
    }

    let readout = hovered_day.map(|d| {
        let plays = day_counts.get(&d).copied().unwrap_or(0);
        div()
            .flex()
            .items_center()
            .gap(px(theme::space::SM))
            .text_size(px(theme::text::LABEL))
            .font_features(crate::bar::tabular())
            .child(
                div()
                    .font_weight(theme::text::WEIGHT_SEMIBOLD)
                    .text_color(waters.lit)
                    .child(format_short_date(year, month, d)),
            )
            .child(div().text_color(theme::faint()).child("·"))
            .child(div().text_color(theme::ink()).child(plural(plays, "play")))
    });

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(
            div()
                .h(px(22.))
                .mb(px(theme::space::SM))
                .flex()
                .items_center()
                .justify_end()
                .children(readout),
        )
        .child(bars)
        .child(axis)
}

fn render_day_table(
    (year, month, total_days): (i32, u8, u8),
    day_counts: &HashMap<u8, u64>,
    hovered_day: Option<u8>,
    waters: &Waters,
    content: f32,
    heading_size: f32,
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    let active_days: Vec<(u8, u64)> = (1..=total_days)
        .filter_map(|d| {
            let p = day_counts.get(&d).copied().unwrap_or(0);
            (p > 0).then_some((d, p))
        })
        .collect();
    if active_days.is_empty() {
        return None;
    }
    let peak = active_days.iter().map(|&(_, p)| p).max().unwrap_or(1);
    let bar_w = (content * 0.36).clamp(96., 340.);
    let bar_grad = linear_gradient(
        90.,
        linear_color_stop(mix_rgba(waters.lit, waters.ground, 0.22), 0.),
        linear_color_stop(waters.lit, 1.),
    );
    let lit_bg = Rgba {
        a: if theme::dark() { 0.12 } else { 0.09 },
        ..waters.lit
    };

    let mut rows = div().flex().flex_col();
    for (d, plays) in &active_days {
        let d = *d;
        let plays = *plays;
        let hovered = hovered_day == Some(d);
        let fill_w = ((plays as f32 / peak as f32) * bar_w).max(6.);
        let inner = row_inner(("day-row", usize::from(d)), 46., theme::space::SM, true)
            .when(hovered, |r| r.bg(lit_bg))
            .on_hover(cx.listener(move |page, is_over: &bool, _, cx| {
                if *is_over {
                    if page.day_hover != Some(d) {
                        page.day_hover = Some(d);
                        cx.notify();
                    }
                } else if page.day_hover == Some(d) {
                    page.day_hover = None;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |page, _, _, cx| {
                page.choose_period(HistoryPeriod::Day(year, month, d), cx);
            }))
            .child(
                div()
                    .w(px(110.))
                    .flex_none()
                    .text_size(px(theme::text::ROW_TITLE))
                    .font_weight(theme::text::WEIGHT_SEMIBOLD)
                    .text_color(if hovered { waters.lit } else { theme::ink() })
                    .child(format_short_date(year, month, d)),
            )
            .child(
                div()
                    .w(px(bar_w))
                    .h(px(6.))
                    .flex_none()
                    .rounded(px(3.))
                    .bg(theme::fill())
                    .overflow_hidden()
                    .child(div().h_full().w(px(fill_w)).rounded(px(3.)).bg(bar_grad)),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex_none()
                    .min_w(px(64.))
                    .text_right()
                    .text_size(px(theme::text::ROW_TITLE))
                    .font_weight(theme::text::WEIGHT_SEMIBOLD)
                    .font_features(crate::bar::tabular())
                    .text_color(theme::ink())
                    .child(plural(plays, "play")),
            )
            .child(trailing_chevron(true));
        rows = rows.child(lined_row(inner));
    }

    Some(
        div()
            .flex()
            .flex_col()
            .child(section_heading(
                "Day by day",
                heading_size,
                Some(plural(active_days.len() as u64, "active day")),
            ))
            .child(rows),
    )
}

/// Renders the Day view: summary banner, 24-hour clock strip, collapsible sessions, and rankings.
pub(super) fn render_day(
    page: &mut HistoryPage,
    (year, month, day): (i32, u8, u8),
    waters: &Waters,
    content: f32,
    gutter: f32,
    cx: &mut Context<HistoryPage>,
) -> Div {
    let target = HistoryPeriod::Day(year, month, day);
    let loading = page
        .period_read
        .as_ref()
        .is_none_or(|r| r.period != target || r.loading);
    if loading {
        return div().px(px(gutter)).pt(px(32.)).child(
            div()
                .text_size(px(theme::text::BODY))
                .text_color(theme::dim())
                .child("Loading day…"),
        );
    }

    let HistoryPage {
        period_read: Some(read),
        songs_read,
        thumbs,
        expanded_sessions,
        expand_all_sessions,
        session_hover,
        ..
    } = page
    else {
        return div();
    };

    if read.plays.is_empty() {
        return div().px(px(gutter)).pt(px(36.)).child(
            div()
                .text_size(px(theme::text::BODY))
                .text_color(theme::dim())
                .child(format!(
                    "No plays recorded on {}.",
                    format_short_date(year, month, day)
                )),
        );
    }

    let sessions = group_sessions(&read.plays);
    let one_artist =
        read.artists_total == 1 || (read.artists_total == 0 && read.artists.len() == 1);
    let intro = render_day_intro(read, songs_read, one_artist, waters, thumbs);
    let clock_strip = render_day_clock(&read.plays, &sessions, *session_hover, waters, content, cx);

    let (two, left_w, right_w) = split_columns(content, 0.58);
    let heading_size = if two { 23. } else { 20. };

    let sessions_col = render_day_sessions(
        &read.plays,
        &sessions,
        (one_artist, *expand_all_sessions),
        expanded_sessions,
        waters,
        (left_w, heading_size),
        cx,
    );

    let artists_block = (!one_artist && !read.artists.is_empty()).then(|| {
        let top = read.artists.get(..4).unwrap_or(&read.artists);
        render_period_artists(
            (top, read.artists_total),
            (&read.artist_art, &read.artist_series),
            thumbs,
            waters,
            (right_w, false, heading_size, 0),
            (None, false),
            cx,
        )
    });
    let album_cap = if one_artist { 6 } else { 4 };
    let albums_block = (!read.albums.is_empty()).then(|| {
        let top = read.albums.get(..album_cap).unwrap_or(&read.albums);
        render_period_albums(
            (top, read.albums_total),
            &read.album_tiles,
            thumbs,
            waters,
            true,
            (right_w, false, heading_size),
            cx,
        )
    });
    let songs_block = render_songs_section(
        songs_read,
        target,
        waters,
        heading_size,
        (one_artist, None),
        cx,
    );

    let right_col = div()
        .w(px(right_w))
        .flex()
        .flex_col()
        .gap(px(theme::space::XXL))
        .children(artists_block)
        .children(albums_block)
        .children(songs_block);

    div()
        .px(px(gutter))
        .pt(px(theme::space::LG))
        .flex()
        .flex_col()
        .gap(px(32.))
        .child(intro)
        .child(clock_strip)
        .child(two_columns(two, sessions_col, right_col))
}

fn render_day_intro(
    read: &PeriodRead,
    songs_read: &SongsRead,
    one_artist: bool,
    waters: &Waters,
    thumbs: &mut ImageCache,
) -> Div {
    let lead = read.artists.first();
    let total_plays = read.plays.len() as u64;
    let headline = if one_artist {
        lead.map_or_else(|| "1 artist".to_owned(), |a| a.name.clone())
    } else {
        let count = read.artists_total.max(read.artists.len() as u64);
        plural(count, "artist")
    };
    let mut parts = Vec::new();
    let album_count = read.albums_total.max(read.albums.len() as u64);
    if album_count > 0 {
        parts.push(plural(album_count, "album"));
    }
    let track_count = songs_read
        .data
        .as_ref()
        .map_or(0, |s| s.total.max(s.songs.len() as u64));
    if track_count > 0 {
        parts.push(plural(track_count, "track"));
    }
    let sub = parts.join(" · ");

    let lead_callout = (!one_artist)
        .then_some(lead)
        .flatten()
        .filter(|a| total_plays > 0 && a.heard.plays * 5 >= total_plays * 2)
        .map(|a| format!("{} · {}", a.name, plural(a.heard.plays, "play")));

    let lead_art = lead
        .and_then(|a| a.artist_id)
        .and_then(|id| read.artist_art.get(&id).copied());

    div()
        .flex()
        .items_center()
        .gap(px(theme::space::XL))
        .when(one_artist || lead_callout.is_some(), |row| {
            row.child(thumb(thumbs, lead_art, 56., 28., "person"))
        })
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::XXS))
                .child(
                    div()
                        .font_family(DISPLAY_FONT)
                        .text_size(px(26.))
                        .line_height(px(30.))
                        .font_weight(theme::text::WEIGHT_SEMIBOLD)
                        .text_color(theme::ink())
                        .child(headline),
                )
                .when(!sub.is_empty(), |col| {
                    col.child(
                        div()
                            .text_size(px(theme::text::BODY))
                            .text_color(theme::dim())
                            .font_features(crate::bar::tabular())
                            .child(sub),
                    )
                })
                .when_some(lead_callout, |col, text| {
                    col.child(
                        div()
                            .text_size(px(theme::text::LABEL))
                            .font_weight(theme::text::WEIGHT_MEDIUM)
                            .text_color(waters.lit)
                            .font_features(crate::bar::tabular())
                            .child(text),
                    )
                }),
        )
}

fn render_day_clock(
    plays: &[HistoryPlay],
    sessions: &[DaySession],
    hovered_session: Option<usize>,
    waters: &Waters,
    content: f32,
    cx: &mut Context<HistoryPage>,
) -> Div {
    let band_h = 46.;
    let track_bg = Rgba {
        a: if theme::dark() { 0.08 } else { 0.06 },
        ..waters.lit
    };
    let pill_bg = Rgba {
        a: if theme::dark() { 0.22 } else { 0.16 },
        ..waters.lit
    };
    let pill_lit = Rgba {
        a: if theme::dark() { 0.36 } else { 0.28 },
        ..waters.lit
    };
    let grid_line = Rgba {
        a: if theme::dark() { 0.09 } else { 0.08 },
        ..theme::ink()
    };

    let mut strip = div()
        .relative()
        .w_full()
        .h(px(band_h))
        .rounded(px(theme::radius::SM))
        .bg(track_bg)
        .border_1()
        .border_color(theme::line())
        .overflow_hidden();

    // Subtle vertical guides every 3 hours.
    for h in [3, 6, 9, 12, 15, 18, 21] {
        let x = (h as f32 / 24.) * content;
        strip = strip.child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(x))
                .w(px(1.))
                .bg(grid_line),
        );
    }

    for (idx, session) in sessions.iter().enumerate() {
        let left_x = ((session.start_minute / 1440.) * content).clamp(0., (content - 8.).max(0.));
        let span_min = (session.end_minute - session.start_minute + 5.).max(5.);
        let pill_w = ((span_min / 1440.) * content)
            .max(8.)
            .min((content - left_x).max(8.));
        let is_hovered = hovered_session == Some(idx);

        let mut pill = div()
            .id(("day-clock-session", idx))
            .debug_selector(move || format!("day-clock-session-{idx}"))
            .absolute()
            .top(px(5.))
            .bottom(px(5.))
            .left(px(left_x))
            .w(px(pill_w))
            .rounded(px(4.))
            .bg(if is_hovered { pill_lit } else { pill_bg })
            .cursor_pointer()
            .on_hover(cx.listener(move |page, is_over: &bool, _, cx| {
                if *is_over {
                    if page.session_hover != Some(idx) {
                        page.session_hover = Some(idx);
                        cx.notify();
                    }
                } else if page.session_hover == Some(idx) {
                    page.session_hover = None;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |page, _, _, cx| {
                page.expand_session(idx, cx);
            }));

        for &play_idx in &session.play_indices {
            if let Some(hp) = plays.get(play_idx) {
                let (_, min) = format_clock_from_play(&hp.play);
                let frac = ((min - session.start_minute) / span_min).clamp(0., 1.);
                let tick_x = (frac * (pill_w - 2.)).clamp(0., (pill_w - 2.).max(0.));
                pill = pill.child(
                    div()
                        .absolute()
                        .top(px(3.))
                        .bottom(px(3.))
                        .left(px(tick_x))
                        .w(px(1.5))
                        .rounded(px(1.))
                        .bg(waters.lit),
                );
            }
        }
        strip = strip.child(pill);
    }

    let labels = ["12 am", "3", "6", "9", "Noon", "3", "6", "9", "12 am"];
    let mut hours_row = div()
        .w_full()
        .pt(px(theme::space::SM))
        .flex()
        .items_center()
        .justify_between();
    for label in labels {
        hours_row = hours_row.child(
            div()
                .text_size(px(11.5))
                .font_features(crate::bar::tabular())
                .text_color(theme::faint())
                .child(label),
        );
    }

    let readout = hovered_session.and_then(|idx| sessions.get(idx)).map(|s| {
        let lead = s
            .top_artists
            .first()
            .map(|(name, _)| format!(" · {name}"))
            .unwrap_or_default();
        div()
            .flex()
            .items_center()
            .gap(px(theme::space::SM))
            .text_size(px(theme::text::LABEL))
            .font_features(crate::bar::tabular())
            .child(
                div()
                    .font_weight(theme::text::WEIGHT_SEMIBOLD)
                    .text_color(waters.lit)
                    .child(s.range_label()),
            )
            .child(div().text_color(theme::faint()).child("·"))
            .child(div().text_color(theme::ink()).child(format!(
                "{}{lead}",
                plural(s.play_indices.len() as u64, "play")
            )))
    });

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(
            div()
                .h(px(20.))
                .mb(px(theme::space::SM))
                .flex()
                .items_center()
                .justify_end()
                .children(readout),
        )
        .child(strip)
        .child(hours_row)
}

fn render_day_sessions(
    plays: &[HistoryPlay],
    sessions: &[DaySession],
    (one_artist, expand_all): (bool, bool),
    expanded_sessions: &[usize],
    waters: &Waters,
    (width, heading_size): (f32, f32),
    cx: &mut Context<HistoryPage>,
) -> Div {
    let single_session = sessions.len() == 1;
    let toggle_all = (sessions.len() > 1).then(|| {
        div()
            .id("day-toggle-all-sessions")
            .debug_selector(|| "day-toggle-all-sessions".into())
            .px(px(theme::space::SM))
            .py(px(theme::space::XXS))
            .rounded(px(theme::radius::SM))
            .cursor_pointer()
            .hover(theme::hovered)
            .active(theme::pressed)
            .text_size(px(theme::text::LABEL))
            .font_weight(theme::text::WEIGHT_MEDIUM)
            .text_color(waters.lit)
            .on_click(cx.listener(|page, _, _, cx| page.toggle_all_sessions(cx)))
            .child(if expand_all {
                "Collapse all"
            } else {
                "Show all plays"
            })
    });

    let header = div()
        .flex()
        .items_baseline()
        .justify_between()
        .pb(px(theme::space::MD))
        .border_b_1()
        .border_color(theme::line())
        .child(
            div()
                .font_family(DISPLAY_FONT)
                .text_size(px(heading_size))
                .line_height(px(heading_size + 6.))
                .font_weight(theme::text::WEIGHT_SEMIBOLD)
                .text_color(theme::ink())
                .child(plural(sessions.len() as u64, "listening session")),
        )
        .children(toggle_all);

    let mut list = div().flex().flex_col();
    for (idx, session) in sessions.iter().enumerate() {
        let count = session.play_indices.len();
        let is_open = expand_all || expanded_sessions.contains(&idx);
        let preview = if single_session { count.min(5) } else { 0 };
        let shown = if is_open { count } else { preview };
        let needs_toggle = count > preview;

        let title = if single_session {
            if is_open || count <= 5 {
                "Tracks in order".to_owned()
            } else {
                "First five tracks".to_owned()
            }
        } else {
            session.range_label()
        };

        let summary_names = (!single_session).then(|| {
            let leaders = if one_artist {
                &session.top_albums
            } else {
                &session.top_artists
            };
            let mut row = div().flex().flex_wrap().gap(px(theme::space::MD));
            for (name, c) in leaders {
                row = row.child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap(px(theme::space::XXS))
                        .text_size(px(theme::text::LABEL))
                        .child(div().text_color(theme::dim()).child(name.clone()))
                        .child(
                            div()
                                .text_color(theme::faint())
                                .font_features(crate::bar::tabular())
                                .child(thousands(*c)),
                        ),
                );
            }
            row
        });

        let toggle_label = if is_open {
            "Collapse".to_owned()
        } else if preview > 0 {
            format!("Show all {}", plural(count as u64, "play"))
        } else {
            plural(count as u64, "play")
        };

        let toggle_btn = needs_toggle.then(|| {
            div()
                .id(("session-toggle", idx))
                .debug_selector(move || format!("session-toggle-{idx}"))
                .flex_none()
                .h(px(theme::control::COMPACT))
                .px(px(theme::space::MD))
                .rounded(px(theme::radius::SM))
                .bg(theme::fill())
                .hover(theme::hovered_on_fill)
                .active(theme::pressed)
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(px(theme::space::SM))
                .on_click(cx.listener(move |page, _, _, cx| page.toggle_session(idx, cx)))
                .child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .font_features(crate::bar::tabular())
                        .text_color(theme::ink())
                        .child(toggle_label),
                )
                .child(icon(
                    if is_open { "up" } else { "chevron" },
                    11.,
                    theme::dim(),
                ))
        });

        let mut rows = div().flex().flex_col();
        for &play_idx in session.play_indices.iter().take(shown) {
            if let Some(hp) = plays.get(play_idx) {
                let (clock, _) = format_clock_from_play(&hp.play);
                let track_title = hp
                    .play
                    .track
                    .title
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Untitled track".to_owned());
                let secondary = if one_artist {
                    hp.play.track.album.clone().unwrap_or_default()
                } else {
                    hp.play.track.artist.clone().unwrap_or_default()
                };
                let owned = hp.play.track.track_id.is_some();
                let play_id = hp.play.play_id;
                let play_row = div()
                    .id(("day-play-row", play_idx))
                    .debug_selector(move || format!("day-play-row-{play_idx}"))
                    .min_h(px(38.))
                    .px(px(theme::space::SM))
                    .mx(px(-theme::space::SM))
                    .py(px(theme::space::SM))
                    .rounded(px(theme::radius::SM))
                    .cursor_pointer()
                    .hover(theme::hovered)
                    .active(theme::pressed)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.open_play_context(play_id, cx);
                    }))
                    .flex()
                    .items_center()
                    .gap(px(theme::space::MD))
                    .child(
                        div()
                            .w(px(68.))
                            .flex_none()
                            .text_size(px(theme::text::LABEL))
                            .font_features(crate::bar::tabular())
                            .text_color(theme::dim())
                            .child(clock),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(theme::text::CONTROL))
                            .font_weight(theme::text::WEIGHT_SEMIBOLD)
                            .text_color(theme::ink())
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(track_title),
                    )
                    .when(!secondary.is_empty(), |r| {
                        r.child(
                            div()
                                .max_w(px((width * 0.34).clamp(110., 220.)))
                                .text_size(px(theme::text::LABEL))
                                .text_color(theme::dim())
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(secondary),
                        )
                    })
                    .child(if owned {
                        icon("play", 11., waters.lit).into_any_element()
                    } else {
                        div().w(px(11.)).flex_none().into_any_element()
                    })
                    .child(trailing_chevron(true));
                rows = rows.child(play_row);
            }
        }

        let block = div()
            .py(px(theme::space::LG))
            .border_b_1()
            .border_color(theme::line())
            .flex()
            .flex_col()
            .gap(px(theme::space::SM))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(theme::space::MD))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(theme::space::XXS))
                            .child(
                                div()
                                    .text_size(px(theme::text::ROW_TITLE))
                                    .font_weight(theme::text::WEIGHT_SEMIBOLD)
                                    .font_features(crate::bar::tabular())
                                    .text_color(theme::ink())
                                    .child(title),
                            )
                            .children(summary_names),
                    )
                    .children(toggle_btn),
            )
            .when(shown > 0, |b| b.child(rows));

        list = list.child(block);
    }

    div()
        .w(px(width))
        .flex()
        .flex_col()
        .child(header)
        .child(list)
}

/// Renders a period's `Most played artists` block (reused by Year, Month, and Day views).
pub(super) fn render_period_artists(
    (artists, total): (&[HeardArtist], u64),
    (artist_art, artist_series): (&HashMap<ArtistId, Id>, &HashMap<String, Vec<u64>>),
    thumbs: &mut ImageCache,
    waters: &Waters,
    (width, wide, heading_size, spark_bins): (f32, bool, f32, usize),
    (highlight_bin, show_days): (Option<usize>, bool),
    cx: &mut Context<HistoryPage>,
) -> Div {
    let show_sparkline = spark_bins > 0 && width >= 460.;
    let spark_w = (width * 0.26).clamp(96., 184.);
    let spark_h = if wide { 28. } else { 24. };
    let portrait_size = if wide { 46. } else { 38. };
    let row_h = if wide { 64. } else { 52. };
    let name_size = if wide { 15.5 } else { theme::text::ROW_TITLE };

    let mut rows = div().flex().flex_col();
    for (idx, artist) in artists.iter().enumerate() {
        let art = artist.artist_id.and_then(|id| artist_art.get(&id).copied());
        let portrait = thumb(thumbs, art, portrait_size, portrait_size / 2., "person");
        let sub = show_days
            .then_some(artist.heard.days)
            .flatten()
            .filter(|&d| d > 0)
            .map(|d| plural(d, "listening day"));
        let spark = show_sparkline.then(|| {
            artist_series
                .get(&artist.key)
                .map(|counts| mini_sparkline(counts, waters, highlight_bin, spark_w, spark_h))
        });
        let subj = HistorySubjectRef::from_artist(artist);
        let inner = row_inner(("period-artist", idx), row_h, theme::space::SM, true)
            .on_click(cx.listener(move |page, _, _, cx| {
                page.open_subject(subj.clone(), cx);
            }))
            .child(portrait)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(theme::space::XXS))
                    .child(
                        div()
                            .text_size(px(name_size))
                            .line_height(px(name_size + 4.))
                            .font_weight(theme::text::WEIGHT_SEMIBOLD)
                            .text_color(theme::ink())
                            .child(artist.name.clone()),
                    )
                    .when_some(sub, |col, text| {
                        col.child(
                            div()
                                .text_size(px(theme::text::LABEL))
                                .text_color(theme::dim())
                                .font_features(crate::bar::tabular())
                                .child(text),
                        )
                    }),
            )
            .when_some(spark, |row, maybe_spark| {
                row.child(match maybe_spark {
                    Some(chart) => chart,
                    None => div().flex_none().w(px(spark_w)).h(px(spark_h)),
                })
            })
            .child(play_count_column(artist.heard.plays, 15.5, 64.))
            .child(trailing_chevron(true));
        rows = rows.child(lined_row(inner));
    }
    let heading = if total > 0 {
        section_heading_all(
            "Most played artists",
            heading_size,
            total,
            waters.lit,
            "all-artists",
            cx.listener(|page, _, _, cx| page.open_directory(DirectoryKind::Artists, cx)),
        )
    } else {
        section_heading("Most played artists", heading_size, None)
    };
    div()
        .w(px(width))
        .flex()
        .flex_col()
        .child(heading)
        .child(rows)
}

/// Renders a period's `Most played albums` block (reused by Year, Month, Day, and Subject views).
pub(super) fn render_period_albums(
    (albums, total): (&[HeardAlbum], u64),
    album_tiles: &HashMap<ReleaseGroupId, AlbumTile>,
    thumbs: &mut ImageCache,
    waters: &Waters,
    open_history: bool,
    (width, wide, heading_size): (f32, bool, f32),
    cx: &mut Context<HistoryPage>,
) -> Div {
    let cover_size = if wide { 44. } else { 38. };
    let row_h = if wide { 56. } else { 50. };
    let mut rows = div().flex().flex_col();
    for (idx, album) in albums.iter().enumerate() {
        let tile = album
            .release_group_id
            .and_then(|rg| album_tiles.get(&rg).cloned());
        let art = tile.as_ref().and_then(|t| t.image_id).map(Id::from);
        let cover = thumb(thumbs, art, cover_size, theme::radius::SM, "disc");
        let clickable = open_history || tile.is_some();
        let subj = HistorySubjectRef::from_album(album);
        let inner = row_inner(("period-album", idx), row_h, theme::space::SM, clickable)
            .when(open_history, |row| {
                let s = subj.clone();
                row.on_click(cx.listener(move |page, _, _, cx| {
                    page.open_subject(s.clone(), cx);
                }))
            })
            .when(!open_history, |row| {
                row.when_some(tile, |row, tile| {
                    row.on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(HistoryEvent::OpenAlbum(tile.clone()));
                    }))
                })
            })
            .child(cover)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(theme::space::XXS))
                    .child(
                        div()
                            .text_size(px(theme::text::ROW_TITLE))
                            .line_height(px(19.))
                            .font_weight(theme::text::WEIGHT_SEMIBOLD)
                            .text_color(theme::ink())
                            .child(album.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(theme::text::LABEL))
                            .text_color(theme::dim())
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(album.artist_name.clone()),
                    ),
            )
            .child(play_count_column(album.heard.plays, 15., 54.))
            .child(trailing_chevron(clickable));
        rows = rows.child(lined_row(inner));
    }
    let heading = if open_history && total > 0 {
        section_heading_all(
            "Most played albums",
            heading_size,
            total,
            waters.lit,
            "all-albums",
            cx.listener(|page, _, _, cx| page.open_directory(DirectoryKind::Albums, cx)),
        )
    } else {
        section_heading(
            "Most played albums",
            heading_size,
            (total > 0).then(|| plural(total, "album")),
        )
    };
    div()
        .w(px(width))
        .flex()
        .flex_col()
        .child(heading)
        .child(rows)
}

/// Renders the async `Most played tracks` block across Lifetime, Year, Month, and Day views.
pub(super) fn render_songs_section(
    songs_read: &SongsRead,
    period: HistoryPeriod,
    waters: &Waters,
    heading_size: f32,
    (one_artist, limit): (bool, Option<usize>),
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    if songs_read.period != period {
        return None;
    }
    if songs_read.loading && songs_read.data.is_none() {
        return Some(
            div()
                .flex()
                .flex_col()
                .child(section_heading("Most played tracks", heading_size, None))
                .child(
                    div()
                        .py(px(theme::space::LG))
                        .text_size(px(theme::text::LABEL))
                        .text_color(theme::faint())
                        .child("Loading most played tracks…"),
                ),
        );
    }
    let data = songs_read.data.as_ref()?;
    if data.songs.is_empty() {
        return None;
    }
    let cap = limit.unwrap_or(5);
    let top = data.songs.get(..cap).unwrap_or(&data.songs);
    Some(render_songs_list(
        top,
        data.total,
        waters,
        heading_size,
        (one_artist, true),
        cx,
    ))
}

/// Renders a numbered `Most played tracks` list (shared by period and subject views).
pub(super) fn render_songs_list(
    songs: &[HeardSong],
    total: u64,
    waters: &Waters,
    heading_size: f32,
    (one_artist, clickable): (bool, bool),
    cx: &mut Context<HistoryPage>,
) -> Div {
    let mut rows = div().flex().flex_col();
    for (idx, song) in songs.iter().enumerate() {
        rows = rows.child(lined_row(render_song_row(
            song, idx, one_artist, clickable, cx,
        )));
    }
    let heading = if clickable && total > 0 {
        section_heading_all(
            "Most played tracks",
            heading_size,
            total,
            waters.lit,
            "all-tracks",
            cx.listener(|page, _, _, cx| page.open_directory(DirectoryKind::Songs, cx)),
        )
    } else {
        section_heading(
            "Most played tracks",
            heading_size,
            (total > 0).then(|| plural(total, "track")),
        )
    };
    div().flex().flex_col().child(heading).child(rows)
}

fn render_song_row(
    song: &HeardSong,
    idx: usize,
    one_artist: bool,
    clickable: bool,
    cx: &mut Context<HistoryPage>,
) -> AnyElement {
    let sub = if one_artist {
        song.albums
            .first()
            .map(|a| a.name.clone())
            .unwrap_or_else(|| song.artist_name.clone())
    } else {
        song.artist_name.clone()
    };
    let subj = HistorySubjectRef::from_song(song);
    row_inner(("hist-song", idx), 48., theme::space::SM, clickable)
        .when(clickable, |row| {
            row.on_click(cx.listener(move |page, _, _, cx| {
                page.open_subject(subj.clone(), cx);
            }))
        })
        .child(
            div()
                .w(px(22.))
                .flex_none()
                .text_right()
                .text_size(px(theme::text::LABEL))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .font_features(crate::bar::tabular())
                .text_color(theme::faint())
                .child((idx + 1).to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(theme::space::XXS))
                .child(
                    div()
                        .text_size(px(theme::text::ROW_TITLE))
                        .line_height(px(19.))
                        .font_weight(theme::text::WEIGHT_SEMIBOLD)
                        .text_color(theme::ink())
                        .child(song.title.clone()),
                )
                .child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .text_color(theme::dim())
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(sub),
                ),
        )
        .child(play_count_column(song.heard.plays, 15., 54.))
        .child(trailing_chevron(clickable))
        .into_any_element()
}
