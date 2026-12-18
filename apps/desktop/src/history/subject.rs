//! Artist, Album, and Song history views with subject-preserving period navigation.

use std::collections::{BTreeMap, HashMap, HashSet};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, Rgba,
    SharedString, StatefulInteractiveElement, Styled, div, linear_color_stop, linear_gradient, px,
};
use ritornel_contract::{
    AlbumTile, HeardAlbum, HeardSong, HistoryPlay, HistorySpan, Id, PlayCursor, ReleaseGroupId,
    SongAlbum, SpanSeries,
};

use super::flow::{RIVER_HUE, Waters, mix_rgba};
use super::periods::{render_period_albums, render_songs_list};
use super::route::{
    HistoryPeriod, HistorySubjectRef, SongAlbumFilter, days_in_month, format_clock_from_play,
    format_short_date, full_month, parse_ymd, short_month,
};
use super::views::{
    lined_row, loading_notice, pinned_back_bar, play_count_column, row_inner, section_heading,
    split_columns, thumb, trailing_chevron, two_columns,
};
use super::{HistoryEvent, HistoryPage};
use crate::icons::icon;
use crate::library_header::DISPLAY_FONT;
use crate::theme;
use crate::words::{plural, thousands};

/// Pinned top navigation bar height for Artist, Album, and Song history screens.
pub(super) const SUBJECT_BAR_H: f32 = 54.;

/// Loaded data for one Artist, Album, or Song history screen at a given period.
pub(super) struct SubjectRead {
    pub subject: HistorySubjectRef,
    pub period: HistoryPeriod,
    pub span: Option<HistorySpan>,
    pub albums: Vec<HeardAlbum>,
    pub albums_total: u64,
    pub songs: Vec<HeardSong>,
    pub songs_total: u64,
    /// Album sources for a Song subject ("Heard on"), populated from `history.songs`.
    pub song_albums: Vec<SongAlbum>,
    pub plays: Vec<HistoryPlay>,
    pub plays_older: Option<PlayCursor>,
    pub plays_newer: Option<PlayCursor>,
    pub loading_more_plays: bool,
    pub expanded_days: HashSet<String>,
    pub art: Option<Id>,
    pub library_album_tile: Option<AlbumTile>,
    pub focal_artist_ref: Option<HistorySubjectRef>,
    pub album_tiles: HashMap<ReleaseGroupId, AlbumTile>,
    pub loading: bool,
    pub failed: bool,
}

impl SubjectRead {
    pub(super) fn loading(subject: HistorySubjectRef, period: HistoryPeriod) -> Self {
        Self {
            subject,
            period,
            span: None,
            albums: Vec::new(),
            albums_total: 0,
            songs: Vec::new(),
            songs_total: 0,
            song_albums: Vec::new(),
            plays: Vec::new(),
            plays_older: None,
            plays_newer: None,
            loading_more_plays: false,
            expanded_days: HashSet::new(),
            art: None,
            library_album_tile: None,
            focal_artist_ref: None,
            album_tiles: HashMap::new(),
            loading: true,
            failed: false,
        }
    }

    pub(super) fn has_more_plays(&self) -> bool {
        if self.period.is_lifetime() {
            self.plays_older.is_some()
        } else {
            self.plays_newer.is_some()
        }
    }
}

/// Pinned top bar for Subject history: `< All music in <period>` on left,
/// `Full <subject> history` + `Jump to date` on right.
pub(super) fn render_subject_header(
    subject: &HistorySubjectRef,
    period: HistoryPeriod,
    waters: &Waters,
    (width, gutter): (f32, f32),
    jump_open: bool,
    cx: &mut Context<HistoryPage>,
) -> gpui::Stateful<Div> {
    let back_label = if period.is_lifetime() {
        "History".to_owned()
    } else {
        format!("All music in {}", period.short_label())
    };
    let full_btn = (!period.is_lifetime()).then(|| {
        let label = subject.full_history_label();
        div()
            .id("subject-full-history")
            .debug_selector(|| "subject-full-history".into())
            .flex_none()
            .h(px(theme::control::POP_UP))
            .px(px(theme::space::LG))
            .rounded(px(theme::radius::MD))
            .bg(theme::fill())
            .hover(theme::hovered_on_fill)
            .active(theme::pressed)
            .cursor_pointer()
            .flex()
            .items_center()
            .on_click(cx.listener(|page, _, _, cx| page.widen_subject_to_lifetime(cx)))
            .child(
                div()
                    .text_size(px(theme::text::CONTROL))
                    .font_weight(theme::text::WEIGHT_MEDIUM)
                    .text_color(theme::ink())
                    .whitespace_nowrap()
                    .child(label),
            )
            .into_any_element()
    });
    pinned_back_bar(
        (
            "history-subject-header",
            "subject-all-music",
            "subject-date-jump",
        ),
        back_label,
        cx.listener(|page, _, _, cx| page.clear_subject(cx)),
        full_btn,
        waters,
        (SUBJECT_BAR_H, width, gutter, jump_open),
        cx,
    )
}

