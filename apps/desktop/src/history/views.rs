//! Header contents, river legend, music lists, and time lists for History
//! ("History tab and Lean back" in docs/internals/desktop.md).

use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, Rgba, SharedString, Stateful, StatefulInteractiveElement, Styled, StyledImage,
    div, img, linear_color_stop, linear_gradient, px,
};
use ritornel_contract::{
    AlbumRef, AlbumTile, Credit, HeardAlbum, HeardArtist, HeardSong, HistorySpan, Id,
};
use ritornel_ui::InteractiveExt as _;

use super::flow::{
    CalendarStream, FULL_MONTHS, MonthRow, RiverPalette, format_date_span, group_year_months,
    step_year,
};
use super::{
    COLLAPSED_LIMIT, EXPANDED_LIMIT, HistoryEvent, HistoryPage, HistorySort, HistoryWhen, ListKind,
    Slot, THUMB_PX, ViewSnapshot,
};
use crate::covers::ImageCache;
use crate::icons::icon;
use crate::layout::Style as WallStyle;
use crate::library_header::{CHIP_HEIGHT, DISPLAY_FONT, term_remove, terms_row, tint, tinted_text};
use crate::theme;
use crate::words::{plural, thousands};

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
                    .child(
                        "Update the hub to see top artists, albums, songs, and individual years.",
                    ),
            ),
    )
}

/// Facts shown beside the `History` title in the header (kept visible when folded).
pub(super) fn render_facts(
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
    if when == HistoryWhen::AllTime {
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

/// Time chip row supplied as the Library header's inline panel.
pub(super) fn render_time_panel(
    when: HistoryWhen,
    active_years: &[i32],
    edge: f32,
    cx: &Context<HistoryPage>,
) -> AnyElement {
    let chip: AnyElement = match when {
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
            let earlier = step_year(active_years, year, -1);
            let later = step_year(active_years, year, 1);
            let step_btn =
                |id: &'static str, glyph: &'static str, label: &'static str, dir: i32| {
                    let enabled = if dir < 0 {
                        earlier.is_some()
                    } else {
                        later.is_some()
                    };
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
    };

    terms_row(edge).pb(px(10.)).child(chip).into_any_element()
}

/// Colour ramp key directly beneath the all-music river.
pub(super) fn render_river_legend(cal: &CalendarStream, palette: &RiverPalette) -> Div {
    let stride = if palette.bands.len() > 12 { 2 } else { 1 };
    let swatches = palette
        .bands
        .iter()
        .enumerate()
        .filter(|(k, _)| k % stride == 0)
        .map(|(_, &color)| div().w(px(7.)).h(px(9.)).bg(color));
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
        })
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
    if let Slot::Ready(span) = &view.span
        && span.plays == 0
    {
        let message = match view.when {
            HistoryWhen::AllTime => "Nothing was played.".to_owned(),
            HistoryWhen::Year(year) => format!("Nothing was played in {year}."),
        };
        return div().px(px(gutter)).pt(px(22.)).child(
            div()
                .py(px(18.))
                .text_size(px(theme::text::BODY))
                .text_color(theme::dim())
                .child(message),
        );
    }

    let sort = page.sort;
    let expanded = page.expanded;
    let artists_failed = page.expand_failed(ListKind::Artists);
    let albums_failed = page.expand_failed(ListKind::Albums);
    let songs_failed = page.expand_failed(ListKind::Songs);
    let sort_bar = render_sort_bar(sort, cx);
    let (artists_el, albums_el, songs_el, songs_two_col) = {
        let two_row_songs = (TWO_COLS..THREE_COLS).contains(&content);
        let artists = match &view.artists {
            Slot::Loading => render_music_placeholders("Artists", ListKind::Artists, false),
            Slot::Failed => render_list_failed("Artists", ListKind::Artists, cx),
            Slot::Ready(slice) => render_artists_list(
                &slice.items,
                slice.total,
                sort,
                expanded.artists,
                artists_failed,
                &mut page.thumbs,
                cx,
            ),
        };
        let albums = match &view.albums {
            Slot::Loading => render_music_placeholders("Albums", ListKind::Albums, false),
            Slot::Failed => render_list_failed("Albums", ListKind::Albums, cx),
            Slot::Ready(slice) => render_albums_list(
                &slice.items,
                slice.total,
                sort,
                expanded.albums,
                albums_failed,
                &mut page.thumbs,
                cx,
            ),
        };
        let songs = match &view.songs {
            Slot::Loading => render_music_placeholders("Songs", ListKind::Songs, two_row_songs),
            Slot::Failed => render_list_failed("Songs", ListKind::Songs, cx),
            Slot::Ready(slice) => render_songs_list(
                slice,
                sort,
                expanded.songs,
                songs_failed,
                two_row_songs,
                &mut page.thumbs,
                cx,
            ),
        };
        (artists, albums, songs, two_row_songs)
    };

    let music_grid = if content >= THREE_COLS {
        div()
            .flex()
            .items_start()
            .gap(px(COL_GAP))
            .child(artists_el.flex_1().min_w_0())
            .child(albums_el.flex_1().min_w_0())
            .child(songs_el.flex_1().min_w_0())
    } else if songs_two_col {
        div()
            .flex()
            .flex_col()
            .gap(px(ROW_GAP))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(COL_GAP))
                    .child(artists_el.flex_1().min_w_0())
                    .child(albums_el.flex_1().min_w_0()),
            )
            .child(songs_el)
    } else {
        div()
            .flex()
            .flex_col()
            .gap(px(ROW_GAP))
            .child(artists_el)
            .child(albums_el)
            .child(songs_el)
    };

    let time_section = match &view.span {
        Slot::Ready(span) => match view.when {
            HistoryWhen::AllTime => render_years_section(span, calendar, palette, content, cx),
            HistoryWhen::Year(year) => render_months_section(year, span, palette, content),
        },
        Slot::Loading => Some(render_time_placeholders(view.when, content)),
        Slot::Failed => None,
    };

    div()
        .px(px(gutter))
        .pt(px(22.))
        .flex()
        .flex_col()
        .child(sort_bar)
        .child(music_grid)
        .children(time_section.map(|sec| sec.mt(px(38.))))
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

