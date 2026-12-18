//! Lifetime and Year body views for History on contract 19.

use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, Rgba, SharedString, Stateful, StatefulInteractiveElement, Styled, StyledImage,
    Window, div, img, linear_color_stop, linear_gradient, px,
};
use ritornel_contract::Id;
use ritornel_ui::InteractiveExt as _;

use super::flow::{
    CalendarStream, CohortShare, FULL_MONTHS, MonthSummary, SHORT_MONTHS, Waters, YearSummary,
    mix_rgba,
};
use super::periods::{render_period_albums, render_period_artists, render_songs_section};
use super::route::{DirectoryKind, HistoryPeriod, HistorySubjectRef};
use super::{HistoryEvent, HistoryPage, THUMB_PX, this_day_block};
use crate::covers::ImageCache;
use crate::icons::icon;
use crate::library_header::DISPLAY_FONT;
use crate::theme;
use crate::words::{plural, thousands};

/// Content width below which two-column History sections stack into one column.
const TWO_COLUMNS: f32 = 960.;
/// Gap between side-by-side History body columns.
const COLUMN_GAP: f32 = 40.;

/// Renders the Lifetime body below the river: top artists, top albums, On this day,
/// and the clickable Year-by-year table.
pub(super) fn render_lifetime(
    page: &mut HistoryPage,
    cal: &Arc<CalendarStream>,
    waters: &Waters,
    content: f32,
    gutter: f32,
    window: &Window,
    cx: &mut Context<HistoryPage>,
) -> Div {
    let v20 = page.v20;
    let HistoryPage {
        read: Some(read),
        songs_read,
        thumbs,
        hover,
        ..
    } = page
    else {
        return div();
    };

    let (two, left_w, right_w) = split_columns(content, 0.6);
    let heading_size = if two { 23. } else { 20. };
    let show_sparkline = left_w >= 480.;
    let spark_w = (left_w * 0.28).clamp(108., 210.);
    let spark_h = if two { 30. } else { 26. };
    let hovered_year_idx = hover.map(|h| h.year_idx);
    let active_history_years = cal.active_years();
    let portrait_size = if two { 50. } else { 42. };
    let artist_row_h = if two { 70. } else { 60. };
    let artist_name_size = if two { 16. } else { theme::text::ROW_TITLE };
    let artist_count_size = if two { 16.5 } else { 15. };
    let album_cover_size = if two { 44. } else { 40. };
    let album_row_h = if two { 58. } else { 52. };

    let mut artist_rows = div().flex().flex_col();
    for (idx, artist) in read.artists.iter().enumerate() {
        let art = artist
            .artist_id
            .and_then(|id| read.extras.artist_art.get(&id).copied());
        let portrait = thumb(thumbs, art, portrait_size, portrait_size / 2., "person");
        let active_years = read
            .extras
            .artist_years
            .get(&artist.key)
            .map(|yp| yp.iter().filter(|y| y.plays > 0).count())
            .filter(|&n| n > 0);
        let sub = format_tenure(
            active_years,
            active_history_years,
            artist.heard.first_played_date.as_deref(),
        );
        let spark = show_sparkline.then(|| {
            read.extras.artist_years.get(&artist.key).map(|yp| {
                let mut counts = vec![0u64; cal.years];
                for entry in yp {
                    if let Some(y_idx) = cal.year_index(entry.year)
                        && let Some(slot) = counts.get_mut(y_idx)
                    {
                        *slot = entry.plays;
                    }
                }
                mini_sparkline(&counts, waters, hovered_year_idx, spark_w, spark_h)
            })
        });
        let open_artist = artist
            .artist_id
            .map(|id| (Id::from(id), SharedString::from(artist.name.clone())));
        let subj = HistorySubjectRef::from_artist(artist);
        let clickable = v20 || open_artist.is_some();
        let inner = row_inner(
            ("hist-artist", idx),
            artist_row_h,
            theme::space::MD,
            clickable,
        )
        .when(v20, |row| {
            let s = subj.clone();
            row.on_click(cx.listener(move |page, _, _, cx| {
                page.open_subject(s.clone(), cx);
            }))
        })
        .when(!v20, |row| {
            row.when_some(open_artist, |row, (id, name)| {
                row.on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(HistoryEvent::OpenArtist(id, name.clone()));
                }))
            })
        })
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
                        .text_size(px(artist_name_size))
                        .line_height(px(artist_name_size + 4.))
                        .font_weight(theme::text::WEIGHT_SEMIBOLD)
                        .text_color(theme::ink())
                        .child(artist.name.clone()),
                )
                .when_some(sub, |col, text| {
                    col.child(
                        div()
                            .text_size(px(theme::text::LABEL))
                            .text_color(theme::dim())
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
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
        .child(play_count_column(
            artist.heard.plays,
            artist_count_size,
            74.,
        ))
        .child(trailing_chevron(clickable));
        artist_rows = artist_rows.child(lined_row(inner));
    }

    let artists_heading = if v20 && read.artists_total > 0 {
        section_heading_all(
            "Most played artists",
            heading_size,
            read.artists_total,
            waters.lit,
            "all-artists",
            cx.listener(|page, _, _, cx| page.open_directory(DirectoryKind::Artists, cx)),
        )
    } else {
        section_heading(
            "Most played artists",
            heading_size,
            (read.artists_total > 0).then(|| plural(read.artists_total, "artist")),
        )
    };
    let artists_section = (!read.artists.is_empty()).then(|| {
        div()
            .w(px(left_w))
            .flex()
            .flex_col()
            .child(artists_heading)
            .child(artist_rows)
    });

    let mut album_rows = div().flex().flex_col();
    for (idx, album) in read.albums.iter().enumerate() {
        let tile = album
            .release_group_id
            .and_then(|rg| read.extras.album_tiles.get(&rg).cloned());
        let art = tile.as_ref().and_then(|t| t.image_id).map(Id::from);
        let cover = thumb(thumbs, art, album_cover_size, theme::radius::SM, "disc");
        let clickable = v20 || tile.is_some();
        let subj = HistorySubjectRef::from_album(album);
        let inner = row_inner(
            ("hist-album", idx),
            album_row_h,
            theme::space::SM,
            clickable,
        )
        .when(v20, |row| {
            let s = subj.clone();
            row.on_click(cx.listener(move |page, _, _, cx| {
                page.open_subject(s.clone(), cx);
            }))
        })
        .when(!v20, |row| {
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
        .child(play_count_column(album.heard.plays, 15., 56.))
        .child(trailing_chevron(clickable));
        album_rows = album_rows.child(lined_row(inner));
    }

    let songs_block = render_songs_section(
        songs_read,
        HistoryPeriod::Lifetime,
        waters,
        heading_size,
        (false, Some(5)),
        cx,
    );
    let has_right = !read.albums.is_empty() || songs_block.is_some() || !read.remembered.is_empty();
    let right_col = has_right.then(|| {
        let day_room = if two { right_w } else { right_w.min(680.) };
        div()
            .w(px(right_w))
            .flex()
            .flex_col()
            .gap(px(theme::space::XXL))
            .when(!read.albums.is_empty(), |col| {
                let heading = if v20 && read.albums_total > 0 {
                    section_heading_all(
                        "Most played albums",
                        heading_size,
                        read.albums_total,
                        waters.lit,
                        "all-albums",
                        cx.listener(|page, _, _, cx| {
                            page.open_directory(DirectoryKind::Albums, cx);
                        }),
                    )
                } else {
                    section_heading(
                        "Most played albums",
                        heading_size,
                        (read.albums_total > 0).then(|| plural(read.albums_total, "album")),
                    )
                };
                col.child(div().flex().flex_col().child(heading).child(album_rows))
            })
            .children(songs_block)
            .when(!read.remembered.is_empty(), |col| {
                col.child(
                    div()
                        .when(!two, |d| d.max_w(px(680.)))
                        .child(this_day_block(&read.remembered, day_room, window)),
                )
            })
    });

    let top_block = match (artists_section, right_col) {
        (Some(left), Some(right)) => Some(two_columns(two, left, right)),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    };

    let year_table = render_year_table(
        &cal.year_summaries(),
        cal.first_year,
        waters,
        content,
        heading_size,
        cx,
    );

    div()
        .px(px(gutter))
        .pt(px(theme::space::XXL))
        .flex()
        .flex_col()
        .gap(px(36.))
        .children(top_block)
        .child(year_table)
}

/// Renders the Year body below the opened river: Month by month, Where `<year>` came from,
/// and (on Contract 20) the year's top artists, albums, and tracks.
pub(super) fn render_year(
    page: &mut HistoryPage,
    active_hover_month: Option<usize>,
    cal: &Arc<CalendarStream>,
    year: i32,
    waters: &Waters,
    (content, gutter): (f32, f32),
    cx: &mut Context<HistoryPage>,
) -> Div {
    let months = cal.year_months(year);
    let cohorts = cal.year_cohorts(year);
    let total = cal.year_plays(year);
    if total == 0 {
        return div().px(px(gutter)).pt(px(36.)).child(
            div()
                .text_size(px(theme::text::BODY))
                .text_color(theme::dim())
                .child(format!("No plays recorded in {year}.")),
        );
    }

    let (two, left_w, right_w) = split_columns(content, 0.58);
    let heading_size = if two { 23. } else { 20. };
    let v20 = page.v20;

    let rankings = if v20
        && let HistoryPage {
            period_read: Some(read),
            songs_read,
            thumbs,
            ..
        } = page
        && read.period == HistoryPeriod::Year(year)
        && !read.loading
    {
        let artists_col = (!read.artists.is_empty()).then(|| {
            render_period_artists(
                (&read.artists, read.artists_total),
                (&read.artist_art, &read.artist_series),
                thumbs,
                waters,
                (left_w, two, heading_size, 12),
                (active_hover_month, true),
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
            HistoryPeriod::Year(year),
            waters,
            heading_size,
            (false, Some(5)),
            cx,
        );
        let right_col = (albums_block.is_some() || songs_block.is_some()).then(|| {
            div()
                .w(px(right_w))
                .flex()
                .flex_col()
                .gap(px(theme::space::XXL))
                .children(albums_block)
                .children(songs_block)
        });
        match (artists_col, right_col) {
            (Some(left), Some(right)) => Some(two_columns(two, left, right)),
            (Some(only), None) | (None, Some(only)) => Some(only),
            (None, None) => None,
        }
    } else {
        None
    };

    let months_col = render_month_rows(
        year,
        v20,
        active_hover_month,
        &months,
        waters,
        (left_w, heading_size),
        cx,
    );
    let cohorts_col = render_cohort_rows(
        cal,
        v20,
        year,
        &cohorts,
        waters,
        (right_w, heading_size),
        cx,
    );

    div()
        .px(px(gutter))
        .pt(px(theme::space::XXL))
        .flex()
        .flex_col()
        .gap(px(36.))
        .children(rankings)
        .child(two_columns(two, months_col, cohorts_col))
}

pub(super) fn split_columns(content: f32, left_share: f32) -> (bool, f32, f32) {
    let two = content >= TWO_COLUMNS;
    if two {
        let left_w = ((content - COLUMN_GAP) * left_share).floor();
        let right_w = content - COLUMN_GAP - left_w;
        (true, left_w, right_w)
    } else {
        (false, content, content)
    }
}

pub(super) fn two_columns(two: bool, left: Div, right: Div) -> Div {
    if two {
        div()
            .flex()
            .items_start()
            .gap(px(COLUMN_GAP))
            .child(left)
            .child(right)
    } else {
        div()
            .flex()
            .flex_col()
            .gap(px(theme::space::XXL))
            .child(left)
            .child(right)
    }
}

fn render_year_table(
    years: &[YearSummary],
    first_year: i32,
    waters: &Waters,
    content: f32,
    heading_size: f32,
    cx: &mut Context<HistoryPage>,
) -> Div {
    let show_artists = content >= 680.;
    let show_spark = content >= 520.;
    let col_label = |text: &'static str| {
        div()
            .text_size(px(11.5))
            .font_weight(theme::text::WEIGHT_MEDIUM)
            .text_color(theme::faint())
            .child(text)
    };
    let table_header = div()
        .h(px(30.))
        .border_b_1()
        .border_color(theme::line())
        .flex()
        .items_center()
        .gap(px(theme::space::XL))
        .child(col_label("Year").w(px(56.)).flex_none())
        .when(show_spark, |row| {
            row.child(col_label("Activity").w(px(116.)).flex_none())
        })
        .when(show_artists, |row| {
            row.child(col_label("Top artists").flex_1().min_w_0())
        })
        .when(!show_artists, |row| row.child(div().flex_1()))
        .child(
            col_label("First heard")
                .w(px(108.))
                .flex_none()
                .text_right(),
        )
        .child(col_label("Plays").w(px(74.)).flex_none().text_right())
        .child(div().w(px(13.)).flex_none());

    let mut rows = div().flex().flex_col();
    for summary in years {
        let year = summary.year;
        let pct_new = if summary.plays > 0 && year != first_year && summary.new_artist_plays > 0 {
            Some(((summary.new_artist_plays as f32 / summary.plays as f32) * 100.).round() as u64)
        } else {
            None
        };
        let inner = row_inner(("year-row", year as usize), 50., theme::space::SM, true)
            .gap(px(theme::space::XL))
            .on_click(cx.listener(move |page, _, _, cx| {
                page.choose_period(HistoryPeriod::Year(year), cx);
            }))
            .child(
                div()
                    .w(px(56.))
                    .flex_none()
                    .font_family(DISPLAY_FONT)
                    .text_size(px(17.5))
                    .font_weight(theme::text::WEIGHT_SEMIBOLD)
                    .font_features(crate::bar::tabular())
                    .text_color(theme::ink())
                    .child(year.to_string()),
            )
            .when(show_spark, |row| {
                row.child(mini_sparkline(&summary.months, waters, None, 116., 24.))
            })
            .when(show_artists, |row| {
                row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(theme::text::CONTROL))
                        .text_color(theme::dim())
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(summary.artists.join(", ")),
                )
            })
            .when(!show_artists, |row| row.child(div().flex_1()))
            .child(
                div()
                    .w(px(108.))
                    .flex_none()
                    .text_right()
                    .text_size(px(theme::text::LABEL))
                    .font_features(crate::bar::tabular())
                    .text_color(theme::dim())
                    .child(pct_new.map_or_else(|| "–".to_owned(), |p| format!("{p}%"))),
            )
            .child(
                div()
                    .w(px(74.))
                    .flex_none()
                    .text_right()
                    .text_size(px(theme::text::ROW_TITLE))
                    .font_weight(theme::text::WEIGHT_SEMIBOLD)
                    .font_features(crate::bar::tabular())
                    .text_color(theme::ink())
                    .child(thousands(summary.plays)),
            )
            .child(trailing_chevron(true));
        rows = rows.child(lined_row(inner));
    }

    div()
        .flex()
        .flex_col()
        .child(section_heading(
            "Year by year",
            heading_size,
            Some(plural(years.len() as u64, "active year")),
        ))
        .child(table_header)
        .child(rows)
}

fn render_month_rows(
    year: i32,
    v20: bool,
    active_hover_month: Option<usize>,
    months: &[MonthSummary],
    waters: &Waters,
    (width, heading_size): (f32, f32),
    cx: &mut Context<HistoryPage>,
) -> Div {
    let peak = months.iter().map(|m| m.plays).max().unwrap_or(0);
    let show_artists = width >= 360.;
    let artist_limit = if width >= 600. { 3 } else { 2 };
    let bar_w = (width * 0.20).clamp(56., 124.);
    let track = theme::fill();
    let lit_bg = Rgba {
        a: if theme::dark() { 0.12 } else { 0.09 },
        ..waters.lit
    };
    let bar_grad = linear_gradient(
        90.,
        linear_color_stop(mix_rgba(waters.lit, waters.ground, 0.22), 0.),
        linear_color_stop(waters.lit, 1.),
    );
    let mut rows = div().flex().flex_col();
    for item in months {
        let month_idx = item.month;
        let name = FULL_MONTHS.get(month_idx).copied().unwrap_or_default();
        let active = item.plays > 0;
        let hovered = active_hover_month == Some(month_idx);
        let fill_w = if peak > 0 && item.plays > 0 {
            ((item.plays as f32 / peak as f32) * bar_w).max(4.)
        } else {
            0.
        };
        let artists_text = item
            .artists
            .iter()
            .take(artist_limit)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let clickable = v20 && active;
        let month_num = (month_idx + 1) as u8;
        let inner = div()
            .id(("month-row", month_idx))
            .debug_selector(move || format!("month-row-{year}-{month_num:02}"))
            .min_h(px(48.))
            .px(px(theme::space::SM))
            .mx(px(-theme::space::SM))
            .py(px(theme::space::SM))
            .rounded(px(theme::radius::SM))
            .when(hovered, |row| row.bg(lit_bg))
            .when(clickable, |row| {
                row.cursor_pointer()
                    .active(theme::pressed)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_period(HistoryPeriod::Month(year, month_num), cx);
                    }))
            })
            .flex()
            .items_center()
            .gap(px(theme::space::LG))
            .on_hover(cx.listener(move |page, is_over: &bool, _, cx| {
                if *is_over {
                    if page.row_hover_month != Some(month_idx) {
                        page.row_hover_month = Some(month_idx);
                        cx.notify();
                    }
                } else if page.row_hover_month == Some(month_idx) {
                    page.row_hover_month = None;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .w(px(84.))
                    .flex_none()
                    .text_size(px(theme::text::ROW_TITLE))
                    .font_weight(if hovered || active {
                        theme::text::WEIGHT_SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if hovered {
                        waters.lit
                    } else if active {
                        theme::ink()
                    } else {
                        theme::faint()
                    })
                    .child(name),
            )
            .child(
                div()
                    .w(px(bar_w))
                    .h(px(6.))
                    .flex_none()
                    .rounded(px(3.))
                    .bg(track)
                    .overflow_hidden()
                    .when(fill_w > 0., |bar| {
                        bar.child(div().h_full().w(px(fill_w)).rounded(px(3.)).bg(bar_grad))
                    }),
            )
            .when(show_artists, |row| {
                row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(theme::text::CONTROL))
                        .line_height(px(18.))
                        .text_color(theme::dim())
                        .child(artists_text),
                )
            })
            .when(!show_artists, |row| row.child(div().flex_1()))
            .child(
                div()
                    .flex_none()
                    .min_w(px(50.))
                    .text_right()
                    .text_size(px(theme::text::ROW_TITLE))
                    .font_weight(if active {
                        theme::text::WEIGHT_SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .font_features(crate::bar::tabular())
                    .text_color(if active { theme::ink() } else { theme::faint() })
                    .child(if active {
                        thousands(item.plays)
                    } else {
                        "–".to_owned()
                    }),
            )
            .when(v20, |row| row.child(trailing_chevron(clickable)));
        rows = rows.child(lined_row(inner));
    }
    div()
        .w(px(width))
        .flex()
        .flex_col()
        .child(section_heading("Month by month", heading_size, None))
        .child(rows)
}

fn render_cohort_rows(
    cal: &CalendarStream,
    v20: bool,
    year: i32,
    cohorts: &[CohortShare],
    waters: &Waters,
    (width, heading_size): (f32, f32),
    cx: &mut Context<HistoryPage>,
) -> Div {
    let mut rows = div().flex().flex_col();
    for (idx, cohort) in cohorts.iter().enumerate() {
        let swatch = waters.bands.get(cohort.band).copied().unwrap_or(waters.lit);
        let pct = (cohort.share * 100.).round() as u64;
        let jump_target = (cohort.year != year).then_some(cohort.year);
        let inner = row_inner(
            ("cohort-row", idx),
            50.,
            theme::space::SM,
            jump_target.is_some(),
        )
        .when_some(jump_target, |row, target| {
            row.on_click(cx.listener(move |page, _, _, cx| {
                page.choose_period(HistoryPeriod::Year(target), cx);
            }))
        })
        .child(
            div()
                .size(px(12.))
                .flex_none()
                .rounded(px(3.))
                .bg(swatch)
                .border_1()
                .border_color(theme::on_media::art_edge()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(theme::text::ROW_TITLE))
                        .font_weight(theme::text::WEIGHT_SEMIBOLD)
                        .font_features(crate::bar::tabular())
                        .text_color(theme::ink())
                        .child(cohort.year.to_string()),
                )
                .when(!cohort.artists.is_empty(), |col| {
                    let mut artist_line = div().flex().flex_wrap().items_center().gap(px(4.));
                    for (a_idx, name) in cohort.artists.iter().enumerate() {
                        if a_idx > 0 {
                            artist_line = artist_line.child(
                                div()
                                    .text_size(px(theme::text::LABEL))
                                    .text_color(theme::faint())
                                    .child("·"),
                            );
                        }
                        let link = v20.then(|| cal.artist_ref_by_name(name)).flatten();
                        artist_line = artist_line.child(
                            div()
                                .id(("cohort-artist", idx * 8 + a_idx))
                                .text_size(px(theme::text::LABEL))
                                .text_color(theme::dim())
                                .when_some(link, |el, subj| {
                                    el.cursor_pointer()
                                        .rounded(px(3.))
                                        .hover(|s| s.text_color(waters.lit))
                                        .on_click(cx.listener(move |page, _, _, cx| {
                                            cx.stop_propagation();
                                            page.open_subject(subj.clone(), cx);
                                        }))
                                })
                                .child(name.clone()),
                        );
                    }
                    col.child(artist_line)
                }),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .items_end()
                .font_features(crate::bar::tabular())
                .child(
                    div()
                        .text_size(px(theme::text::ROW_TITLE))
                        .font_weight(theme::text::WEIGHT_SEMIBOLD)
                        .text_color(theme::ink())
                        .child(thousands(cohort.plays)),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::dim())
                        .child(format!("{pct}%")),
                ),
        )
        .child(trailing_chevron(jump_target.is_some()));
        rows = rows.child(lined_row(inner));
    }
    div()
        .w(px(width))
        .flex()
        .flex_col()
        .child(section_heading(
            format!("Where {year} came from"),
            heading_size,
            Some("First-heard year".to_owned()),
        ))
        .child(rows)
}

/// Wraps a row in an unrounded hairline container so hover rounding never curls separator ends.
pub(super) fn lined_row(inner: impl IntoElement) -> Div {
    div().border_b_1().border_color(theme::line()).child(inner)
}

pub(super) fn row_inner(
    id: impl Into<gpui::ElementId>,
    min_h: f32,
    pad_y: f32,
    clickable: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .min_h(px(min_h))
        .px(px(theme::space::SM))
        .mx(px(-theme::space::SM))
        .py(px(pad_y))
        .flex()
        .items_center()
        .gap(px(theme::space::LG))
        .when(clickable, |row| {
            row.cursor_pointer()
                .rounded(px(theme::radius::SM))
                .hover(theme::hovered)
                .active(theme::pressed)
        })
}

pub(super) fn play_count_column(plays: u64, size: f32, min_w: f32) -> Div {
    div()
        .flex_none()
        .min_w(px(min_w))
        .flex()
        .flex_col()
        .items_end()
        .font_features(crate::bar::tabular())
        .child(
            div()
                .text_size(px(size))
                .line_height(px(size + 3.))
                .font_weight(FontWeight::BOLD)
                .text_color(theme::ink())
                .child(thousands(plays)),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(theme::dim())
                .child(if plays == 1 { "play" } else { "plays" }),
        )
}

pub(super) fn trailing_chevron(clickable: bool) -> AnyElement {
    if clickable {
        icon("chevronRight", 13., theme::faint()).into_any_element()
    } else {
        div().w(px(13.)).flex_none().into_any_element()
    }
}

pub(super) fn section_heading(
    title: impl Into<SharedString>,
    size: f32,
    right: Option<String>,
) -> Div {
    div()
        .flex()
        .items_baseline()
        .justify_between()
        .pb(px(theme::space::MD))
        .border_b_1()
        .border_color(theme::line())
        .child(
            div()
                .font_family(DISPLAY_FONT)
                .text_size(px(size))
                .line_height(px(size + 6.))
                .font_weight(theme::text::WEIGHT_SEMIBOLD)
                .text_color(theme::ink())
                .child(title.into()),
        )
        .when_some(right, |row, text| {
            row.child(
                div()
                    .text_size(px(theme::text::LABEL))
                    .text_color(theme::dim())
                    .font_features(crate::bar::tabular())
                    .child(text),
            )
        })
}

/// Section heading with a clickable warm-accent `"All N >"` directory link.
pub(super) fn section_heading_all(
    title: impl Into<SharedString>,
    size: f32,
    total: u64,
    accent: Rgba,
    id: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> Div {
    div()
        .flex()
        .items_baseline()
        .justify_between()
        .pb(px(theme::space::MD))
        .border_b_1()
        .border_color(theme::line())
        .child(
            div()
                .font_family(DISPLAY_FONT)
                .text_size(px(size))
                .line_height(px(size + 6.))
                .font_weight(theme::text::WEIGHT_SEMIBOLD)
                .text_color(theme::ink())
                .child(title.into()),
        )
        .child(
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .flex()
                .items_center()
                .gap(px(theme::space::XXS))
                .px(px(theme::space::SM))
                .mr(px(-theme::space::SM))
                .py(px(theme::space::XXS))
                .rounded(px(theme::radius::SM))
                .cursor_pointer()
                .hover(theme::hovered)
                .active(theme::pressed)
                .on_click(on_click)
                .child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .font_features(crate::bar::tabular())
                        .text_color(accent)
                        .child(format!("All {}", thousands(total))),
                )
                .child(icon("chevronRight", 11., accent)),
        )
}

pub(super) fn thumb(
    thumbs: &mut ImageCache,
    art: Option<Id>,
    size: f32,
    radius: f32,
    placeholder: &'static str,
) -> Div {
    let picture = art.and_then(|id| {
        thumbs.protect(id);
        thumbs.get(id, THUMB_PX)
    });
    let has_picture = picture.is_some();
    div()
        .relative()
        .flex_none()
        .size(px(size))
        .rounded(px(radius))
        .overflow_hidden()
        .bg(theme::fill())
        .flex()
        .items_center()
        .justify_center()
        .when_some(picture, |box_el, pic| {
            box_el
                .child(
                    img(pic)
                        .absolute()
                        .inset_0()
                        .size(px(size))
                        .rounded(px(radius))
                        .object_fit(ObjectFit::Cover),
                )
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(px(radius))
                        .border_1()
                        .border_color(theme::on_media::art_edge()),
                )
        })
        .when(!has_picture, |box_el| {
            box_el.child(icon(placeholder, size * 0.42, theme::faint()))
        })
}