/// Renders the Artist, Album, or Song history body.
pub(super) fn render_subject(
    page: &mut HistoryPage,
    subject: &HistorySubjectRef,
    period: HistoryPeriod,
    waters: &Waters,
    (content, gutter): (f32, f32),
    cx: &mut Context<HistoryPage>,
) -> Div {
    let loading = page
        .subject_read
        .as_ref()
        .is_none_or(|r| r.loading || &r.subject != subject || r.period != period);
    if loading {
        return loading_notice(gutter, format!("Loading {}…", subject.title()));
    }

    let HistoryPage {
        subject_read: Some(read),
        thumbs,
        ..
    } = page
    else {
        return div();
    };

    if read.failed && read.span.is_none() && read.plays.is_empty() {
        return loading_notice(
            gutter,
            format!(
                "Couldn't load {}. Try again when connected.",
                subject.title()
            ),
        );
    }

    let (two, left_w, right_w) = split_columns(content, 0.58);
    let heading_size = if two { 23. } else { 20. };

    let identity = render_identity(read, thumbs, waters, two, cx);
    let chart = render_subject_chart(read, waters, content, cx);
    let heard_on = render_heard_on_chips(read, waters, cx);

    let body_block: Option<Div> = match &read.subject {
        HistorySubjectRef::Artist { .. } => render_artist_body(
            read,
            thumbs,
            waters,
            (two, left_w, right_w, heading_size),
            cx,
        ),
        HistorySubjectRef::Album { .. } => {
            render_album_body(read, waters, (two, left_w, right_w, heading_size), cx)
        }
        HistorySubjectRef::Song { .. } => {
            render_song_body(read, waters, (content, heading_size), cx)
        }
    };

    let bg = theme::bg();
    let hero_wash = linear_gradient(
        180.,
        linear_color_stop(
            Rgba {
                a: if theme::dark() { 0.72 } else { 0.55 },
                ..waters.wash_top
            },
            0.,
        ),
        linear_color_stop(bg, 1.),
    );

    let hero = div()
        .w_full()
        .px(px(gutter))
        .pt(px(theme::space::XL))
        .pb(px(theme::space::XXL))
        .bg(hero_wash)
        .flex()
        .flex_col()
        .gap(px(28.))
        .child(identity)
        .children(chart);

    div().w_full().flex().flex_col().child(hero).child(
        div()
            .px(px(gutter))
            .pt(px(theme::space::MD))
            .flex()
            .flex_col()
            .gap(px(28.))
            .children(heard_on)
            .children(body_block),
    )
}

fn render_identity(
    read: &SubjectRead,
    thumbs: &mut crate::covers::ImageCache,
    waters: &Waters,
    wide: bool,
    cx: &mut Context<HistoryPage>,
) -> Div {
    let is_artist = matches!(read.subject, HistorySubjectRef::Artist { .. });
    let placeholder = if is_artist { "person" } else { "disc" };
    let art_size = if wide { 82. } else { 64. };
    let radius = if is_artist {
        art_size / 2.
    } else {
        theme::radius::CARD_SM
    };
    let art = thumb(thumbs, read.art, art_size, radius, placeholder);

    let library_link: Option<AnyElement> = match &read.subject {
        HistorySubjectRef::Artist {
            artist_id: Some(id),
            name,
            ..
        } => {
            let lib_id = Id::from(*id);
            let name = SharedString::from(name.clone());
            Some(open_in_library_chip(
                "subject-open-library",
                waters.lit,
                cx.listener(move |_, _, _, cx| {
                    cx.emit(HistoryEvent::OpenArtist(lib_id, name.clone()));
                }),
            ))
        }
        HistorySubjectRef::Album { .. } => read.library_album_tile.clone().map(|tile| {
            open_in_library_chip(
                "subject-open-library",
                waters.lit,
                cx.listener(move |_, _, _, cx| {
                    cx.emit(HistoryEvent::OpenAlbum(tile.clone()));
                }),
            )
        }),
        _ => None,
    };

    let plays = read
        .span
        .as_ref()
        .map_or(read.plays.len() as u64, |s| s.plays);
    let days = read.span.as_ref().map_or(0, |s| s.days);
    let mut stats = vec![plural(plays, "play")];
    if days > 0 {
        stats.push(plural(days, "listening day"));
    }
    if read.period.is_lifetime()
        && let Some(first) = read
            .span
            .as_ref()
            .and_then(|s| s.first_played_date.as_deref())
            .and_then(format_month_year)
    {
        stats.push(format!("First heard {first}"));
    }
    let scope_pill = (!read.period.is_lifetime()).then(|| {
        div()
            .px(px(theme::space::MD))
            .py(px(theme::space::XXS))
            .rounded(px(theme::radius::SM))
            .bg(Rgba {
                a: if theme::dark() { 0.18 } else { 0.12 },
                ..waters.lit
            })
            .text_size(px(theme::text::LABEL))
            .font_weight(theme::text::WEIGHT_SEMIBOLD)
            .text_color(waters.lit)
            .child(read.period.short_label())
    });

    let artist_eyebrow = match &read.subject {
        HistorySubjectRef::Album { artist_name, .. }
        | HistorySubjectRef::Song { artist_name, .. }
            if !artist_name.is_empty() =>
        {
            let kind_prefix = match &read.subject {
                HistorySubjectRef::Album { .. } => "Album history ·",
                _ => "Track history ·",
            };
            read.focal_artist_ref
                .clone()
                .map(|subj| (kind_prefix, artist_name.clone(), subj))
        }
        _ => None,
    };

    div()
        .flex()
        .items_center()
        .gap(px(theme::space::XL))
        .child(art)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(theme::space::XXS))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(theme::space::SM))
                        .child(match artist_eyebrow {
                            Some((prefix, artist_name, artist_subj)) => div()
                                .flex()
                                .items_center()
                                .gap(px(theme::space::XXS))
                                .child(
                                    div()
                                        .text_size(px(theme::text::LABEL))
                                        .font_weight(theme::text::WEIGHT_MEDIUM)
                                        .text_color(theme::dim())
                                        .child(prefix),
                                )
                                .child(
                                    div()
                                        .id("subject-eyebrow-artist")
                                        .px(px(theme::space::XXS))
                                        .rounded(px(theme::radius::SM))
                                        .cursor_pointer()
                                        .hover(theme::hovered)
                                        .active(theme::pressed)
                                        .text_size(px(theme::text::LABEL))
                                        .font_weight(theme::text::WEIGHT_SEMIBOLD)
                                        .text_color(theme::ink())
                                        .on_click(cx.listener(move |page, _, _, cx| {
                                            page.open_subject(artist_subj.clone(), cx);
                                        }))
                                        .child(artist_name),
                                )
                                .into_any_element(),
                            None => div()
                                .text_size(px(theme::text::LABEL))
                                .font_weight(theme::text::WEIGHT_MEDIUM)
                                .text_color(theme::dim())
                                .child(read.subject.kind_eyebrow())
                                .into_any_element(),
                        })
                        .children(library_link),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(theme::space::MD))
                        .child(
                            div()
                                .font_family(DISPLAY_FONT)
                                .text_size(px(if wide { 42. } else { 32. }))
                                .line_height(px(if wide { 46. } else { 36. }))
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme::ink())
                                .child(read.subject.title().to_owned()),
                        )
                        .children(scope_pill),
                )
                .child(
                    div()
                        .text_size(px(theme::text::BODY))
                        .font_features(crate::bar::tabular())
                        .text_color(theme::dim())
                        .child(stats.join(" · ")),
                ),
        )
}