fn list_heading(
    title: &'static str,
    total: u64,
    kind: Option<(ListKind, bool)>,
    cx: Option<&Context<HistoryPage>>,
) -> Div {
    let right: AnyElement = match (kind, cx, expand_label(total, kind.is_some_and(|(_, e)| e))) {
        (Some((list_kind, expanded)), Some(cx), Some(label)) => {
            let id = match list_kind {
                ListKind::Artists => "history-expand-artists",
                ListKind::Albums => "history-expand-albums",
                ListKind::Songs => "history-expand-songs",
            };
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .keyboard_button(label.clone(), theme::focus_ring())
                .aria_expanded(expanded)
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme::acc())
                .cursor_pointer()
                .hover(theme::hovered_ink)
                .active(theme::pressed)
                .on_click(cx.listener(move |page, _, _, cx| page.toggle_expand(list_kind, cx)))
                .child(label)
                .into_any_element()
        }
        _ => div()
            .text_size(px(12.5))
            .text_color(theme::faint())
            .font_features(crate::bar::tabular())
            .child(thousands(total))
            .into_any_element(),
    };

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
        .child(right)
}

fn list_heading_plain(title: &'static str) -> Div {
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
}

fn render_music_placeholders(title: &'static str, kind: ListKind, two_columns: bool) -> Div {
    let (selector, round) = match kind {
        ListKind::Artists => ("history-placeholder-artists", true),
        ListKind::Albums => ("history-placeholder-albums", false),
        ListKind::Songs => ("history-placeholder-songs", false),
    };
    let row_h = WallStyle::List.row_height();
    let shade = theme::fill();
    let rows: Vec<Div> = (0..COLLAPSED_LIMIT as usize)
        .map(|idx| {
            let title_w = match idx % 3 {
                0 => 136.,
                1 => 112.,
                _ => 156.,
            };
            let sub_w = if idx % 2 == 0 { 88. } else { 72. };
            let thumb = div()
                .size(px(48.))
                .flex_none()
                .rounded(px(if round { 24. } else { 6. }))
                .bg(shade);
            let row = div()
                .h(px(row_h))
                .flex()
                .items_center()
                .gap(px(12.))
                .child(thumb)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(div().w(px(title_w)).h(px(12.)).rounded(px(4.)).bg(shade))
                        .child(div().w(px(sub_w)).h(px(10.)).rounded(px(4.)).bg(shade)),
                )
                .child(div().w(px(36.)).h(px(12.)).rounded(px(4.)).bg(shade));
            lined_row(row)
        })
        .collect();

    let body = if two_columns {
        two_column_flow(rows)
    } else {
        div().flex().flex_col().children(rows)
    };

    div()
        .debug_selector(move || selector.to_owned())
        .flex()
        .flex_col()
        .child(list_heading_plain(title))
        .child(body)
}