/// Shared "Jump to date" / "Jump to year" header trigger button.
pub(super) fn jump_date_button(
    id: &'static str,
    v20: bool,
    waters: &Waters,
    jump_open: bool,
    cx: &mut Context<HistoryPage>,
) -> gpui::Stateful<Div> {
    let label = if v20 { "Jump to date" } else { "Jump to year" };
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .flex_none()
        .h(px(theme::control::POP_UP))
        .px(px(theme::space::LG))
        .rounded(px(theme::radius::MD))
        .bg(if jump_open {
            Rgba {
                a: 0.2,
                ..waters.lit
            }
        } else {
            theme::fill()
        })
        .hover(theme::hovered_on_fill)
        .active(theme::pressed)
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(theme::space::SM))
        .keyboard_disclosure(label, jump_open, theme::focus_ring())
        .on_click(cx.listener(|page, _, _, cx| page.toggle_jump(cx)))
        .child(icon("calendar", 14., waters.lit))
        .child(
            div()
                .text_size(px(theme::text::CONTROL))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .text_color(theme::ink())
                .whitespace_nowrap()
                .child(label),
        )
        .child(icon("chevron", 12., theme::dim()))
}

/// Shared pinned top bar used by Listening in context, Subject, and Directory views.
pub(super) fn pinned_back_bar(
    (bar_id, back_id, jump_id): (&'static str, &'static str, &'static str),
    back_label: String,
    on_back: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    trailing: Option<AnyElement>,
    waters: &Waters,
    (height, width, gutter, jump_open): (f32, f32, f32, bool),
    cx: &mut Context<HistoryPage>,
) -> gpui::Stateful<Div> {
    let bg = theme::bg();
    let wash = linear_gradient(
        180.,
        linear_color_stop(waters.wash_top, 0.),
        linear_color_stop(bg, 1.),
    );
    div()
        .id(bar_id)
        .absolute()
        .top_0()
        .left_0()
        .w(px(width))
        .h(px(height))
        .px(px(gutter))
        .bg(wash)
        .block_mouse_except_scroll()
        .border_b_1()
        .border_color(theme::line())
        .flex()
        .items_center()
        .gap(px(theme::space::MD))
        .child(
            div()
                .id(back_id)
                .debug_selector(move || back_id.to_owned())
                .flex_none()
                .flex()
                .items_center()
                .gap(px(theme::space::XXS))
                .px(px(theme::space::SM))
                .ml(px(-theme::space::SM))
                .h(px(28.))
                .rounded(px(theme::radius::SM))
                .cursor_pointer()
                .hover(theme::hovered)
                .active(theme::pressed)
                .on_click(on_back)
                .child(icon("back", 12., waters.lit))
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(waters.lit)
                        .child(back_label),
                ),
        )
        .child(div().flex_1())
        .children(trailing)
        .child(jump_date_button(jump_id, true, waters, jump_open, cx))
}