fn open_in_library_chip(
    id: &'static str,
    accent: Rgba,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .flex()
        .items_center()
        .gap(px(theme::space::XXS))
        .px(px(theme::space::SM))
        .py(px(1.))
        .rounded(px(theme::radius::SM))
        .cursor_pointer()
        .hover(theme::hovered)
        .active(theme::pressed)
        .on_click(on_click)
        .child(
            div()
                .text_size(px(theme::text::LABEL))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .text_color(accent)
                .child("Open in Library"),
        )
        .child(icon("chevronRight", 11., accent))
        .into_any_element()
}

/// Maximum named colored series shown in a stacked subject chart; remaining series aggregate
/// into a distinct neutral "Other" bucket so plays are never misattributed.
const MAX_NAMED_SERIES: usize = 5;

pub(super) fn split_stacked_layers(
    layers: &[ritornel_contract::SpanLayerPlays],
    total: u64,
    named_count: usize,
) -> (Vec<(usize, u64)>, u64) {
    let mut named: HashMap<usize, u64> = HashMap::new();
    let mut other: u64 = 0;
    for l in layers {
        let idx = l.series as usize;
        if idx < named_count {
            *named.entry(idx).or_insert(0) += l.plays;
        } else {
            other += l.plays;
        }
    }
    let named_sum: u64 = named.values().sum();
    let unaccounted = total.saturating_sub(named_sum + other);
    other += unaccounted;
    let mut segs: Vec<(usize, u64)> = named.into_iter().collect();
    segs.sort_by_key(|&(i, _)| i);
    (segs, other)
}

