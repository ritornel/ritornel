//! "Listening in context" view: one play surrounded by the music played before and after it.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, Rgba,
    StatefulInteractiveElement, Styled, div, linear_color_stop, linear_gradient, px,
};
use ritornel_contract::{AlbumTile, HistoryPlay, Id, PlayCursor, PlayId, TrackId};
use ritornel_ui::InteractiveExt as _;

use super::flow::Waters;
use super::route::{
    HistoryPeriod, HistorySubjectRef, compute_artist_run, format_clock_from_play, format_full_date,
    parse_ymd,
};
use super::views::{split_columns, thumb, two_columns};
use super::{HistoryEvent, HistoryPage};
use crate::icons::icon;
use crate::library_header::DISPLAY_FONT;
use crate::theme;
use crate::words::plural;

/// Fixed pinned header height for Listening in context.
pub(super) const CONTEXT_HEADER_H: f32 = 54.;

/// Chronological window centered on a single play, with bidirectional pagination cursors.
pub(super) struct ContextRead {
    pub focal_play_id: PlayId,
    pub plays: Vec<HistoryPlay>,
    pub older: Option<PlayCursor>,
    pub newer: Option<PlayCursor>,
    pub loading: bool,
    pub loading_older: bool,
    pub loading_newer: bool,
    pub focal_art: Option<Id>,
    pub focal_album_tile: Option<AlbumTile>,
}

impl ContextRead {
    pub(super) fn loading(focal_play_id: PlayId) -> Self {
        Self {
            focal_play_id,
            plays: Vec::new(),
            older: None,
            newer: None,
            loading: true,
            loading_older: false,
            loading_newer: false,
            focal_art: None,
            focal_album_tile: None,
        }
    }

    pub(super) fn focal_index(&self) -> Option<usize> {
        self.plays
            .iter()
            .position(|hp| hp.play.play_id == self.focal_play_id)
    }

    pub(super) fn focal_day(&self) -> Option<HistoryPeriod> {
        let idx = self.focal_index()?;
        let iso = self.plays.get(idx)?.play.local_date.as_deref()?;
        let (y, m, d) = parse_ymd(iso)?;
        Some(HistoryPeriod::Day(y, m, d))
    }

    /// Estimates the scroll offset in the timeline that places the focal row near the top third.
    pub(super) fn focal_scroll_y(&self) -> f32 {
        let Some(focal_idx) = self.focal_index() else {
            return 0.;
        };
        let mut y = theme::space::XXL + theme::control::REGULAR + theme::space::LG;
        let mut prev_date: Option<&str> = None;
        let mut prev_ms: Option<i64> = None;
        for (idx, hp) in self.plays.iter().enumerate() {
            let cur_date = hp.play.local_date.as_deref();
            if cur_date != prev_date && cur_date.is_some() {
                y += if idx == 0 { 44. } else { 58. };
            } else if idx > 0
                && gap_caption(prev_ms, hp.play.played_at_ms, hp.session_start).is_some()
            {
                y += 30.;
            }
            if idx == focal_idx {
                break;
            }
            y += 50.;
            prev_date = cur_date;
            prev_ms = hp.play.played_at_ms;
        }
        (y - 120.).max(0.)
    }
}

/// Pinned top bar for Listening in context (`< February 24, 2017` ... `Listening in context`).
pub(super) fn render_context_header(
    fallback_period: HistoryPeriod,
    read: Option<&ContextRead>,
    waters: &Waters,
    (width, gutter): (f32, f32),
    jump_open: bool,
    cx: &mut Context<HistoryPage>,
) -> gpui::Stateful<Div> {
    let day_period = read
        .and_then(ContextRead::focal_day)
        .unwrap_or(fallback_period);
    let back_label = day_period.short_label();
    let bg = theme::bg();
    let wash = linear_gradient(
        180.,
        linear_color_stop(waters.wash_top, 0.),
        linear_color_stop(bg, 1.),
    );

    div()
        .id("history-context-header")
        .absolute()
        .top_0()
        .left_0()
        .w(px(width))
        .h(px(CONTEXT_HEADER_H))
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
                .id("context-back-day")
                .debug_selector(|| "context-back-day".into())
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
                .on_click(cx.listener(move |page, _, _, cx| page.choose_period(day_period, cx)))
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
        .child(
            div()
                .text_size(px(theme::text::LABEL))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .text_color(theme::dim())
                .child("Listening in context"),
        )
        .child(
            div()
                .id("context-date-jump")
                .debug_selector(|| "context-date-jump".into())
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
                .keyboard_disclosure("Jump to date", jump_open, theme::focus_ring())
                .on_click(cx.listener(|page, _, _, cx| page.toggle_jump(cx)))
                .child(icon("calendar", 14., waters.lit))
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(theme::ink())
                        .whitespace_nowrap()
                        .child("Jump to date"),
                )
                .child(icon("chevron", 12., theme::dim())),
        )
}