fn render_time_placeholders(when: HistoryWhen, content: f32) -> Div {
    let title = match when {
        HistoryWhen::AllTime => "Years",
        HistoryWhen::Year(_) => "Months",
    };
    let row_h = WallStyle::List.row_height();
    let shade = theme::fill();
    let rows: Vec<Div> = (0..4)
        .map(|_| {
            lined_row(
                div()
                    .h(px(row_h))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .w(px(120.))
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(div().w(px(54.)).h(px(12.)).rounded(px(4.)).bg(shade))
                            .child(div().w(px(72.)).h(px(10.)).rounded(px(4.)).bg(shade)),
                    )
                    .child(div().flex_1().min_w_0())
                    .child(div().w(px(42.)).h(px(12.)).rounded(px(4.)).bg(shade)),
            )
        })
        .collect();
    let body = if content >= TIME_TWO_COLS {
        two_column_flow(rows)
    } else {
        div().flex().flex_col().children(rows)
    };
    div()
        .debug_selector(|| "history-placeholder-times".into())
        .flex()
        .flex_col()
        .child(list_heading_plain(title))
        .child(body)
}

fn render_list_failed(title: &'static str, kind: ListKind, cx: &Context<HistoryPage>) -> Div {
    div()
        .flex()
        .flex_col()
        .child(list_heading_plain(title))
        .child(list_error_row(kind, false, cx))
}

fn list_error_row(kind: ListKind, more: bool, cx: &Context<HistoryPage>) -> Div {
    let (id, retry_id, noun) = match (kind, more) {
        (ListKind::Artists, true) => (
            "history-expand-error-artists",
            "history-expand-retry-artists",
            "artists",
        ),
        (ListKind::Albums, true) => (
            "history-expand-error-albums",
            "history-expand-retry-albums",
            "albums",
        ),
        (ListKind::Songs, true) => (
            "history-expand-error-songs",
            "history-expand-retry-songs",
            "songs",
        ),
        (ListKind::Artists, false) => (
            "history-list-error-artists",
            "history-list-retry-artists",
            "artists",
        ),
        (ListKind::Albums, false) => (
            "history-list-error-albums",
            "history-list-retry-albums",
            "albums",
        ),
        (ListKind::Songs, false) => (
            "history-list-error-songs",
            "history-list-retry-songs",
            "songs",
        ),
    };
    let qualifier = if more { "more " } else { "" };
    div()
        .debug_selector(move || id.to_owned())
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

fn render_artists_list(
    artists: &[HeardArtist],
    total: u64,
    sort: HistorySort,
    expanded: bool,
    expand_failed: bool,
    thumbs: &mut ImageCache,
    cx: &Context<HistoryPage>,
) -> Div {
    let limit = if expanded {
        EXPANDED_LIMIT as usize
    } else {
        COLLAPSED_LIMIT as usize
    };
    let mut rows = div().flex().flex_col();
    if artists.is_empty() {
        rows = rows.child(empty_list_note());
    } else {
        for (idx, artist) in artists.iter().take(limit).enumerate() {
            let art = artist.image_id.map(Id::from);
            let pic = music_pic(thumbs, art, &artist.name, true);
            let sub = secondary_metric(artist.heard.plays, artist.heard.days, sort);
            let (value, unit) = primary_metric(artist.heard.plays, artist.heard.days, sort);
            let open = artist
                .artist_id
                .map(|id| (Id::from(id), SharedString::from(artist.name.clone())));
            let clickable = open.is_some();
            let row = music_row(
                ("hist-artist", idx),
                pic,
                artist.name.clone(),
                sub,
                value,
                unit,
                clickable,
            )
            .when_some(open, |el, (id, name)| {
                el.keyboard_button(format!("Open {name}"), theme::focus_ring())
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(HistoryEvent::OpenArtist(id, name.clone()));
                    }))
            });
            rows = rows.child(lined_row(row));
        }
    }
    div()
        .flex()
        .flex_col()
        .child(list_heading(
            "Artists",
            total,
            Some((ListKind::Artists, expanded)),
            Some(cx),
        ))
        .child(rows)
        .when(expand_failed, |col| {
            col.child(list_error_row(ListKind::Artists, true, cx))
        })
}