fn render_subject_chart(
    read: &SubjectRead,
    waters: &Waters,
    content: f32,
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    let span = read.span.as_ref()?;
    if span.buckets.is_empty() || matches!(read.period, HistoryPeriod::Day(..)) {
        return None;
    }
    let chart_h = 152.;
    let named_count = span.series.len().min(MAX_NAMED_SERIES);
    let palette = Waters::new(RIVER_HUE, named_count.max(1), theme::dark());
    let other_color = Rgba {
        a: if theme::dark() { 0.30 } else { 0.24 },
        ..theme::dim()
    };

    // Build chronological columns: months on short Lifetime spans (<=5 years), years on longer
    // Lifetime spans, 12 months on Year, N days on Month.
    struct Col {
        label: String,
        target: HistoryPeriod,
        total: u64,
        segments: Vec<(usize, u64)>,
        other: u64,
        show_tick: bool,
    }
    type BucketAccum = (u64, HashMap<usize, u64>, u64);
    type BucketTotals = (u64, Vec<(usize, u64)>, u64);
    let cols: Vec<Col> = match read.period {
        HistoryPeriod::Lifetime => {
            let mut by_ym: BTreeMap<(i32, u8), BucketAccum> = BTreeMap::new();
            let mut by_year: BTreeMap<i32, BucketAccum> = BTreeMap::new();
            for b in &span.buckets {
                let mut parts = b.period.split('-');
                let Some(y) = parts.next().and_then(|s| s.parse::<i32>().ok()) else {
                    continue;
                };
                let (segs, other) = split_stacked_layers(&b.layers, b.plays, named_count);
                let y_entry = by_year.entry(y).or_default();
                y_entry.0 += b.plays;
                for &(s, p) in &segs {
                    *y_entry.1.entry(s).or_insert(0) += p;
                }
                y_entry.2 += other;
                if let Some(m) = parts.next().and_then(|s| s.parse::<u8>().ok())
                    && (1..=12).contains(&m)
                {
                    let m_entry = by_ym.entry((y, m)).or_default();
                    m_entry.0 += b.plays;
                    for &(s, p) in &segs {
                        *m_entry.1.entry(s).or_insert(0) += p;
                    }
                    m_entry.2 += other;
                }
            }
            let (Some(&first_y), Some(&last_y)) =
                (by_year.keys().next(), by_year.keys().next_back())
            else {
                return None;
            };
            if last_y - first_y <= 4 && by_ym.len() > 1 {
                let (Some(&(fy, fm)), Some(&(ly, lm))) =
                    (by_ym.keys().next(), by_ym.keys().next_back())
                else {
                    return None;
                };
                let mut out = Vec::new();
                let (mut cy, mut cm) = (fy, fm);
                while (cy, cm) <= (ly, lm) {
                    let (total, seg_map, other) = by_ym.remove(&(cy, cm)).unwrap_or_default();
                    let mut segs: Vec<(usize, u64)> = seg_map.into_iter().collect();
                    segs.sort_by_key(|&(i, _)| i);
                    let is_edge = (cy, cm) == (fy, fm) || (cy, cm) == (ly, lm);
                    let label = if cm == 1 || (cy, cm) == (fy, fm) {
                        format!("{} {cy}", short_month(cm))
                    } else {
                        short_month(cm).to_owned()
                    };
                    out.push(Col {
                        label,
                        target: HistoryPeriod::Month(cy, cm),
                        total,
                        segments: segs,
                        other,
                        show_tick: is_edge || cm == 1 || cm == 7,
                    });
                    if cm == 12 {
                        cy += 1;
                        cm = 1;
                    } else {
                        cm += 1;
                    }
                }
                out
            } else {
                (first_y..=last_y)
                    .map(|y| {
                        let (total, seg_map, other) = by_year.remove(&y).unwrap_or_default();
                        let mut segs: Vec<(usize, u64)> = seg_map.into_iter().collect();
                        segs.sort_by_key(|&(i, _)| i);
                        Col {
                            label: y.to_string(),
                            target: HistoryPeriod::Year(y),
                            total,
                            segments: segs,
                            other,
                            show_tick: y == first_y
                                || y == last_y
                                || (last_y - first_y <= 10)
                                || (y % 2 == 0),
                        }
                    })
                    .collect()
            }
        }
        HistoryPeriod::Year(year) => {
            let mut by_month: HashMap<u8, BucketTotals> = HashMap::new();
            for b in &span.buckets {
                if let Some(m) = b
                    .period
                    .split('-')
                    .nth(1)
                    .and_then(|s| s.parse::<u8>().ok())
                {
                    let (segs, other) = split_stacked_layers(&b.layers, b.plays, named_count);
                    by_month.insert(m, (b.plays, segs, other));
                }
            }
            (1u8..=12)
                .map(|m| {
                    let (total, segments, other) = by_month.remove(&m).unwrap_or_default();
                    Col {
                        label: short_month(m).to_owned(),
                        target: HistoryPeriod::Month(year, m),
                        total,
                        segments,
                        other,
                        show_tick: true,
                    }
                })
                .collect()
        }
        HistoryPeriod::Month(year, month) => {
            let mut by_day: HashMap<u8, BucketTotals> = HashMap::new();
            for b in &span.buckets {
                if let Some((_, _, d)) = parse_ymd(&b.period) {
                    let (segs, other) = split_stacked_layers(&b.layers, b.plays, named_count);
                    by_day.insert(d, (b.plays, segs, other));
                }
            }
            let total_days = days_in_month(year, month);
            (1u8..=total_days)
                .map(|d| {
                    let (total, segments, other) = by_day.remove(&d).unwrap_or_default();
                    Col {
                        label: d.to_string(),
                        target: HistoryPeriod::Day(year, month, d),
                        total,
                        segments,
                        other,
                        show_tick: d == 1 || d == total_days || (d % 5 == 0 && total_days - d >= 2),
                    }
                })
                .collect()
        }
        HistoryPeriod::Day(..) => return None,
    };

    let peak = cols.iter().map(|c| c.total).max().unwrap_or(0);
    if peak == 0 {
        return None;
    }
    let other_total: u64 = cols.iter().map(|c| c.other).sum();
    let stacked = named_count > 1 || (named_count == 1 && other_total > 0);
    let gap = if cols.len() > 20 || content < 700. {
        3.
    } else {
        6.
    };
    let bar_grad = linear_gradient(
        0.,
        linear_color_stop(mix_rgba(waters.lit, waters.ground, 0.28), 0.),
        linear_color_stop(waters.lit, 1.),
    );
    let empty_fill = Rgba {
        a: if theme::dark() { 0.05 } else { 0.04 },
        ..theme::ink()
    };

    let fixed_col = (cols.len() <= 6).then_some(72.0f32);
    let mut bars = div()
        .w_full()
        .h(px(chart_h))
        .flex()
        .items_end()
        .gap(px(gap));
    let mut axis = div().w_full().pt(px(theme::space::SM)).flex().gap(px(gap));

    for (idx, col) in cols.iter().enumerate() {
        let active = col.total > 0;
        let target = col.target;
        let total_h = if active {
            ((col.total as f32 / peak as f32) * (chart_h - 8.)).max(6.)
        } else {
            3.
        };
        let bar_visual: AnyElement =
            if active && stacked && (!col.segments.is_empty() || col.other > 0) {
                let mut stack = div()
                    .w_full()
                    .h(px(total_h))
                    .rounded_t(px(4.))
                    .overflow_hidden()
                    .flex()
                    .flex_col_reverse();
                let seg_sum: u64 = col.segments.iter().map(|&(_, p)| p).sum::<u64>() + col.other;
                let denom = seg_sum.max(col.total) as f32;
                for &(s_idx, p) in &col.segments {
                    let seg_h = ((p as f32 / denom) * total_h).max(2.);
                    let color = palette.bands.get(s_idx).copied().unwrap_or(waters.lit);
                    stack = stack.child(div().w_full().h(px(seg_h)).bg(color));
                }
                if col.other > 0 {
                    let rem_h = ((col.other as f32 / denom) * total_h).max(2.);
                    stack = stack.child(div().w_full().h(px(rem_h)).bg(other_color));
                }
                stack.into_any_element()
            } else {
                div()
                    .w_full()
                    .h(px(total_h))
                    .rounded_t(px(4.))
                    .when(active, |b| b.bg(bar_grad))
                    .when(!active, |b| b.bg(empty_fill))
                    .into_any_element()
            };

        bars = bars.child(
            div()
                .id(("subject-bar", idx))
                .when_some(fixed_col, |el, w| el.w(px(w)).flex_none())
                .when(fixed_col.is_none(), |el| el.flex_1().min_w_0())
                .h_full()
                .flex()
                .items_end()
                .when(active, |el| {
                    el.cursor_pointer()
                        .on_click(cx.listener(move |page, _, _, cx| {
                            page.choose_period(target, cx);
                        }))
                })
                .child(bar_visual),
        );
        axis = axis.child(
            div()
                .when_some(fixed_col, |el, w| el.w(px(w)).flex_none())
                .when(fixed_col.is_none(), |el| el.flex_1().min_w_0())
                .text_center()
                .text_size(px(11.))
                .font_features(crate::bar::tabular())
                .text_color(theme::faint())
                .whitespace_nowrap()
                .child(if col.show_tick {
                    col.label.clone()
                } else {
                    String::new()
                }),
        );
    }

    let legend = stacked.then(|| {
        let mut row = div()
            .pt(px(theme::space::MD))
            .flex()
            .flex_wrap()
            .gap(px(theme::space::LG));
        for (idx, series) in span.series.iter().take(named_count).enumerate() {
            let swatch = palette.bands.get(idx).copied().unwrap_or(waters.lit);
            let next_subject = series_to_subject(&read.subject, series);
            row = row.child(
                div()
                    .id(("subject-legend", idx))
                    .flex()
                    .items_center()
                    .gap(px(theme::space::SM))
                    .when_some(next_subject, |el, subj| {
                        el.cursor_pointer()
                            .px(px(theme::space::SM))
                            .mx(px(-theme::space::SM))
                            .py(px(theme::space::XXS))
                            .rounded(px(theme::radius::SM))
                            .hover(theme::hovered)
                            .on_click(cx.listener(move |page, _, _, cx| {
                                page.open_subject(subj.clone(), cx);
                            }))
                    })
                    .child(
                        div()
                            .size(px(9.))
                            .rounded(px(4.5))
                            .bg(swatch)
                            .border_1()
                            .border_color(theme::on_media::art_edge()),
                    )
                    .child(
                        div()
                            .text_size(px(theme::text::LABEL))
                            .text_color(theme::ink())
                            .child(series.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_features(crate::bar::tabular())
                            .text_color(theme::faint())
                            .child(thousands(series.plays)),
                    ),
            );
        }
        if other_total > 0 {
            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(theme::space::SM))
                    .child(
                        div()
                            .size(px(9.))
                            .rounded(px(4.5))
                            .bg(other_color)
                            .border_1()
                            .border_color(theme::on_media::art_edge()),
                    )
                    .child(
                        div()
                            .text_size(px(theme::text::LABEL))
                            .text_color(theme::dim())
                            .child("Other"),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_features(crate::bar::tabular())
                            .text_color(theme::faint())
                            .child(thousands(other_total)),
                    ),
            );
        }
        row
    });

    Some(
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(bars)
            .child(axis)
            .children(legend),
    )
}