/// Renders Listening in context: pinned left focal card on wide windows + scrollable timeline.
pub(super) fn render_play_context(
    page: &mut HistoryPage,
    waters: &Waters,
    (content, gutter): (f32, f32),
    cx: &mut Context<HistoryPage>,
) -> (Option<AnyElement>, Div) {
    let loading = page.context_read.as_ref().is_none_or(|r| r.loading);
    if loading {
        return (
            None,
            div().px(px(gutter)).pt(px(36.)).child(
                div()
                    .text_size(px(theme::text::BODY))
                    .text_color(theme::dim())
                    .child("Loading listening context…"),
            ),
        );
    }

    let HistoryPage {
        context_read: Some(read),
        thumbs,
        ..
    } = page
    else {
        return (None, div());
    };

    let Some(focal_idx) = read.focal_index() else {
        return (
            None,
            div().px(px(gutter)).pt(px(36.)).child(
                div()
                    .text_size(px(theme::text::BODY))
                    .text_color(theme::dim())
                    .child("This play is no longer in the history."),
            ),
        );
    };

    let (two, left_w, right_w) = split_columns(content, 0.32);
    let run = compute_artist_run(&read.plays, focal_idx);
    let summary_col = render_summary_col(read, focal_idx, &run, thumbs, waters, left_w, cx);
    let timeline_col = render_timeline_col(read, focal_idx, &run, waters, right_w, cx);

    if two {
        let pinned = div()
            .id("context-pinned-aside")
            .absolute()
            .top(px(CONTEXT_HEADER_H + theme::space::XXL))
            .left(px(gutter))
            .w(px(left_w))
            .block_mouse_except_scroll()
            .child(summary_col)
            .into_any_element();
        let body = div()
            .pl(px(gutter + left_w + 36.))
            .pr(px(gutter))
            .pt(px(theme::space::XXL))
            .child(timeline_col);
        (Some(pinned), body)
    } else {
        (
            None,
            div()
                .px(px(gutter))
                .pt(px(theme::space::XXL))
                .child(two_columns(false, summary_col, timeline_col)),
        )
    }
}

