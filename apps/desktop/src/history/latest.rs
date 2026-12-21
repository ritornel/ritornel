//! All-time `Latest plays` rail for the History tab ("History tab and Lean
//! back" in docs/internals/desktop.md).
//!
//! Shares session filing date and time-range formatting with [`super::feed`]
//! so overnight sessions open the same Day the scroll files them under.

use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use ritornel_contract::{HistorySession, HistorySessionPlay, HistorySessions, Id, PlayId};
use ritornel_ui::InteractiveExt as _;

use super::feed::{play_calendar_date, session_filed_date, session_time_range};
use super::flow::{CalendarDate, format_local_time};
use super::views::{placeholder_row, play_song_music, small_pic};
use super::{ChosenMusic, HistoryPage, HistoryWhat, HistoryWhen, THUMB_PX};
use crate::covers::ImageCache;
use crate::library_header::DISPLAY_FONT;
use crate::theme;
use crate::words::plural;

/// Thumbnail size for rows inside the All-time `Latest plays` rail.
const LATEST_THUMB_SIZE: f32 = 28.;

fn latest_session_meta(
    session: &HistorySession,
    scoped: bool,
    hour12: bool,
) -> (Option<CalendarDate>, String) {
    let header_date = session_filed_date(session, None, None, scoped);
    let mut range = session_time_range(session, None, hour12, false).unwrap_or_default();
    if let Some(total) = session.play_count {
        let count = plural(total, "play");
        if range.is_empty() {
            range = count;
        } else {
            range.push_str(" · ");
            range.push_str(&count);
        }
    }
    (header_date, range)
}

fn latest_heading(latest_date: Option<CalendarDate>, cx: &Context<HistoryPage>) -> Div {
    let month_link = latest_date.map(|d| {
        let year = d.year;
        let month = d.month;
        let label = format!("{} {year}", month.full_name());
        div()
            .id("history-latest-month")
            .debug_selector(|| "history-latest-month".into())
            .keyboard_button(format!("Open {label}"), theme::focus_ring())
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::acc())
            .cursor_pointer()
            .hover(theme::hovered_ink)
            .active(theme::pressed)
            .on_click(cx.listener(move |page, _, _, cx| {
                page.choose_when(HistoryWhen::Month(year, month), cx);
            }))
            .child(label)
    });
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
                .child(theme::text::PANEL_TITLE.tracked("Latest plays", theme::ink())),
        )
        .children(month_link)
}

pub(super) fn render_latest_plays(
    page: &mut HistoryPage,
    budget_h: f32,
    cx: &Context<HistoryPage>,
) -> Option<Div> {
    if let Some(data) = page.latest_for_current() {
        if data.sessions.is_empty() {
            return None;
        }
        return Some(render_latest_sessions(
            &data,
            page.what != HistoryWhat::All,
            page.hour12,
            budget_h,
            &mut page.thumbs,
            cx,
        ));
    }
    if !page.has_active_stream_problem()
        && let Some(problem) = page.latest_problem()
    {
        return Some(
            div()
                .debug_selector(|| "history-latest-error".into())
                .flex()
                .flex_col()
                .child(latest_heading(None, cx))
                .child(div().mt(px(8.)).child(problem.notice(
                    "Could not load latest plays.",
                    cx.listener(|page, _, _, cx| page.retry_latest(cx)),
                ))),
        );
    }
    if page.latest_loading() {
        let rows: Vec<Div> = (0..4)
            .map(|idx| {
                let w = if idx % 2 == 0 { 130. } else { 104. };
                placeholder_row(Some(false), w, 76., 32.)
            })
            .collect();
        return Some(
            div()
                .debug_selector(|| "history-placeholder-latest".into())
                .flex()
                .flex_col()
                .child(latest_heading(None, cx))
                .children(rows),
        );
    }
    None
}

enum LatestRow {
    Midnight(CalendarDate),
    Play {
        play_idx: usize,
        date: Option<CalendarDate>,
    },
    Gap {
        omitted: Option<u64>,
        anchor_play_id: PlayId,
        anchor_date: Option<CalendarDate>,
    },
}

impl LatestRow {
    fn height(&self) -> f32 {
        match self {
            Self::Midnight(_) => 24.,
            Self::Play { .. } => 46.,
            Self::Gap { .. } => 30.,
        }
    }
}