fn render_heard_on_chips(
    read: &SubjectRead,
    waters: &Waters,
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    let HistorySubjectRef::Song { album_filter, .. } = &read.subject else {
        return None;
    };
    if read.song_albums.is_empty() {
        return None;
    }
    let lit_bg = Rgba {
        a: if theme::dark() { 0.2 } else { 0.14 },
        ..waters.lit
    };
    let mut chips = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(theme::space::SM))
        .child(
            div()
                .text_size(px(theme::text::LABEL))
                .font_weight(theme::text::WEIGHT_MEDIUM)
                .text_color(theme::dim())
                .mr(px(theme::space::SM))
                .child("Heard on"),
        );

    if album_filter.is_some() {
        chips = chips.child(
            div()
                .id("heard-on-all")
                .debug_selector(|| "heard-on-all".into())
                .h(px(theme::control::COMPACT))
                .px(px(theme::space::MD))
                .rounded(px(theme::radius::SM))
                .bg(theme::fill())
                .hover(theme::hovered_on_fill)
                .active(theme::pressed)
                .cursor_pointer()
                .flex()
                .items_center()
                .on_click(cx.listener(|page, _, _, cx| page.set_song_album_filter(None, cx)))
                .child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(theme::ink())
                        .child("All releases"),
                ),
        );
    }

    for (idx, src) in read.song_albums.iter().enumerate() {
        let active = album_filter
            .as_ref()
            .is_some_and(|f| f.name.eq_ignore_ascii_case(&src.name));
        let next_filter = if active {
            None
        } else {
            Some(SongAlbumFilter {
                name: src.name.clone(),
                release_group_id: src.release_group_id,
            })
        };
        chips = chips.child(
            div()
                .id(("heard-on-chip", idx))
                .debug_selector(move || format!("heard-on-chip-{idx}"))
                .h(px(theme::control::COMPACT))
                .px(px(theme::space::MD))
                .rounded(px(theme::radius::SM))
                .when(active, |c| c.bg(lit_bg).border_1().border_color(waters.lit))
                .when(!active, |c| {
                    c.bg(theme::fill())
                        .border_1()
                        .border_color(theme::line())
                        .hover(theme::hovered_on_fill)
                })
                .active(theme::pressed)
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(px(theme::space::SM))
                .on_click(cx.listener(move |page, _, _, cx| {
                    page.set_song_album_filter(next_filter.clone(), cx);
                }))
                .child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(if active { waters.lit } else { theme::ink() })
                        .child(src.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_features(crate::bar::tabular())
                        .text_color(if active { waters.lit } else { theme::faint() })
                        .child(plural(src.plays, "play")),
                ),
        );
    }
    Some(chips)
}

fn render_artist_body(
    read: &SubjectRead,
    thumbs: &mut crate::covers::ImageCache,
    waters: &Waters,
    (two, left_w, right_w, heading_size): (bool, f32, f32, f32),
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    let albums_block = (!read.albums.is_empty()).then(|| {
        render_period_albums(
            (&read.albums, read.albums_total),
            &read.album_tiles,
            thumbs,
            waters,
            true,
            (right_w, false, heading_size),
            cx,
        )
    });
    let songs_block = (!read.songs.is_empty()).then(|| {
        render_songs_list(
            &read.songs,
            read.songs_total,
            waters,
            heading_size,
            (true, true),
            cx,
        )
    });
    let right_col = (albums_block.is_some() || songs_block.is_some()).then(|| {
        div()
            .w(px(right_w))
            .flex()
            .flex_col()
            .gap(px(theme::space::XXL))
            .children(albums_block)
            .children(songs_block)
    });

    let left_col: Option<Div> = match read.period {
        HistoryPeriod::Day(..) => render_plays_in_order(read, waters, left_w, heading_size, cx),
        HistoryPeriod::Month(year, month) => render_span_days(
            read.span.as_ref(),
            year,
            month,
            waters,
            left_w,
            heading_size,
            cx,
        ),
        HistoryPeriod::Year(year) => {
            render_span_months(read.span.as_ref(), year, waters, left_w, heading_size, cx)
        }
        HistoryPeriod::Lifetime => {
            render_span_years(read.span.as_ref(), waters, left_w, heading_size, cx)
        }
    };

    match (left_col, right_col) {
        (Some(l), Some(r)) => Some(two_columns(two, l, r)),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    }
}