fn render_summary_col(
    read: &ContextRead,
    focal_idx: usize,
    run: &std::ops::Range<usize>,
    thumbs: &mut crate::covers::ImageCache,
    waters: &Waters,
    width: f32,
    cx: &mut Context<HistoryPage>,
) -> Div {
    let Some(focal) = read.plays.get(focal_idx) else {
        return div().w(px(width));
    };
    let title = focal
        .play
        .track
        .title
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Untitled track".to_owned());
    let artist = focal
        .play
        .track
        .artist
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown artist".to_owned());
    let album = focal.play.track.album.clone().unwrap_or_default();
    let (focal_clock, _) = format_clock_from_play(&focal.play);

    let run_len = run.len();
    let (headline, subline) = if run_len > 1 {
        let start_c = read
            .plays
            .get(run.start)
            .map(|hp| format_clock_from_play(&hp.play).0)
            .unwrap_or_default();
        let end_c = read
            .plays
            .get(run.end.saturating_sub(1))
            .map(|hp| format_clock_from_play(&hp.play).0)
            .unwrap_or_default();
        let span = if start_c == end_c {
            start_c
        } else {
            format!("{start_c} – {end_c}")
        };
        (artist.clone(), format!("{run_len} in a row · {span}"))
    } else {
        (title.clone(), artist.clone())
    };

    let available_ids: Vec<TrackId> = read
        .plays
        .get(run.clone())
        .unwrap_or_default()
        .iter()
        .filter_map(|hp| hp.play.track.track_id)
        .collect();
    let avail_count = available_ids.len();
    let unavailable = run_len.saturating_sub(avail_count);

    let art_size = width.clamp(120., 184.);
    let artwork = thumb(
        thumbs,
        read.focal_art,
        art_size,
        theme::radius::CARD_SM,
        "disc",
    );

    let replay_row: AnyElement = if avail_count > 0 {
        let btn_label = if run_len <= 1 {
            "Replay".to_owned()
        } else if avail_count == run_len {
            format!("Replay {}", plural(avail_count as u64, "song"))
        } else {
            format!("Replay {avail_count} of {run_len}")
        };
        let ids = available_ids;
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(theme::space::MD))
            .child(
                div()
                    .id("context-replay")
                    .debug_selector(|| "context-replay".into())
                    .h(px(theme::control::REGULAR))
                    .px(px(theme::space::XL))
                    .rounded(px(theme::radius::MD))
                    .bg(waters.lit)
                    .hover(theme::hovered)
                    .active(theme::pressed)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(px(theme::space::SM))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(HistoryEvent::PlayTracks(ids.clone()));
                    }))
                    .child(icon("play", 13., theme::on_media::dark()))
                    .child(
                        div()
                            .text_size(px(theme::text::CONTROL))
                            .font_weight(theme::text::WEIGHT_SEMIBOLD)
                            .text_color(theme::on_media::dark())
                            .child(btn_label),
                    ),
            )
            .when(unavailable > 0, |row| {
                row.child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .text_color(theme::dim())
                        .font_features(crate::bar::tabular())
                        .child(format!("{unavailable} unavailable")),
                )
            })
            .into_any_element()
    } else {
        div()
            .text_size(px(theme::text::LABEL))
            .text_color(theme::faint())
            .child("Not in library")
            .into_any_element()
    };

    let album_link = read.focal_album_tile.clone().map(|tile| {
        div()
            .id("context-open-album")
            .debug_selector(|| "context-open-album".into())
            .flex()
            .items_center()
            .gap(px(theme::space::XXS))
            .px(px(theme::space::SM))
            .ml(px(-theme::space::SM))
            .py(px(theme::space::XXS))
            .rounded(px(theme::radius::SM))
            .cursor_pointer()
            .hover(theme::hovered)
            .active(theme::pressed)
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(HistoryEvent::OpenAlbum(tile.clone()));
            }))
            .child(
                div()
                    .text_size(px(theme::text::LABEL))
                    .font_weight(theme::text::WEIGHT_MEDIUM)
                    .text_color(waters.lit)
                    .child("Album in Library"),
            )
            .child(icon("chevronRight", 11., waters.lit))
    });

    let focal_detail = if album.is_empty() {
        focal_clock
    } else {
        format!("{focal_clock} · {album}")
    };

    let artist_subj = focal
        .play
        .track
        .artist
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|name| HistorySubjectRef::Artist {
            key: Some(name.to_owned()),
            name: name.to_owned(),
            artist_id: None,
        });

    div()
        .w(px(width))
        .flex()
        .flex_col()
        .gap(px(theme::space::LG))
        .child(artwork)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::XXS))
                .child(
                    div()
                        .id("context-headline")
                        .font_family(DISPLAY_FONT)
                        .text_size(px(24.))
                        .line_height(px(29.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme::ink())
                        .when(run_len > 1, |el| {
                            el.when_some(artist_subj.clone(), |el, subj| {
                                el.cursor_pointer()
                                    .hover(theme::hovered)
                                    .on_click(cx.listener(move |page, _, _, cx| {
                                        page.open_subject(subj.clone(), cx);
                                    }))
                            })
                        })
                        .child(headline),
                )
                .child(
                    div()
                        .id("context-subline")
                        .text_size(px(theme::text::BODY))
                        .font_features(crate::bar::tabular())
                        .text_color(theme::dim())
                        .when(run_len <= 1, |el| {
                            el.when_some(artist_subj, |el, subj| {
                                el.cursor_pointer()
                                    .hover(theme::hovered)
                                    .on_click(cx.listener(move |page, _, _, cx| {
                                        page.open_subject(subj.clone(), cx);
                                    }))
                            })
                        })
                        .child(subline),
                ),
        )
        .child(
            div()
                .id("context-focal-card")
                .pt(px(theme::space::MD))
                .border_t_1()
                .border_color(theme::line())
                .cursor_pointer()
                .hover(theme::hovered)
                .on_click(cx.listener(|page, _, _, cx| page.center_context_focal(cx)))
                .flex()
                .flex_col()
                .gap(px(theme::space::XXS))
                .when(run_len > 1, |col| {
                    col.child(
                        div()
                            .text_size(px(theme::text::ROW_TITLE))
                            .font_weight(theme::text::WEIGHT_SEMIBOLD)
                            .text_color(theme::ink())
                            .child(title),
                    )
                })
                .child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .font_features(crate::bar::tabular())
                        .text_color(theme::dim())
                        .child(focal_detail),
                )
                .children(album_link),
        )
        .child(replay_row)
}