/// Shared muted loading / status message padded to the page gutter.
pub(super) fn loading_notice(gutter: f32, msg: impl Into<gpui::SharedString>) -> Div {
    div().px(px(gutter)).pt(px(36.)).child(
        div()
            .text_size(px(theme::text::BODY))
            .text_color(theme::dim())
            .child(msg.into()),
    )
}

pub(super) fn mini_sparkline(
    counts: &[u64],
    waters: &Waters,
    linked_index: Option<usize>,
    width: f32,
    height: f32,
) -> Div {
    let peak = counts.iter().copied().max().unwrap_or(0);
    let rule = theme::line();
    let accent = waters.lit;
    let base = mix_rgba(
        accent,
        waters.ground,
        if theme::dark() { 0.42 } else { 0.25 },
    );
    let bar_grad = linear_gradient(
        180.,
        linear_color_stop(Rgba { a: 0.92, ..accent }, 0.),
        linear_color_stop(Rgba { a: 0.62, ..base }, 1.),
    );
    let lit_grad = linear_gradient(
        180.,
        linear_color_stop(accent, 0.),
        linear_color_stop(Rgba { a: 0.85, ..base }, 1.),
    );
    let mut row = div()
        .flex_none()
        .w(px(width))
        .h(px(height))
        .flex()
        .items_end()
        .gap(px(2.));
    for (idx, &count) in counts.iter().enumerate() {
        let linked = linked_index == Some(idx);
        let bar_h = if peak > 0 && count > 0 {
            ((count as f32 / peak as f32) * height).max(2.5)
        } else {
            0.
        };
        row = row.child(
            div()
                .flex_1()
                .h_full()
                .flex()
                .items_end()
                .border_b_1()
                .border_color(if linked { accent } else { rule })
                .when(linked, |col| col.bg(Rgba { a: 0.14, ..accent }))
                .when(bar_h > 0., |col| {
                    col.child(div().w_full().h(px(bar_h)).rounded_t(px(2.)).bg(if linked {
                        lit_grad
                    } else {
                        bar_grad
                    }))
                }),
        );
    }
    row
}