fn render_album_body(
    read: &SubjectRead,
    waters: &Waters,
    (two, left_w, right_w, heading_size): (bool, f32, f32, f32),
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    let tracks_col = read
        .span
        .as_ref()
        .filter(|s| !s.series.is_empty())
        .map(|span| {
            let mut rows = div().flex().flex_col();
            for (idx, series) in span.series.iter().enumerate() {
                let next_subject = series_to_subject(&read.subject, series);
                let clickable = next_subject.is_some();
                let inner = row_inner(("album-track", idx), 46., theme::space::SM, clickable)
                    .when_some(next_subject, |r, subj| {
                        r.on_click(cx.listener(move |page, _, _, cx| {
                            page.open_subject(subj.clone(), cx);
                        }))
                    })
                    .child(
                        div()
                            .w(px(22.))
                            .flex_none()
                            .text_right()
                            .text_size(px(theme::text::LABEL))
                            .font_features(crate::bar::tabular())
                            .text_color(theme::faint())
                            .child((idx + 1).to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(theme::text::ROW_TITLE))
                            .font_weight(theme::text::WEIGHT_SEMIBOLD)
                            .text_color(theme::ink())
                            .child(series.name.clone()),
                    )
                    .child(play_count_column(series.plays, 15., 54.))
                    .child(trailing_chevron(clickable));
                rows = rows.child(lined_row(inner));
            }
            div()
                .w(px(left_w))
                .flex()
                .flex_col()
                .child(section_heading(
                    "Most played tracks",
                    heading_size,
                    Some(plural(span.series.len() as u64, "track")),
                ))
                .child(rows)
        });

    let timeline_col = render_listening_days(read, None, waters, right_w, heading_size, cx);

    match (tracks_col, timeline_col) {
        (Some(l), Some(r)) => Some(two_columns(two, l, r)),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    }
}

fn render_song_body(
    read: &SubjectRead,
    waters: &Waters,
    (content, heading_size): (f32, f32),
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    let filter_name = match &read.subject {
        HistorySubjectRef::Song {
            album_filter: Some(f),
            ..
        } => Some(f.name.as_str()),
        _ => None,
    };
    render_listening_days(read, filter_name, waters, content, heading_size, cx)
}

fn render_plays_in_order(
    read: &SubjectRead,
    waters: &Waters,
    width: f32,
    heading_size: f32,
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    let plays = &read.plays;
    if plays.is_empty() {
        return None;
    }
    let total_plays = read
        .span
        .as_ref()
        .map_or(plays.len() as u64, |s| s.plays.max(plays.len() as u64));
    let count_caption = if read.has_more_plays() && (plays.len() as u64) < total_plays {
        format!(
            "Showing {} of {}",
            thousands(plays.len() as u64),
            plural(total_plays, "play")
        )
    } else {
        plural(plays.len() as u64, "play")
    };
    let mut rows = div().flex().flex_col();
    for (idx, hp) in plays.iter().enumerate() {
        let (clock, _) = format_clock_from_play(&hp.play);
        let title = hp
            .play
            .track
            .title
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Untitled track".to_owned());
        let album = hp.play.track.album.clone().unwrap_or_default();
        let play_id = hp.play.play_id;
        let inner = row_inner(("subject-play", idx), 44., theme::space::SM, true)
            .on_click(cx.listener(move |page, _, _, cx| {
                page.open_play_context(play_id, cx);
            }))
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
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(theme::text::CONTROL))
                            .font_weight(theme::text::WEIGHT_SEMIBOLD)
                            .text_color(theme::ink())
                            .child(title),
                    )
                    .when(!album.is_empty(), |col| {
                        col.child(
                            div()
                                .text_size(px(theme::text::LABEL))
                                .text_color(theme::dim())
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(album),
                        )
                    }),
            )
            .when(hp.play.track.track_id.is_some(), |r| {
                r.child(icon("play", 11., waters.lit))
            })
            .child(trailing_chevron(true));
        rows = rows.child(lined_row(inner));
    }
    let more_btn = subject_load_more_plays_btn(read, total_plays, cx);
    Some(
        div()
            .w(px(width))
            .flex()
            .flex_col()
            .child(section_heading(
                "Tracks in order",
                heading_size,
                Some(count_caption),
            ))
            .child(rows)
            .children(more_btn),
    )
}