fn render_albums_list(
    albums: &[HeardAlbum],
    total: u64,
    sort: HistorySort,
    expanded: bool,
    expand_failed: bool,
    thumbs: &mut ImageCache,
    cx: &Context<HistoryPage>,
) -> Div {
    let limit = if expanded {
        EXPANDED_LIMIT as usize
    } else {
        COLLAPSED_LIMIT as usize
    };
    let mut rows = div().flex().flex_col();
    if albums.is_empty() {
        rows = rows.child(empty_list_note());
    } else {
        for (idx, album) in albums.iter().take(limit).enumerate() {
            let art = album.image_id.map(Id::from);
            let pic = music_pic(thumbs, art, &album.name, false);
            let sub = join_subtitle(
                &album.artist_name,
                secondary_metric(album.heard.plays, album.heard.days, sort),
            );
            let (value, unit) = primary_metric(album.heard.plays, album.heard.days, sort);
            let tile = album.release_group_id.map(|rg_id| AlbumTile {
                album: AlbumRef::ReleaseGroup { id: rg_id },
                title: Some(album.name.clone()),
                artist_credit: (!album.artist_name.is_empty()).then(|| Credit {
                    text: album.artist_name.clone(),
                    artist_ids: Vec::new(),
                }),
                year: None,
                track_count: 0,
                duration_ms: 0,
                version_count: 1,
                image_id: album.image_id,
                quality: None,
                play_count: Some(album.heard.plays),
            });
            let clickable = tile.is_some();
            let title = album.name.clone();
            let row = music_row(
                ("hist-album", idx),
                pic,
                title.clone(),
                sub,
                value,
                unit,
                clickable,
            )
            .when_some(tile, |el, tile| {
                el.keyboard_button(format!("Open {title}"), theme::focus_ring())
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(HistoryEvent::OpenAlbum(tile.clone()));
                    }))
            });
            rows = rows.child(lined_row(row));
        }
    }
    div()
        .flex()
        .flex_col()
        .child(list_heading(
            "Albums",
            total,
            Some((ListKind::Albums, expanded)),
            Some(cx),
        ))
        .child(rows)
        .when(expand_failed, |col| {
            col.child(list_error_row(ListKind::Albums, true, cx))
        })
}

fn render_songs_list(
    slice: &super::ListSlice<HeardSong>,
    sort: HistorySort,
    expanded: bool,
    expand_failed: bool,
    two_columns: bool,
    thumbs: &mut ImageCache,
    cx: &Context<HistoryPage>,
) -> Div {
    let limit = if expanded {
        EXPANDED_LIMIT as usize
    } else {
        COLLAPSED_LIMIT as usize
    };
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
            let sub = join_subtitle(
                &song.artist_name,
                secondary_metric(song.heard.plays, song.heard.days, sort),
            );
            let (value, unit) = primary_metric(song.heard.plays, song.heard.days, sort);
            lined_row(music_row(
                ("hist-song", idx),
                pic,
                song.title.clone(),
                sub,
                value,
                unit,
                false,
            ))
        })
        .collect();

    let body = if shown.is_empty() {
        div().child(empty_list_note())
    } else if two_columns && shown.len() > 1 {
        two_column_flow(shown)
    } else {
        div().flex().flex_col().children(shown)
    };

    div()
        .flex()
        .flex_col()
        .child(list_heading(
            "Songs",
            slice.total,
            Some((ListKind::Songs, expanded)),
            Some(cx),
        ))
        .child(body)
        .when(expand_failed, |col| {
            col.child(list_error_row(ListKind::Songs, true, cx))
        })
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
    let rows: Vec<Div> = span
        .buckets
        .iter()
        .filter_map(|bucket| {
            let year = bucket.period.parse::<i32>().ok()?;
            if bucket.plays == 0 {
                return None;
            }
            let bars = calendar.map_or([0u64; 12], |cal| cal.year_month_bars(year));
            let row = time_row(
                ("history-year", year as usize),
                Some(format!("history-year-{year}")),
                year.to_string(),
                plural(bucket.days, "day"),
                &bars,
                bucket.plays,
                palette.chart,
                col_w,
                true,
            )
            .keyboard_button(format!("Open {year}"), theme::focus_ring())
            .on_click(cx.listener(move |page, _, _, cx| {
                page.choose_when(HistoryWhen::Year(year), cx);
            }));
            Some(lined_row(row))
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
            .child(list_heading("Years", count, None, None))
            .child(body),
    )
}

