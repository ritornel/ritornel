//! Header contents, river legend, music lists, and time lists for History
//! ("History tab and Lean back" in docs/internals/desktop.md).

use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, StyledImage, div,
    img, linear_color_stop, linear_gradient, px,
};
use ritornel_contract::{HeardAlbum, HeardArtist, HeardSong, HistorySpan, Id};
use ritornel_ui::InteractiveExt as _;

use super::flow::{
    CalendarStream, FULL_MONTHS, MonthRow, RiverPalette, SubjectLayer, format_date_span,
    group_span_years, group_year_months_layered,
};
use super::{
    COLLAPSED_LIMIT, ChosenMusic, EXPANDED_LIMIT, HistoryPage, HistorySort, HistoryWhat,
    HistoryWhen, ListKind, Slot, SpanError, SubjectCrumb, THUMB_PX, ViewSnapshot, WhatKind,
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

/// Quiet non-error notice shown beneath the river when the hub speaks contract < 20.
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
        let empty = match when {
            HistoryWhen::AllTime => "No plays".to_owned(),
            HistoryWhen::Year(year) => format!("No plays in {year}"),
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

/// Time chip, music chip, and inline finder row supplied as the Library header's inline panel.
pub(super) fn render_chips_panel(
    what: &HistoryWhat,
    when: HistoryWhen,
    can_step: (bool, bool),
    finder: (AnyElement, bool),
    thumbs: &mut ImageCache,
    layout: (f32, f32),
    cx: &Context<HistoryPage>,
) -> AnyElement {
    let (finder_chip, finder_open) = finder;
    let (width, edge) = layout;
    let time_chip = render_time_chip(when, can_step, cx);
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
    can_step: (bool, bool),
    cx: &Context<HistoryPage>,
) -> AnyElement {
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
        HistoryWhen::Year(year) => {
            let (can_earlier, can_later) = can_step;
            let step_btn =
                |id: &'static str, glyph: &'static str, label: &'static str, dir: i32| {
                    let enabled = if dir < 0 { can_earlier } else { can_later };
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
            div()
                .id("history-time-year")
                .debug_selector(|| "history-time-year".into())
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
                .child(
                    div()
                        .font_features(crate::bar::tabular())
                        .child(year.to_string()),
                )
                .child(
                    term_remove("history-time-clear", "All time", "All time").on_click(
                        cx.listener(|page, _, _, cx| {
                            page.choose_when(HistoryWhen::AllTime, cx);
                        }),
                    ),
                )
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
    let sort = page.sort;
    let lists_match = view.matches(&page.what, page.when, sort);
    let current_album = page
        .what
        .chosen()
        .filter(|c| c.kind() == WhatKind::Album)
        .cloned();

    let music_section = {
        let mut list = |list_kind: ListKind, two_cols: bool| {
            render_music_list(
                list_kind,
                page,
                view,
                lists_match,
                two_cols,
                current_album.as_deref(),
                cx,
            )
        };
        let grid = match kind {
            WhatKind::Song => None,
            WhatKind::All => {
                let two_row_songs = (TWO_COLS..THREE_COLS).contains(&content);
                let artists = list(ListKind::Artists, false);
                let albums = list(ListKind::Albums, false);
                let songs = list(ListKind::Songs, two_row_songs);
                Some(if content >= THREE_COLS {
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
                let albums = list(ListKind::Albums, false);
                let songs = list(ListKind::Songs, false);
                Some(if content >= TWO_COLS {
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
            WhatKind::Album => Some(list(ListKind::Songs, false)),
        };
        grid.map(|g| {
            div()
                .flex()
                .flex_col()
                .child(render_sort_bar(sort, cx))
                .child(g)
        })
    };

    let river_layers: &[SubjectLayer] = calendar.map_or(&[], |c| c.layers.as_slice());
    let has_stream_notice = page.has_active_stream_problem();
    let time_section = match (&view.span, span_matches) {
        (Slot::Ready(span), true) => match page.when {
            HistoryWhen::AllTime => render_years_section(span, calendar, palette, content, cx),
            HistoryWhen::Year(year) => {
                render_months_section(year, span, river_layers, palette, content)
            }
        },
        (Slot::Failed(SpanError::Problem(problem)), true) => {
            (!has_stream_notice).then(|| render_time_failed(page.when, problem, cx))
        }
        (Slot::Failed(SpanError::NotFound), true) => None,
        _ => Some(render_time_placeholders(page.when, calendar, content)),
    };

    let has_music = music_section.is_some();
    div()
        .px(px(gutter))
        .pt(px(22.))
        .flex()
        .flex_col()
        .children(music_section)
        .children(time_section.map(|sec| if has_music { sec.mt(px(38.)) } else { sec }))
}

fn empty_period_message(what: &HistoryWhat, when: HistoryWhen) -> String {
    match (what, when) {
        (HistoryWhat::All, HistoryWhen::AllTime) => "Nothing was played.".to_owned(),
        (HistoryWhat::All, HistoryWhen::Year(year)) => format!("Nothing was played in {year}."),
        (HistoryWhat::Subject(chosen), HistoryWhen::AllTime) => match chosen.kind() {
            WhatKind::Artist => format!("Nothing by {} has been played.", chosen.name),
            _ => format!("No plays of {}.", chosen.name),
        },
        (HistoryWhat::Subject(chosen), HistoryWhen::Year(year)) => match chosen.kind() {
            WhatKind::Artist => format!("Nothing by {} was played in {year}.", chosen.name),
            _ => format!("No plays of {} in {year}.", chosen.name),
        },
    }
}

fn render_subject_gone(what: &HistoryWhat, gutter: f32, cx: &Context<HistoryPage>) -> Div {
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

fn render_sort_bar(active: HistorySort, cx: &Context<HistoryPage>) -> Div {
    let btn =
        |sort: HistorySort, id: &'static str, label: &'static str, tip: Option<&'static str>| {
            let on = active == sort;
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .keyboard_button(label, theme::focus_ring())
                .aria_toggled(on.into())
                .when_some(tip, |el, text| {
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
                .on_click(cx.listener(move |page, _, _, cx| page.set_sort(sort, cx)))
                .child(label)
        };

    div()
        .flex()
        .flex_wrap()
        .gap(px(4.))
        .mb(px(14.))
        .child(btn(
            HistorySort::MostPlayed,
            "history-sort-plays",
            "Most played",
            None,
        ))
        .child(btn(
            HistorySort::MostDays,
            "history-sort-days",
            "Most days",
            Some("Played on the most separate days"),
        ))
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
    kind: Option<(ListKind, bool)>,
    cx: Option<&Context<HistoryPage>>,
) -> Div {
    let right: Option<AnyElement> =
        total.map(
            |total| match (kind, cx, expand_label(total, kind.is_some_and(|(_, e)| e))) {
                (Some((list_kind, expanded)), Some(cx), Some(label)) => {
                    let id = SharedString::from(format!("history-expand-{}", list_kind.noun()));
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
                        .on_click(
                            cx.listener(move |page, _, _, cx| page.toggle_expand(list_kind, cx)),
                        )
                        .child(label)
                        .into_any_element()
                }
                _ => div()
                    .text_size(px(12.5))
                    .text_color(theme::faint())
                    .font_features(crate::bar::tabular())
                    .child(thousands(total))
                    .into_any_element(),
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
    kind: ListKind,
    expanded: bool,
    expand_failed: bool,
    body: Div,
    cx: &Context<HistoryPage>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .child(list_heading(
            title,
            Some(total),
            Some((kind, expanded)),
            Some(cx),
        ))
        .child(body)
        .when(expand_failed, |col| {
            col.child(list_error_row(kind, true, cx))
        })
}

fn placeholder_row(thumb_round: Option<bool>, title_w: f32, sub_w: f32, count_w: f32) -> Div {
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
    }
}

fn render_music_placeholders(
    title: &'static str,
    kind: ListKind,
    page: &HistoryPage,
    two_columns: bool,
) -> Div {
    let selector = format!("history-placeholder-{}", kind.noun());
    let round = kind == ListKind::Artists;
    let count = music_placeholder_rows(page.expanded.get(kind), page.known_list_total(kind));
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
        .child(list_heading(title, None, None, None))
        .child(body)
}

fn render_time_placeholders(
    when: HistoryWhen,
    calendar: Option<&Arc<CalendarStream>>,
    content: f32,
) -> Div {
    let title = match when {
        HistoryWhen::AllTime => "Years",
        HistoryWhen::Year(_) => "Months",
    };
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
        .child(list_heading(title, None, None, None))
        .child(body)
}

fn render_time_failed(
    when: HistoryWhen,
    problem: &crate::problem::Problem,
    cx: &Context<HistoryPage>,
) -> Div {
    let (title, what) = match when {
        HistoryWhen::AllTime => ("Years", "Could not load years."),
        HistoryWhen::Year(_) => ("Months", "Could not load months."),
    };
    div()
        .debug_selector(|| "history-span-notice".into())
        .flex()
        .flex_col()
        .child(list_heading(title, None, None, None))
        .child(
            div()
                .mt(px(8.))
                .child(problem.notice(what, cx.listener(|page, _, _, cx| page.retry_span(cx)))),
        )
}

fn render_list_failed(title: &'static str, kind: ListKind, cx: &Context<HistoryPage>) -> Div {
    div()
        .flex()
        .flex_col()
        .child(list_heading(title, None, None, None))
        .child(list_error_row(kind, false, cx))
}

fn list_error_row(kind: ListKind, more: bool, cx: &Context<HistoryPage>) -> Div {
    let noun = kind.noun();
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
                .child(format!("Could not load {qualifier}{noun}.")),
        )
        .child(
            div()
                .id(retry_id)
                .keyboard_button(
                    format!("Try loading {qualifier}{noun} again"),
                    theme::focus_ring(),
                )
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::acc())
                .cursor_pointer()
                .hover(theme::hovered_ink)
                .active(theme::pressed)
                .on_click(cx.listener(move |page, _, _, cx| {
                    if more {
                        page.toggle_expand(kind, cx);
                    } else {
                        page.retry_list(kind, cx);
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
    let list = ListView {
        sort: page.sort,
        expanded: page.expanded.get(kind),
        expand_failed: page.expand_failed(kind),
    };
    match kind {
        ListKind::Artists => match (&view.artists, lists_match) {
            (Slot::Ready(slice), true) => render_artists_list(slice, list, &mut page.thumbs, cx),
            (Slot::Failed(()), true) => render_list_failed("Artists", kind, cx),
            _ => render_music_placeholders("Artists", kind, page, false),
        },
        ListKind::Albums => match (&view.albums, lists_match) {
            (Slot::Ready(slice), true) => render_albums_list(
                slice,
                list,
                what_kind == WhatKind::All,
                &mut page.thumbs,
                cx,
            ),
            (Slot::Failed(()), true) => render_list_failed("Albums", kind, cx),
            _ => render_music_placeholders("Albums", kind, page, false),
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
            (Slot::Failed(()), true) => render_list_failed("Songs", kind, cx),
            _ => render_music_placeholders("Songs", kind, page, two_row_songs),
        },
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
            let sub = secondary_metric(artist.heard.plays, artist.heard.days, list.sort);
            let metric = primary_metric(artist.heard.plays, artist.heard.days, list.sort);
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
        ListKind::Artists,
        list.expanded,
        list.expand_failed,
        rows,
        cx,
    )
}

#[derive(Clone, Copy)]
struct ListView {
    sort: HistorySort,
    expanded: bool,
    expand_failed: bool,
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
            let secondary = secondary_metric(album.heard.plays, album.heard.days, list.sort);
            let sub = if show_artist {
                join_subtitle(&album.artist_name, secondary)
            } else {
                secondary
            };
            let metric = primary_metric(album.heard.plays, album.heard.days, list.sort);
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
        ListKind::Albums,
        list.expanded,
        list.expand_failed,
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
            let secondary = secondary_metric(song.heard.plays, song.heard.days, opts.list.sort);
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
            let sub = join_subtitle(lead, secondary);
            let metric = primary_metric(song.heard.plays, song.heard.days, opts.list.sort);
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
        ListKind::Songs,
        opts.list.expanded,
        opts.list.expand_failed,
        body,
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
            .flex()
            .flex_col()
            .child(list_heading("Years", Some(count), None, None))
            .child(body),
    )
}

fn render_months_section(
    year: i32,
    span: &HistorySpan,
    river_layers: &[SubjectLayer],
    palette: &RiverPalette,
    content: f32,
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
            let label = FULL_MONTHS.get(m.month).copied().unwrap_or_default();
            let split = (!m.daily_layers.is_empty()).then_some(m.daily_layers.as_slice());
            // Month rows are informational in this step and must not look clickable.
            lined_row(time_row(
                ("history-month", m.month),
                None,
                label.to_owned(),
                plural(m.days, "day"),
                &m.daily,
                split,
                m.plays,
                palette,
                col_w,
                false,
            ))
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
            .child(list_heading("Months", Some(count), None, None))
            .child(body),
    )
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

fn music_row(
    (prefix, idx): (&'static str, usize),
    pic: Div,
    title: String,
    subtitle: String,
    metric: Option<(u64, &'static str)>,
    clickable: bool,
) -> Stateful<Div> {
    let row_h = WallStyle::List.row_height();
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
                .when(!subtitle.is_empty(), |col| {
                    col.child(
                        div()
                            .text_size(px(theme::text::LABEL))
                            .line_height(px(17.))
                            .text_color(theme::dim())
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(subtitle),
                    )
                }),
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
    let show_spark = col_width >= 380.;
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
                .child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .line_height(px(17.))
                        .font_features(crate::bar::tabular())
                        .text_color(theme::dim())
                        .child(days_label),
                ),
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

fn primary_metric(plays: u64, days: Option<u64>, sort: HistorySort) -> Option<(u64, &'static str)> {
    match sort {
        HistorySort::MostPlayed => Some((plays, "play")),
        HistorySort::MostDays => days.map(|d| (d, "day")),
    }
}

fn secondary_metric(plays: u64, days: Option<u64>, sort: HistorySort) -> String {
    match sort {
        HistorySort::MostPlayed => days
            .filter(|&d| d > 0)
            .map_or_else(String::new, |d| plural(d, "day")),
        HistorySort::MostDays => plural(plays, "play"),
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
    fn primary_and_secondary_metrics_swap_with_sort() {
        assert_eq!(
            primary_metric(120, Some(45), HistorySort::MostPlayed),
            Some((120, "play"))
        );
        assert_eq!(
            secondary_metric(120, Some(45), HistorySort::MostPlayed),
            "45 days"
        );
        assert_eq!(
            primary_metric(120, Some(45), HistorySort::MostDays),
            Some((45, "day"))
        );
        assert_eq!(
            primary_metric(120, None, HistorySort::MostDays),
            None,
            "unknown days under MostDays must draw nothing rather than 0"
        );
        assert_eq!(
            secondary_metric(120, Some(45), HistorySort::MostDays),
            "120 plays"
        );
        assert_eq!(secondary_metric(1, Some(0), HistorySort::MostPlayed), "");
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
    }
}