fn render_listening_days(
    read: &SubjectRead,
    album_filter: Option<&str>,
    waters: &Waters,
    width: f32,
    heading_size: f32,
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    let plays = &read.plays;
    let filtered: Vec<&HistoryPlay> = plays
        .iter()
        .filter(|hp| {
            album_filter.is_none_or(|name| {
                hp.play
                    .track
                    .album
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(name))
            })
        })
        .collect();
    if filtered.is_empty() {
        return Some(
            div()
                .w(px(width))
                .flex()
                .flex_col()
                .child(section_heading("Listening days", heading_size, None))
                .child(
                    div()
                        .py(px(theme::space::LG))
                        .text_size(px(theme::text::LABEL))
                        .text_color(theme::dim())
                        .child("No dated plays match this filter."),
                ),
        );
    }

    // Group by local_date, newest day first.
    let mut by_day: BTreeMap<String, Vec<&HistoryPlay>> = BTreeMap::new();
    for hp in filtered {
        let key = hp
            .play
            .local_date
            .clone()
            .unwrap_or_else(|| "Undated".to_owned());
        by_day.entry(key).or_default().push(hp);
    }

    let mut rows = div().flex().flex_col();
    for (idx, (iso, day_plays)) in by_day.iter().rev().enumerate() {
        let date_label = parse_ymd(iso)
            .map(|(y, m, d)| format!("{}, {y}", format_short_date(y, m, d)))
            .unwrap_or_else(|| iso.clone());
        let day_period = parse_ymd(iso).map(|(y, m, d)| HistoryPeriod::Day(y, m, d));

        let is_expanded = read.expanded_days.contains(iso);
        let limit = if is_expanded || day_plays.len() <= 12 {
            day_plays.len()
        } else {
            10
        };
        let hidden = day_plays.len().saturating_sub(limit);
        let mut chips = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_wrap()
            .gap(px(theme::space::SM));
        for (p_idx, hp) in day_plays.iter().take(limit).enumerate() {
            let (clock, _) = format_clock_from_play(&hp.play);
            let play_id = hp.play.play_id;
            chips = chips.child(
                div()
                    .id(("song-day-play", idx * 1024 + p_idx))
                    .px(px(theme::space::SM))
                    .py(px(theme::space::XXS))
                    .rounded(px(theme::radius::SM))
                    .bg(theme::fill())
                    .hover(theme::hovered_on_fill)
                    .active(theme::pressed)
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .font_features(crate::bar::tabular())
                    .text_color(waters.lit)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.open_play_context(play_id, cx);
                    }))
                    .child(clock),
            );
        }
        if hidden > 0 {
            let iso_key = iso.clone();
            chips = chips.child(
                div()
                    .id(("song-day-more", idx))
                    .px(px(theme::space::SM))
                    .py(px(theme::space::XXS))
                    .rounded(px(theme::radius::SM))
                    .bg(theme::fill())
                    .hover(theme::hovered_on_fill)
                    .active(theme::pressed)
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .font_weight(theme::text::WEIGHT_MEDIUM)
                    .font_features(crate::bar::tabular())
                    .text_color(theme::dim())
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.expand_subject_day(iso_key.clone(), cx);
                    }))
                    .child(format!("+{hidden} more")),
            );
        }

        let date_node = div()
            .id(("song-day-date", idx))
            .w(px(148.))
            .flex_none()
            .text_size(px(theme::text::CONTROL))
            .font_weight(theme::text::WEIGHT_SEMIBOLD)
            .text_color(theme::ink())
            .when_some(day_period, |el, target| {
                el.cursor_pointer()
                    .hover(theme::hovered)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.choose_period(target, cx);
                    }))
            })
            .child(date_label);

        let row = div()
            .py(px(theme::space::MD))
            .flex()
            .items_center()
            .gap(px(theme::space::MD))
            .child(date_node)
            .child(chips)
            .child(
                div()
                    .flex_none()
                    .min_w(px(56.))
                    .text_right()
                    .text_size(px(theme::text::LABEL))
                    .font_weight(theme::text::WEIGHT_SEMIBOLD)
                    .font_features(crate::bar::tabular())
                    .text_color(theme::dim())
                    .child(plural(day_plays.len() as u64, "play")),
            );
        rows = rows.child(lined_row(row));
    }

    let total_plays = read
        .span
        .as_ref()
        .map_or(plays.len() as u64, |s| s.plays.max(plays.len() as u64));
    let caption = if read.has_more_plays() && (plays.len() as u64) < total_plays {
        format!(
            "{} of {}",
            thousands(plays.len() as u64),
            plural(total_plays, "play")
        )
    } else if width >= 540. {
        "Choose a time to see the surrounding songs".to_owned()
    } else {
        "Choose a time for context".to_owned()
    };
    let more_btn = subject_load_more_plays_btn(read, total_plays, cx);

    Some(
        div()
            .w(px(width))
            .flex()
            .flex_col()
            .child(section_heading(
                "Listening days",
                heading_size,
                Some(caption),
            ))
            .child(rows)
            .children(more_btn),
    )
}

fn subject_load_more_plays_btn(
    read: &SubjectRead,
    total_plays: u64,
    cx: &mut Context<HistoryPage>,
) -> Option<gpui::Stateful<Div>> {
    if !read.has_more_plays() || (total_plays > 0 && read.plays.len() as u64 >= total_plays) {
        return None;
    }
    let remaining = total_plays.saturating_sub(read.plays.len() as u64);
    let label = if read.loading_more_plays {
        "Loading more plays…".to_owned()
    } else if remaining > 0 {
        format!("Load more plays ({} remaining)", thousands(remaining))
    } else {
        "Load more plays".to_owned()
    };
    let enabled = !read.loading_more_plays;
    Some(
        div()
            .id("subject-load-more-plays")
            .debug_selector(|| "subject-load-more-plays".into())
            .mt(px(theme::space::LG))
            .h(px(theme::control::REGULAR))
            .px(px(theme::space::XL))
            .rounded(px(theme::radius::MD))
            .bg(theme::fill())
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(theme::hovered_on_fill)
                    .active(theme::pressed)
                    .on_click(cx.listener(|page, _, _, cx| page.load_subject_more_plays(cx)))
            })
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .text_size(px(theme::text::CONTROL))
                    .font_weight(theme::text::WEIGHT_MEDIUM)
                    .text_color(theme::ink())
                    .child(label),
            ),
    )
}