fn render_timeline_col(
    read: &ContextRead,
    focal_idx: usize,
    run: &std::ops::Range<usize>,
    waters: &Waters,
    width: f32,
    cx: &mut Context<HistoryPage>,
) -> Div {
    let show_album = width >= 540.;
    let focal_bg = Rgba {
        a: if theme::dark() { 0.16 } else { 0.11 },
        ..waters.lit
    };
    let spine = theme::line();

    let earlier_edge: AnyElement = if read.older.is_some() {
        pager_button(
            "context-load-earlier",
            if read.loading_older {
                "Loading earlier plays…"
            } else {
                "Earlier plays"
            },
            "up",
            !read.loading_older,
            cx.listener(|page, _, _, cx| page.load_context_more(true, cx)),
        )
    } else {
        edge_label("First play")
    };

    let later_edge: AnyElement = if read.newer.is_some() {
        pager_button(
            "context-load-later",
            if read.loading_newer {
                "Loading later plays…"
            } else {
                "Later plays"
            },
            "chevron",
            !read.loading_newer,
            cx.listener(|page, _, _, cx| page.load_context_more(false, cx)),
        )
    } else {
        edge_label("Latest play")
    };

    let mut rows = div().flex().flex_col();
    let mut prev_date: Option<&str> = None;
    let mut prev_ms: Option<i64> = None;

    for (idx, hp) in read.plays.iter().enumerate() {
        let cur_date = hp.play.local_date.as_deref();
        let date_changed = cur_date != prev_date;
        if date_changed && let Some(iso) = cur_date {
            let label = parse_ymd(iso)
                .map(|(y, m, d)| format_full_date(y, m, d))
                .unwrap_or_else(|| iso.to_owned());
            rows = rows.child(
                div()
                    .pt(px(if idx == 0 {
                        theme::space::SM
                    } else {
                        theme::space::XL
                    }))
                    .pb(px(theme::space::MD))
                    .border_b_1()
                    .border_color(theme::line())
                    .font_family(DISPLAY_FONT)
                    .text_size(px(19.))
                    .font_weight(theme::text::WEIGHT_SEMIBOLD)
                    .text_color(theme::ink())
                    .child(label),
            );
        } else if idx > 0 {
            let gap_label = gap_caption(prev_ms, hp.play.played_at_ms, hp.session_start);
            if let Some(caption) = gap_label {
                rows = rows.child(
                    div()
                        .pl(px(74.))
                        .py(px(theme::space::SM))
                        .text_size(px(11.5))
                        .font_features(crate::bar::tabular())
                        .text_color(theme::faint())
                        .child(caption),
                );
            }
        }
        prev_date = cur_date;
        prev_ms = hp.play.played_at_ms;

        let is_focal = idx == focal_idx;
        let in_run = run.contains(&idx);
        let (clock, _) = format_clock_from_play(&hp.play);
        let title = hp
            .play
            .track
            .title
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Untitled track".to_owned());
        let artist = hp
            .play
            .track
            .artist
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_default();
        let album = hp.play.track.album.clone().unwrap_or_default();
        let play_id = hp.play.play_id;
        let track_id = hp.play.track.track_id;

        let dot_size = if is_focal { 9. } else { 6. };
        let dot_color = if is_focal {
            waters.lit
        } else if in_run {
            Rgba {
                a: 0.72,
                ..waters.lit
            }
        } else {
            theme::faint()
        };

        let trailing: AnyElement = match track_id {
            Some(tid) => div()
                .id(("context-play-track", idx))
                .size(px(28.))
                .rounded(px(theme::radius::SM))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(theme::hovered_on_fill)
                .active(theme::pressed)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    cx.emit(HistoryEvent::PlayTracks(vec![tid]));
                }))
                .child(icon("play", 11., waters.lit))
                .into_any_element(),
            None => div()
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .child(icon(
                    "disc",
                    12.,
                    Rgba {
                        a: 0.4,
                        ..theme::faint()
                    },
                ))
                .into_any_element(),
        };

        let row = div()
            .id(("context-entry", idx))
            .debug_selector(move || {
                if is_focal {
                    "context-focal-row".into()
                } else {
                    format!("context-entry-{idx}")
                }
            })
            .min_h(px(46.))
            .px(px(theme::space::SM))
            .mx(px(-theme::space::SM))
            .py(px(theme::space::SM))
            .rounded(px(theme::radius::SM))
            .when(is_focal, |r| {
                r.bg(focal_bg).border_l_2().border_color(waters.lit)
            })
            .when(!is_focal, |r| r.hover(theme::hovered))
            .cursor_pointer()
            .on_click(cx.listener(move |page, _, _, cx| {
                page.focus_context_play(play_id, cx);
            }))
            .flex()
            .items_center()
            .gap(px(theme::space::MD))
            .child(
                div()
                    .w(px(66.))
                    .flex_none()
                    .text_size(px(theme::text::LABEL))
                    .font_weight(if is_focal {
                        theme::text::WEIGHT_SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .font_features(crate::bar::tabular())
                    .text_color(if is_focal { waters.lit } else { theme::dim() })
                    .child(clock),
            )
            .child(
                div()
                    .w(px(14.))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .child(div().w(px(1.)).h(px(10.)).bg(spine))
                    .child(
                        div()
                            .size(px(dot_size))
                            .rounded(px(dot_size / 2.))
                            .bg(dot_color),
                    )
                    .child(div().w(px(1.)).h(px(10.)).bg(spine)),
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
                            .text_size(px(theme::text::CONTROL))
                            .font_weight(if is_focal {
                                FontWeight::BOLD
                            } else {
                                theme::text::WEIGHT_SEMIBOLD
                            })
                            .text_color(theme::ink())
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title),
                    )
                    .when(!artist.is_empty(), |col| {
                        col.child(
                            div()
                                .text_size(px(theme::text::LABEL))
                                .text_color(theme::dim())
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(artist),
                        )
                    }),
            )
            .when(show_album && !album.is_empty(), |r| {
                r.child(
                    div()
                        .max_w(px(180.))
                        .text_size(px(theme::text::LABEL))
                        .text_color(theme::faint())
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(album),
                )
            })
            .child(trailing);

        rows = rows.child(row);
    }

    div()
        .w(px(width))
        .flex()
        .flex_col()
        .gap(px(theme::space::SM))
        .child(earlier_edge)
        .child(rows)
        .child(later_edge)
}