fn format_tenure(
    active_years: Option<usize>,
    active_history_years: usize,
    date: Option<&str>,
) -> Option<String> {
    let since = format_since(date);
    let years = active_years.map(|n| {
        if active_history_years > 1 && n >= active_history_years {
            format!("All {}", plural(active_history_years as u64, "year"))
        } else {
            plural(n as u64, "year")
        }
    });
    match (years, since) {
        (Some(y), Some(s)) => Some(format!("{y} · {s}")),
        (Some(y), None) => Some(y),
        (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

fn format_since(date: Option<&str>) -> Option<String> {
    let date = date?;
    let mut parts = date.split('-');
    let year = parts.next()?;
    let month: usize = parts.next()?.parse().ok()?;
    let name = SHORT_MONTHS.get(month.checked_sub(1)?)?;
    Some(format!("Since {name} {year}"))
}

#[cfg(test)]
mod tests {
    use super::{format_since, format_tenure};

    #[test]
    fn format_since_parses_iso_dates_and_rejects_bad_months() {
        assert_eq!(
            format_since(Some("2014-05-19")),
            Some("Since May 2014".to_owned())
        );
        assert_eq!(
            format_since(Some("2021-12-01")),
            Some("Since Dec 2021".to_owned())
        );
        assert_eq!(format_since(Some("2021-00-01")), None);
        assert_eq!(format_since(Some("2021-13-01")), None);
        assert_eq!(format_since(None), None);
    }

    #[test]
    fn format_tenure_recognizes_all_active_years_even_with_history_gaps() {
        assert_eq!(
            format_tenure(Some(5), 5, Some("2015-03-10")),
            Some("All 5 years · Since Mar 2015".to_owned())
        );
        assert_eq!(
            format_tenure(Some(3), 5, Some("2018-09-02")),
            Some("3 years · Since Sep 2018".to_owned())
        );
        assert_eq!(
            format_tenure(Some(1), 1, Some("2026-01-01")),
            Some("1 year · Since Jan 2026".to_owned())
        );
        assert_eq!(
            format_tenure(None, 5, Some("2019-07-04")),
            Some("Since Jul 2019".to_owned())
        );
        assert_eq!(format_tenure(None, 5, None), None);
    }
}