fn render_months_section(
    year: i32,
    span: &HistorySpan,
    palette: &RiverPalette,
    content: f32,
) -> Option<Div> {
    let months: Vec<MonthRow> = group_year_months(year, span);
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
            // Month rows are informational in this step and must not look clickable.
            lined_row(time_row(
                ("history-month", m.month),
                None,
                label.to_owned(),
                plural(m.days, "day"),
                &m.daily,
                m.plays,
                palette.chart,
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
            .child(list_heading("Months", count, None, None))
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
    id: impl Into<gpui::ElementId>,
    pic: Div,
    title: String,
    subtitle: String,
    count: u64,
    unit: &'static str,
    clickable: bool,
) -> Stateful<Div> {
    let row_h = WallStyle::List.row_height();
    div()
        .id(id)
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
        .child(metric_column(count, unit))
}

#[allow(clippy::too_many_arguments)]
fn time_row(
    id: impl Into<gpui::ElementId>,
    selector: Option<String>,
    label: String,
    days_label: String,
    bars: &[u64],
    plays: u64,
    chart_color: Rgba,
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
            row.child(spark_bars(bars, chart_color, spark_w))
        })
        .child(metric_column(plays, "play"))
}

fn spark_bars(values: &[u64], color: Rgba, width: f32) -> Div {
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
    for &value in values {
        let bar_h = if peak > 0 && value > 0 {
            ((value as f32 / peak as f32) * (HEIGHT - 1.))
                .round()
                .max(2.)
        } else {
            0.
        };
        row = row.child(
            div()
                .flex_1()
                .min_w(px(1.))
                .h_full()
                .flex()
                .items_end()
                .when(bar_h > 0., |slot| {
                    slot.child(div().w_full().h(px(bar_h)).rounded_t(px(1.5)).bg(color))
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

fn primary_metric(plays: u64, days: Option<u64>, sort: HistorySort) -> (u64, &'static str) {
    match sort {
        HistorySort::MostPlayed => (plays, "play"),
        HistorySort::MostDays => (days.unwrap_or(0), "day"),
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
    let side = WallStyle::List.side();
    let radius = if round { side / 2. } else { 6. };
    let picture = art.and_then(|id| {
        thumbs.protect(id);
        thumbs.get(id, THUMB_PX)
    });
    let has_picture = picture.is_some();
    let (top, bottom) = theme::soft(seed);
    let initial: String = seed
        .chars()
        .find(|ch| ch.is_alphanumeric())
        .map(|ch| ch.to_uppercase().collect())
        .unwrap_or_default();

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
                    .text_size(px(14.))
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
            (120, "play")
        );
        assert_eq!(
            secondary_metric(120, Some(45), HistorySort::MostPlayed),
            "45 days"
        );
        assert_eq!(
            primary_metric(120, Some(45), HistorySort::MostDays),
            (45, "day")
        );
        assert_eq!(
            secondary_metric(120, Some(45), HistorySort::MostDays),
            "120 plays"
        );
        assert_eq!(secondary_metric(1, Some(0), HistorySort::MostPlayed), "");
        assert_eq!(join_subtitle("Ada", "12 days".into()), "Ada · 12 days");
        assert_eq!(join_subtitle("Ada", String::new()), "Ada");
    }
}