fn gap_caption(prev_ms: Option<i64>, curr_ms: Option<i64>, session_start: bool) -> Option<String> {
    if let (Some(a), Some(b)) = (prev_ms, curr_ms) {
        let diff_min = (b - a) / 60_000;
        if diff_min >= 60 {
            let hours = diff_min / 60;
            return Some(format!("{hours}h later"));
        }
    }
    session_start.then(|| "New session".to_owned())
}

fn pager_button(
    id: &'static str,
    label: &'static str,
    ic_name: &'static str,
    enabled: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .h(px(theme::control::REGULAR))
        .px(px(theme::space::LG))
        .rounded(px(theme::radius::SM))
        .bg(theme::fill())
        .when(enabled, |el| {
            el.cursor_pointer()
                .hover(theme::hovered_on_fill)
                .active(theme::pressed)
                .on_click(on_click)
        })
        .when(!enabled, |el| el.opacity(0.6))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(theme::space::SM))
        .child(icon(ic_name, 12., theme::dim()))
        .child(
            div()
                .text_size(px(theme::text::LABEL))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .text_color(theme::ink())
                .child(label),
        )
        .into_any_element()
}

fn edge_label(label: &'static str) -> AnyElement {
    div()
        .py(px(theme::space::SM))
        .text_center()
        .text_size(px(11.5))
        .text_color(theme::faint())
        .child(label)
        .into_any_element()
}