fn render_span_days(
    span: Option<&HistorySpan>,
    year: i32,
    month: u8,
    waters: &Waters,
    width: f32,
    heading_size: f32,
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    let span = span?;
    let items: Vec<(u8, u64)> = span
        .buckets
        .iter()
        .filter_map(|b| parse_ymd(&b.period).map(|(_, _, d)| (d, b.plays)))
        .collect();
    if items.is_empty() {
        return None;
    }
    let peak = items.iter().map(|&(_, p)| p).max().unwrap_or(1);
    let bar_w = (width * 0.32).clamp(64., 180.);
    let bar_grad = linear_gradient(
        90.,
        linear_color_stop(mix_rgba(waters.lit, waters.ground, 0.22), 0.),
        linear_color_stop(waters.lit, 1.),
    );
    let mut rows = div().flex().flex_col();
    for (d, plays) in &items {
        let (d, plays) = (*d, *plays);
        let fill_w = ((plays as f32 / peak as f32) * bar_w).max(5.);
        let inner = row_inner(
            ("subject-day-row", usize::from(d)),
            44.,
            theme::space::SM,
            true,
        )
        .on_click(cx.listener(move |page, _, _, cx| {
            page.choose_period(HistoryPeriod::Day(year, month, d), cx);
        }))
        .child(
            div()
                .w(px(108.))
                .flex_none()
                .text_size(px(theme::text::ROW_TITLE))
                .font_weight(theme::text::WEIGHT_SEMIBOLD)
                .text_color(theme::ink())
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
        .child(play_count_column(plays, 15., 54.))
        .child(trailing_chevron(true));
        rows = rows.child(lined_row(inner));
    }
    Some(
        div()
            .w(px(width))
            .flex()
            .flex_col()
            .child(section_heading(
                "Listening days",
                heading_size,
                Some(plural(items.len() as u64, "day")),
            ))
            .child(rows),
    )
}

fn render_span_months(
    span: Option<&HistorySpan>,
    year: i32,
    waters: &Waters,
    width: f32,
    heading_size: f32,
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    let span = span?;
    let items: Vec<(u8, u64)> = span
        .buckets
        .iter()
        .filter_map(|b| {
            let m = b.period.split('-').nth(1)?.parse::<u8>().ok()?;
            Some((m, b.plays))
        })
        .collect();
    if items.is_empty() {
        return None;
    }
    let peak = items.iter().map(|&(_, p)| p).max().unwrap_or(1);
    let bar_w = (width * 0.34).clamp(64., 180.);
    let bar_grad = linear_gradient(
        90.,
        linear_color_stop(mix_rgba(waters.lit, waters.ground, 0.22), 0.),
        linear_color_stop(waters.lit, 1.),
    );
    let mut rows = div().flex().flex_col();
    for (m, plays) in &items {
        let (m, plays) = (*m, *plays);
        let fill_w = ((plays as f32 / peak as f32) * bar_w).max(5.);
        let inner = row_inner(
            ("subject-month-row", usize::from(m)),
            44.,
            theme::space::SM,
            true,
        )
        .on_click(cx.listener(move |page, _, _, cx| {
            page.choose_period(HistoryPeriod::Month(year, m), cx);
        }))
        .child(
            div()
                .w(px(100.))
                .flex_none()
                .text_size(px(theme::text::ROW_TITLE))
                .font_weight(theme::text::WEIGHT_SEMIBOLD)
                .text_color(theme::ink())
                .child(full_month(m)),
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
        .child(play_count_column(plays, 15., 54.))
        .child(trailing_chevron(true));
        rows = rows.child(lined_row(inner));
    }
    Some(
        div()
            .w(px(width))
            .flex()
            .flex_col()
            .child(section_heading(
                "Month by month",
                heading_size,
                Some(plural(items.len() as u64, "active month")),
            ))
            .child(rows),
    )
}

fn render_span_years(
    span: Option<&HistorySpan>,
    waters: &Waters,
    width: f32,
    heading_size: f32,
    cx: &mut Context<HistoryPage>,
) -> Option<Div> {
    let span = span?;
    let mut by_year: BTreeMap<i32, u64> = BTreeMap::new();
    for b in &span.buckets {
        if let Some(y) = b
            .period
            .split('-')
            .next()
            .and_then(|s| s.parse::<i32>().ok())
        {
            *by_year.entry(y).or_insert(0) += b.plays;
        }
    }
    if by_year.is_empty() {
        return None;
    }
    let peak = by_year.values().copied().max().unwrap_or(1);
    let bar_w = (width * 0.36).clamp(64., 200.);
    let bar_grad = linear_gradient(
        90.,
        linear_color_stop(mix_rgba(waters.lit, waters.ground, 0.22), 0.),
        linear_color_stop(waters.lit, 1.),
    );
    let mut rows = div().flex().flex_col();
    for (&year, &plays) in by_year.iter().rev() {
        let fill_w = ((plays as f32 / peak as f32) * bar_w).max(5.);
        let inner = row_inner(
            ("subject-year-row", year as usize),
            44.,
            theme::space::SM,
            true,
        )
        .on_click(cx.listener(move |page, _, _, cx| {
            page.choose_period(HistoryPeriod::Year(year), cx);
        }))
        .child(
            div()
                .w(px(64.))
                .flex_none()
                .font_family(DISPLAY_FONT)
                .text_size(px(17.))
                .font_weight(theme::text::WEIGHT_SEMIBOLD)
                .font_features(crate::bar::tabular())
                .text_color(theme::ink())
                .child(year.to_string()),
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
        .child(play_count_column(plays, 15., 54.))
        .child(trailing_chevron(true));
        rows = rows.child(lined_row(inner));
    }
    Some(
        div()
            .w(px(width))
            .flex()
            .flex_col()
            .child(section_heading(
                "Year by year",
                heading_size,
                Some(plural(by_year.len() as u64, "active year")),
            ))
            .child(rows),
    )
}

fn series_to_subject(parent: &HistorySubjectRef, series: &SpanSeries) -> Option<HistorySubjectRef> {
    match parent {
        HistorySubjectRef::Artist { name, .. } => {
            if series.release_group_id.is_none()
                && (series.artist_key.is_none() || series.key.is_none())
            {
                return None;
            }
            Some(HistorySubjectRef::Album {
                name: series.name.clone(),
                artist_name: name.clone(),
                release_group_id: series.release_group_id,
                artist_key: series.artist_key.clone().unwrap_or_default(),
                key: series.key.clone().unwrap_or_default(),
            })
        }
        HistorySubjectRef::Album { artist_name, .. } => {
            if series.recording_id.is_none()
                && (series.artist_key.is_none() || series.key.is_none())
            {
                return None;
            }
            Some(HistorySubjectRef::Song {
                title: series.name.clone(),
                artist_name: artist_name.clone(),
                recording_id: series.recording_id,
                artist_key: series.artist_key.clone().unwrap_or_default(),
                title_key: series.key.clone().unwrap_or_default(),
                album_filter: None,
            })
        }
        HistorySubjectRef::Song { .. } => None,
    }
}

fn format_month_year(iso: &str) -> Option<String> {
    let (y, m, _) = parse_ymd(iso)?;
    Some(format!("{} {y}", short_month(m)))
}