fn build_latest_session_rows(
    session: &HistorySession,
    header_date: Option<CalendarDate>,
) -> Vec<LatestRow> {
    let mut rows = Vec::new();
    let plays = &session.plays;
    let (Some(first_play), Some(last_play)) = (plays.first(), plays.last()) else {
        return rows;
    };
    if session.omitted_after != Some(0) {
        let anchor = plays
            .iter()
            .rev()
            .find(|p| p.matched == Some(true))
            .unwrap_or(last_play);
        rows.push(LatestRow::Gap {
            omitted: session.omitted_after,
            anchor_play_id: anchor.play.play.play_id,
            anchor_date: play_calendar_date(anchor).or(header_date),
        });
    }
    let mut cur_date = header_date;
    for (i, play) in plays.iter().enumerate().rev() {
        let d = play_calendar_date(play);
        if let Some(day) = d
            && cur_date.is_some_and(|prev| prev != day)
        {
            rows.push(LatestRow::Midnight(day));
        }
        if d.is_some() {
            cur_date = d;
        }
        rows.push(LatestRow::Play {
            play_idx: i,
            date: d.or(header_date),
        });
        if i > 0
            && let Some(gap) = play.omitted_before.filter(|&n| n > 0)
        {
            let prev = plays.get(i - 1);
            let anchor = if play.matched != Some(false) {
                play
            } else if let Some(p) = prev.filter(|p| p.matched != Some(false)) {
                p
            } else {
                play
            };
            rows.push(LatestRow::Gap {
                omitted: Some(gap),
                anchor_play_id: anchor.play.play.play_id,
                anchor_date: play_calendar_date(anchor).or(header_date),
            });
        }
    }
    if session.omitted_before != Some(0) {
        let anchor = plays
            .iter()
            .find(|p| p.matched == Some(true))
            .unwrap_or(first_play);
        rows.push(LatestRow::Gap {
            omitted: session.omitted_before,
            anchor_play_id: anchor.play.play.play_id,
            anchor_date: play_calendar_date(anchor).or(header_date),
        });
    }
    rows
}

fn latest_session_date_label(header_date: Option<CalendarDate>) -> String {
    header_date
        .map(|d| d.short_day_date())
        .unwrap_or_else(|| "Undated".to_owned())
}

fn render_latest_sessions(
    data: &HistorySessions,
    scoped: bool,
    hour12: bool,
    budget_h: f32,
    thumbs: &mut ImageCache,
    cx: &Context<HistoryPage>,
) -> Div {
    let newest_date = data
        .sessions
        .iter()
        .rev()
        .find_map(|s| session_filed_date(s, None, None, scoped));
    let mut col = div()
        .debug_selector(|| "history-latest-plays".into())
        .flex()
        .flex_col()
        .child(latest_heading(newest_date, cx));

    let mut used_h = 34.;
    let mut row_uid = 0usize;

    for (s_idx, session) in data.sessions.iter().rev().enumerate() {
        let (header_date, meta) = latest_session_meta(session, scoped, hour12);
        let rows = build_latest_session_rows(session, header_date);
        let Some(first_row) = rows.first() else {
            continue;
        };
        let header_h = if s_idx == 0 { 38. } else { 42. };
        let first_needed = header_h + first_row.height();
        if s_idx > 0 && used_h + first_needed > budget_h {
            break;
        }
        used_h += header_h;

        let date_label = latest_session_date_label(header_date);
        let date_el: AnyElement = if let Some(date) = header_date {
            let sel = format!("history-latest-session-{s_idx}");
            div()
                .id(("history-latest-session", s_idx))
                .debug_selector(move || sel.clone())
                .keyboard_button(format!("Open {}", date.long_label()), theme::focus_ring())
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(13.))
                .text_color(theme::ink())
                .cursor_pointer()
                .hover(|s| s.underline())
                .on_click(cx.listener(move |page, _, _, cx| {
                    page.choose_when(HistoryWhen::Day(date), cx);
                }))
                .child(date_label)
                .into_any_element()
        } else {
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(13.))
                .text_color(theme::ink())
                .child(date_label)
                .into_any_element()
        };

        let mut sec = div()
            .flex()
            .flex_col()
            .pt(px(if s_idx == 0 { 10. } else { 14. }))
            .child(
                div()
                    .pb(px(6.))
                    .flex()
                    .items_baseline()
                    .justify_between()
                    .gap(px(8.))
                    .child(date_el)
                    .when(!meta.is_empty(), |hdr| {
                        hdr.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.5))
                                .font_features(crate::bar::tabular())
                                .text_color(theme::faint())
                                .child(meta),
                        )
                    }),
            );

        let mut emitted = 0usize;
        for (idx, row) in rows.iter().enumerate() {
            let row_h = row.height();
            // Never emit a trailing midnight divider without the play row beneath it.
            let step_h = if matches!(row, LatestRow::Midnight(_)) {
                row_h + rows.get(idx + 1).map_or(0., LatestRow::height)
            } else {
                row_h
            };
            if (s_idx > 0 || emitted > 0) && used_h + step_h > budget_h {
                break;
            }
            match row {
                LatestRow::Midnight(day) => {
                    used_h += row_h;
                    sec = sec.child(
                        div()
                            .h(px(24.))
                            .pt(px(6.))
                            .text_size(px(10.5))
                            .text_color(theme::faint())
                            .child(day.short_day_date().to_uppercase()),
                    );
                }
                LatestRow::Gap {
                    omitted,
                    anchor_play_id,
                    anchor_date,
                } => {
                    used_h += row_h;
                    let label = omitted
                        .map(|n| plural(n, "more play"))
                        .unwrap_or_else(|| "More plays".to_owned());
                    let uid = row_uid;
                    row_uid += 1;
                    let mut gap_row = div()
                        .id(("history-latest-gap", uid))
                        .debug_selector(move || format!("history-latest-gap-{uid}"))
                        .h(px(30.))
                        .pl(px(54.))
                        .border_b_1()
                        .border_color(theme::line())
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .text_color(theme::faint())
                        .child(label.clone());
                    if let Some(date) = *anchor_date {
                        let play_id = *anchor_play_id;
                        let session_key = session
                            .session_start_play_id
                            .or_else(|| session.plays.first().map(|p| p.play.play.play_id));
                        let play_ms = session
                            .plays
                            .iter()
                            .find(|p| p.play.play.play_id == play_id)
                            .and_then(|p| p.play.play.played_at_ms);
                        gap_row = gap_row
                            .keyboard_button(label, theme::focus_ring())
                            .cursor_pointer()
                            .hover(|s| s.text_color(theme::ink()))
                            .active(theme::pressed)
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.open_day_at_play(date, play_id, session_key, play_ms, cx);
                            }));
                    }
                    sec = sec.child(gap_row);
                    emitted += 1;
                }
                LatestRow::Play { play_idx, date } => {
                    let Some(entry) = session.plays.get(*play_idx) else {
                        continue;
                    };
                    let session_key = session
                        .session_start_play_id
                        .or_else(|| session.plays.first().map(|p| p.play.play.play_id));
                    used_h += row_h;
                    let uid = row_uid;
                    row_uid += 1;
                    sec = sec.child(render_latest_play_row(
                        entry,
                        (session_key, *date),
                        scoped,
                        hour12,
                        uid,
                        thumbs,
                        cx,
                    ));
                    emitted += 1;
                }
            }
        }
        col = col.child(sec);
    }

    col
}

fn render_latest_play_row(
    entry: &HistorySessionPlay,
    (session_key, date): (Option<PlayId>, Option<CalendarDate>),
    scoped: bool,
    hour12: bool,
    uid: usize,
    thumbs: &mut ImageCache,
    cx: &Context<HistoryPage>,
) -> Div {
    let play = &entry.play.play;
    let track = &play.track;
    let play_id = play.play_id;
    let is_context = scoped && entry.matched == Some(false);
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
        LATEST_THUMB_SIZE,
        THUMB_PX,
    );
    let play_ms = play.played_at_ms;
    let time_el: AnyElement = if !is_context && let Some(day) = date {
        let sel = format!("history-latest-time-{play_id}");
        div()
            .id(("history-latest-time", uid))
            .debug_selector(move || sel.clone())
            .keyboard_button(format!("Open {time_str}"), theme::focus_ring())
            .flex_none()
            .w(px(50.))
            .text_size(px(11.5))
            .font_features(crate::bar::tabular())
            .whitespace_nowrap()
            .text_color(theme::faint())
            .cursor_pointer()
            .hover(|s| s.text_color(theme::ink()).underline())
            .on_click(cx.listener(move |page, _, _, cx| {
                page.open_day_at_play(day, play_id, session_key, play_ms, cx);
            }))
            .child(time_str)
            .into_any_element()
    } else {
        let sel = format!("history-latest-time-{play_id}");
        div()
            .debug_selector(move || sel.clone())
            .flex_none()
            .w(px(50.))
            .text_size(px(11.5))
            .font_features(crate::bar::tabular())
            .whitespace_nowrap()
            .text_color(theme::faint())
            .child(time_str)
            .into_any_element()
    };

    let title_el: AnyElement = if let Some(music) = play_song_music(track, &title, &artist, &album)
    {
        div()
            .id(("history-latest-song", uid))
            .keyboard_button(title.clone(), theme::focus_ring())
            .min_w_0()
            .truncate()
            .font_weight(FontWeight::MEDIUM)
            .text_size(px(13.))
            .line_height(px(17.))
            .text_color(theme::ink())
            .cursor_pointer()
            .hover(|s| s.underline())
            .on_click(cx.listener(move |page, _, _, cx| {
                page.choose_what(HistoryWhat::Subject(Arc::clone(&music)), false, cx);
            }))
            .child(title)
            .into_any_element()
    } else {
        div()
            .min_w_0()
            .truncate()
            .font_weight(FontWeight::MEDIUM)
            .text_size(px(13.))
            .line_height(px(17.))
            .text_color(theme::ink())
            .child(title)
            .into_any_element()
    };

    let artist_el: Option<AnyElement> = (!artist.is_empty()).then(|| {
        if let Some(artist_sub) = track.artist_subject.clone() {
            let music = Arc::new(ChosenMusic::new(artist_sub, artist.clone(), None, None));
            div()
                .id(("history-latest-artist", uid))
                .keyboard_button(artist.clone(), theme::focus_ring())
                .min_w_0()
                .truncate()
                .text_size(px(12.))
                .line_height(px(15.))
                .text_color(theme::dim())
                .cursor_pointer()
                .hover(|s| s.underline())
                .on_click(cx.listener(move |page, _, _, cx| {
                    page.choose_what(HistoryWhat::Subject(Arc::clone(&music)), false, cx);
                }))
                .child(artist)
                .into_any_element()
        } else {
            div()
                .min_w_0()
                .truncate()
                .text_size(px(12.))
                .line_height(px(15.))
                .text_color(theme::dim())
                .child(artist)
                .into_any_element()
        }
    });

    let sel = format!("history-latest-play-{play_id}");
    div()
        .debug_selector(move || sel.clone())
        .w_full()
        .h(px(46.))
        .border_b_1()
        .border_color(theme::line())
        .when(is_context, |r| r.opacity(0.5))
        .flex()
        .items_center()
        .gap(px(8.))
        .child(time_el)
        .child(thumb)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(title_el)
                .children(artist_el),
        )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use ritornel_contract::{Id, PlayId};

    use super::*;

    fn mk_play(id: u8, date: &str, h: u32, m: u32, matched: Option<bool>) -> HistorySessionPlay {
        let d = CalendarDate::parse_ymd(date).unwrap();
        let base = d.noon_utc_ms().unwrap() - 12 * 3_600_000;
        let ms = base + i64::from(h) * 3_600_000 + i64::from(m) * 60_000;
        let play_id: PlayId = Id::from_bytes([id; 16]).into();
        HistorySessionPlay {
            play: ritornel_contract::HistoryPlay {
                play: ritornel_contract::Play {
                    play_id,
                    played_at_ms: Some(ms),
                    local_date: Some(date.to_owned()),
                    local_hour: Some(h),
                    zone_name: Some("UTC".into()),
                    utc_offset_minutes: Some(0),
                    clock_basis: "server_wall".into(),
                    track: ritornel_contract::PlayedTrack {
                        track_id: None,
                        recording_id: None,
                        title: Some(format!("Song {id}")),
                        artist: None,
                        album: None,
                        song_subject: None,
                        artist_subject: None,
                        album_subject: None,
                        image_id: None,
                        dominant_color: None,
                    },
                    played_ms: Some(180_000),
                    duration_ms: Some(180_000),
                    outcome: ritornel_contract::PlayOutcome::Listened,
                    counts: true,
                    excluded: false,
                    captures: Vec::new(),
                },
                session_start: id == 1,
                session_start_play_id: Some(Id::from_bytes([1; 16]).into()),
                first_song_play: false,
                first_artist_play: false,
            },
            position: None,
            omitted_before: None,
            matched,
        }
    }

    #[test]
    fn latest_session_meta_uses_feed_filing_date_for_overnight_sessions() {
        let dec31 = CalendarDate::parse_ymd("2024-12-31").unwrap();
        let jan01 = CalendarDate::parse_ymd("2025-01-01").unwrap();

        // Unscoped overnight session (Dec 31 23:50 -> Jan 1 00:10): filed under Dec 31, not Jan 1.
        let unscoped = HistorySession {
            session_start_play_id: Some(Id::from_bytes([1; 16]).into()),
            play_count: Some(2),
            matched_count: None,
            started_at_ms: mk_play(1, "2024-12-31", 23, 50, None)
                .play
                .play
                .played_at_ms,
            started_date: Some("2024-12-31".into()),
            started_utc_offset_minutes: Some(0),
            ended_at_ms: mk_play(2, "2025-01-01", 0, 10, None).play.play.played_at_ms,
            omitted_before: Some(0),
            omitted_after: Some(0),
            plays: vec![
                mk_play(1, "2024-12-31", 23, 50, None),
                mk_play(2, "2025-01-01", 0, 10, None),
            ],
        };
        assert_eq!(latest_session_meta(&unscoped, false, true).0, Some(dec31));

        // Scoped overnight session with first match on Dec 31 and second match on Jan 1 -> Dec 31.
        let scoped_dec31 = HistorySession {
            plays: vec![
                mk_play(1, "2024-12-31", 23, 50, Some(true)),
                mk_play(2, "2025-01-01", 0, 10, Some(true)),
            ],
            ..unscoped.clone()
        };
        assert_eq!(
            latest_session_meta(&scoped_dec31, true, true).0,
            Some(dec31)
        );

        // Scoped overnight session whose context starts Dec 31 but first match is Jan 1 -> Jan 1.
        let scoped_jan01 = HistorySession {
            plays: vec![
                mk_play(1, "2024-12-31", 23, 50, Some(false)),
                mk_play(2, "2025-01-01", 0, 10, Some(true)),
            ],
            ..unscoped
        };
        assert_eq!(
            latest_session_meta(&scoped_jan01, true, true).0,
            Some(jan01)
        );
    }

    #[test]
    fn latest_gap_anchors_on_matched_play_over_context_play() {
        let may10 = CalendarDate::parse_ymd("2024-05-10").unwrap();
        let p_ctx_before = mk_play(1, "2024-05-10", 10, 0, Some(false));
        let p_match_1 = mk_play(2, "2024-05-10", 10, 5, Some(true));
        let mut p_ctx_mid = mk_play(3, "2024-05-10", 10, 20, Some(false));
        p_ctx_mid.omitted_before = Some(4);
        let p_match_2 = mk_play(4, "2024-05-10", 10, 25, Some(true));
        let p_ctx_after = mk_play(5, "2024-05-10", 10, 30, Some(false));
        let id = |b: u8| -> PlayId { Id::from_bytes([b; 16]).into() };

        let ses = HistorySession {
            session_start_play_id: Some(id(1)),
            play_count: Some(20),
            matched_count: Some(2),
            started_at_ms: p_ctx_before.play.play.played_at_ms,
            started_date: Some("2024-05-10".into()),
            started_utc_offset_minutes: Some(0),
            ended_at_ms: p_ctx_after.play.play.played_at_ms,
            omitted_before: Some(3),
            omitted_after: Some(6),
            plays: vec![p_ctx_before, p_match_1, p_ctx_mid, p_match_2, p_ctx_after],
        };

        let rows = build_latest_session_rows(&ses, Some(may10));
        let gap_anchors: Vec<(Option<u64>, PlayId)> = rows
            .into_iter()
            .filter_map(|r| match r {
                LatestRow::Gap {
                    omitted,
                    anchor_play_id,
                    ..
                } => Some((omitted, anchor_play_id)),
                _ => None,
            })
            .collect();
        // Order is newest-first: trailing gap anchors on p_match_2 (4, not context 5);
        // middle gap before context play 3 anchors on prev matched play 2 (not context 3);
        // leading gap anchors on p_match_1 (2, not context 1).
        assert_eq!(
            gap_anchors,
            vec![(Some(6), id(4)), (Some(4), id(2)), (Some(3), id(2))],
            "Latest plays gaps must anchor on matched plays rather than neighbouring context plays"
        );
    }

    #[test]
    fn latest_undated_session_has_none_header_date() {
        let mut play = mk_play(1, "2024-05-10", 10, 0, None);
        play.play.play.played_at_ms = None;
        play.play.play.local_date = None;
        let ses = HistorySession {
            session_start_play_id: Some(Id::from_bytes([1; 16]).into()),
            play_count: Some(1),
            matched_count: None,
            started_at_ms: None,
            started_date: None,
            started_utc_offset_minutes: None,
            ended_at_ms: None,
            omitted_before: Some(0),
            omitted_after: Some(0),
            plays: vec![play],
        };
        let (date, meta) = latest_session_meta(&ses, false, true);
        assert_eq!(date, None);
        assert_eq!(latest_session_date_label(date), "Undated");
        assert_eq!(meta, "1 play");
    }
}
