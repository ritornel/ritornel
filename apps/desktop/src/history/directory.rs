//! Searchable, sortable "All" directory screens (Artists, Albums, Tracks) for any History
//! period or artist subject.

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Rgba, StatefulInteractiveElement, Styled, div, linear_color_stop, linear_gradient, px,
};
use ritornel_contract::{
    AlbumTile, ArtistId, HeardAlbum, HeardArtist, HeardOrder, HeardSong, Id, ReleaseGroupId,
};
use ritornel_ui::InteractiveExt as _;

use super::HistoryPage;
use super::flow::Waters;
use super::route::{DirectoryKind, HistoryPeriod, HistorySubjectRef};
use super::views::{lined_row, play_count_column, row_inner, thumb, trailing_chevron};
use crate::icons::icon;
use crate::input::Field;
use crate::library_header::DISPLAY_FONT;
use crate::theme;
use crate::words::{plural, thousands};

/// Fixed pinned top bar height for History directories.
pub(super) const DIR_BAR_H: f32 = 54.;

/// Loaded directory items for one kind.
pub(super) enum DirectoryItems {
    Artists(Vec<HeardArtist>),
    Albums(Vec<HeardAlbum>),
    Songs(Vec<HeardSong>),
}

impl DirectoryItems {
    pub(super) fn empty(kind: DirectoryKind) -> Self {
        match kind {
            DirectoryKind::Artists => Self::Artists(Vec::new()),
            DirectoryKind::Albums => Self::Albums(Vec::new()),
            DirectoryKind::Songs => Self::Songs(Vec::new()),
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Artists(v) => v.len(),
            Self::Albums(v) => v.len(),
            Self::Songs(v) => v.len(),
        }
    }
}

/// Active directory snapshot held by [`HistoryPage`].
pub(super) struct DirectoryRead {
    pub items: DirectoryItems,
    pub total: u64,
    pub loading: bool,
    pub loading_more: bool,
    pub artist_art: HashMap<ArtistId, Id>,
    pub album_tiles: HashMap<ReleaseGroupId, AlbumTile>,
}

impl DirectoryRead {
    pub(super) fn loading(kind: DirectoryKind) -> Self {
        Self {
            items: DirectoryItems::empty(kind),
            total: 0,
            loading: true,
            loading_more: false,
            artist_art: HashMap::new(),
            album_tiles: HashMap::new(),
        }
    }
}

/// Pinned top navigation bar for a searchable History directory.
pub(super) fn render_directory_header(
    period: HistoryPeriod,
    subject: Option<&HistorySubjectRef>,
    waters: &Waters,
    (width, gutter): (f32, f32),
    jump_open: bool,
    cx: &mut Context<HistoryPage>,
) -> gpui::Stateful<Div> {
    let back_label = match subject {
        Some(subj) if !period.is_lifetime() => {
            format!("{} · {}", subj.title(), period.short_label())
        }
        Some(subj) => subj.title().to_owned(),
        None if period.is_lifetime() => "History".to_owned(),
        None => period.short_label(),
    };
    let bg = theme::bg();
    let wash = linear_gradient(
        180.,
        linear_color_stop(waters.wash_top, 0.),
        linear_color_stop(bg, 1.),
    );

    div()
        .id("history-dir-header")
        .absolute()
        .top_0()
        .left_0()
        .w(px(width))
        .h(px(DIR_BAR_H))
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
                .id("dir-back-origin")
                .debug_selector(|| "dir-back-origin".into())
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
                .on_click(cx.listener(|page, _, _, cx| page.close_directory(cx)))
                .child(icon("back", 12., waters.lit))
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(waters.lit)
                        .whitespace_nowrap()
                        .child(back_label),
                ),
        )
        .child(div().flex_1())
        .child(
            div()
                .id("dir-date-jump")
                .debug_selector(|| "dir-date-jump".into())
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

/// Renders the searchable, sortable directory body.
pub(super) fn render_directory(
    page: &mut HistoryPage,
    (kind, query, order): (DirectoryKind, &str, HeardOrder),
    waters: &Waters,
    (content, gutter): (f32, f32),
    cx: &mut Context<HistoryPage>,
) -> Div {
    let scope_label = match &page.subject {
        Some(subj) if !page.period.is_lifetime() => {
            format!("{} · {}", subj.title(), page.period.short_label())
        }
        Some(subj) => subj.title().to_owned(),
        None if page.period.is_lifetime() => "All years".to_owned(),
        None => page.period.short_label(),
    };
    let is_day = matches!(page.period, HistoryPeriod::Day(..));
    let dir_field = page.dir_field.clone();

    let Some((total, loaded, loading, loading_more)) = page.dir_read.as_ref().map(|r| {
        (
            r.total.max(r.items.len() as u64),
            r.items.len(),
            r.loading,
            r.loading_more,
        )
    }) else {
        return div().px(px(gutter)).pt(px(36.)).child(
            div()
                .text_size(px(theme::text::BODY))
                .text_color(theme::dim())
                .child(format!("Loading {}…", kind.title().to_ascii_lowercase())),
        );
    };

    let needle = query.trim().to_ascii_lowercase();

    let (rows_el, match_count): (Div, usize) = if loading && loaded == 0 {
        (
            div()
                .py(px(theme::space::XXL))
                .text_size(px(theme::text::BODY))
                .text_color(theme::dim())
                .child(format!("Loading {}…", kind.title().to_ascii_lowercase())),
            0,
        )
    } else {
        render_filtered_rows(page, &needle, cx)
    };

    let count_caption = if !needle.is_empty() {
        format!(
            "{} of {}",
            thousands(match_count as u64),
            plural(total, kind.singular())
        )
    } else if total > 0 {
        plural(total, kind.singular())
    } else {
        String::new()
    };

    let toolbar = render_toolbar(&dir_field, query, order, is_day, waters, content, cx);

    let more_btn = (!loading && (loaded as u64) < total).then(|| {
        let remaining = total.saturating_sub(loaded as u64);
        let label = if loading_more {
            "Loading more…".to_owned()
        } else {
            format!("Load more ({} remaining)", thousands(remaining))
        };
        let enabled = !loading_more;
        div()
            .id("dir-load-more")
            .debug_selector(|| "dir-load-more".into())
            .mt(px(theme::space::LG))
            .h(px(theme::control::REGULAR))
            .px(px(theme::space::XL))
            .rounded(px(theme::radius::MD))
            .bg(theme::fill())
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(theme::hovered_on_fill)
                    .active(theme::pressed)
                    .on_click(cx.listener(|page, _, _, cx| page.load_directory_more(cx)))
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
            )
    });

    div()
        .px(px(gutter))
        .pt(px(theme::space::XL))
        .flex()
        .flex_col()
        .gap(px(theme::space::XL))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::XXS))
                .child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(theme::dim())
                        .child(scope_label),
                )
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .justify_between()
                        .gap(px(theme::space::MD))
                        .child(
                            div()
                                .font_family(DISPLAY_FONT)
                                .text_size(px(36.))
                                .line_height(px(40.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme::ink())
                                .child(kind.title()),
                        )
                        .when(!count_caption.is_empty(), |row| {
                            row.child(
                                div()
                                    .text_size(px(theme::text::BODY))
                                    .font_features(crate::bar::tabular())
                                    .text_color(theme::dim())
                                    .child(count_caption),
                            )
                        }),
                ),
        )
        .child(toolbar)
        .child(rows_el)
        .children(more_btn)
}

fn render_toolbar(
    dir_field: &Entity<Field>,
    query: &str,
    order: HeardOrder,
    is_day: bool,
    waters: &Waters,
    content: f32,
    cx: &mut Context<HistoryPage>,
) -> Div {
    let lit_bg = Rgba {
        a: if theme::dark() { 0.2 } else { 0.14 },
        ..waters.lit
    };
    let search_box = div()
        .flex_1()
        .min_w(px(220.))
        .max_w(px(420.))
        .h(px(theme::control::REGULAR))
        .px(px(theme::space::MD))
        .rounded(px(theme::radius::MD))
        .bg(theme::fill())
        .border_1()
        .border_color(theme::line())
        .flex()
        .items_center()
        .gap(px(theme::space::SM))
        .child(icon("search", 14., theme::dim()))
        .child(div().flex_1().min_w_0().child(dir_field.clone()))
        .when(!query.is_empty(), |box_el| {
            box_el.child(
                div()
                    .id("dir-clear-search")
                    .size(px(22.))
                    .rounded(px(11.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(theme::hovered_on_fill)
                    .on_click(cx.listener(|page, _, window, cx| {
                        page.clear_directory_search(window, cx);
                    }))
                    .child(icon("close", 11., theme::dim())),
            )
        });

    let choices: &[(&str, HeardOrder, &str)] = if is_day {
        &[
            ("By plays", HeardOrder::Plays, "dir-sort-plays"),
            ("First heard", HeardOrder::First, "dir-sort-first"),
            ("Last heard", HeardOrder::Last, "dir-sort-last"),
        ]
    } else {
        &[
            ("By plays", HeardOrder::Plays, "dir-sort-plays"),
            ("By days", HeardOrder::Days, "dir-sort-days"),
            ("First heard", HeardOrder::First, "dir-sort-first"),
            ("Last heard", HeardOrder::Last, "dir-sort-last"),
        ]
    };

    let mut sort_pills = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(theme::space::SM));
    for &(label, ord, id) in choices {
        let active = order == ord;
        sort_pills = sort_pills.child(
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .h(px(theme::control::COMPACT))
                .px(px(theme::space::MD))
                .rounded(px(theme::radius::SM))
                .when(active, |p| p.bg(lit_bg).border_1().border_color(waters.lit))
                .when(!active, |p| {
                    p.bg(theme::fill())
                        .border_1()
                        .border_color(theme::line())
                        .hover(theme::hovered_on_fill)
                })
                .active(theme::pressed)
                .cursor_pointer()
                .flex()
                .items_center()
                .on_click(cx.listener(move |page, _, _, cx| page.set_directory_order(ord, cx)))
                .child(
                    div()
                        .text_size(px(theme::text::LABEL))
                        .font_weight(if active {
                            theme::text::WEIGHT_SEMIBOLD
                        } else {
                            theme::text::WEIGHT_MEDIUM
                        })
                        .text_color(if active { waters.lit } else { theme::ink() })
                        .whitespace_nowrap()
                        .child(label),
                ),
        );
    }

    let wide = content >= 760.;
    div()
        .pb(px(theme::space::MD))
        .border_b_1()
        .border_color(theme::line())
        .flex()
        .when(wide, |r| r.items_center().justify_between())
        .when(!wide, |r| r.flex_col().items_start())
        .gap(px(theme::space::MD))
        .child(search_box)
        .child(sort_pills)
}

fn render_filtered_rows(
    page: &mut HistoryPage,
    needle: &str,
    cx: &mut Context<HistoryPage>,
) -> (Div, usize) {
    let is_lifetime = page.period.is_lifetime();
    let HistoryPage {
        dir_read: Some(read),
        thumbs,
        ..
    } = page
    else {
        return (div(), 0);
    };
    let mut list = div().flex().flex_col();
    let mut matches = 0usize;

    match &read.items {
        DirectoryItems::Artists(artists) => {
            for (idx, artist) in artists.iter().enumerate() {
                if !needle.is_empty() && !artist.name.to_ascii_lowercase().contains(needle) {
                    continue;
                }
                matches += 1;
                let art = artist
                    .artist_id
                    .and_then(|id| read.artist_art.get(&id).copied());
                let portrait = thumb(thumbs, art, 42., 21., "person");
                let sub = heard_subline(
                    artist.heard.days,
                    is_lifetime
                        .then_some(artist.heard.first_played_date.as_deref())
                        .flatten(),
                );
                let subj = HistorySubjectRef::from_artist(artist);
                let inner = row_inner(("dir-artist", idx), 56., theme::space::SM, true)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.open_subject(subj.clone(), cx);
                    }))
                    .child(portrait)
                    .child(name_and_sub(&artist.name, sub.as_deref()))
                    .child(play_count_column(artist.heard.plays, 15.5, 68.))
                    .child(trailing_chevron(true));
                list = list.child(lined_row(inner));
            }
        }
        DirectoryItems::Albums(albums) => {
            for (idx, album) in albums.iter().enumerate() {
                if !needle.is_empty()
                    && !album.name.to_ascii_lowercase().contains(needle)
                    && !album.artist_name.to_ascii_lowercase().contains(needle)
                {
                    continue;
                }
                matches += 1;
                let art = album
                    .release_group_id
                    .and_then(|rg| read.album_tiles.get(&rg))
                    .and_then(|t| t.image_id)
                    .map(Id::from);
                let cover = thumb(thumbs, art, 42., theme::radius::SM, "disc");
                let sub = match album.heard.days.filter(|&d| d > 0) {
                    Some(d) => format!("{} · {}", album.artist_name, plural(d, "day")),
                    None => album.artist_name.clone(),
                };
                let subj = HistorySubjectRef::from_album(album);
                let inner = row_inner(("dir-album", idx), 56., theme::space::SM, true)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.open_subject(subj.clone(), cx);
                    }))
                    .child(cover)
                    .child(name_and_sub(&album.name, Some(&sub)))
                    .child(play_count_column(album.heard.plays, 15.5, 68.))
                    .child(trailing_chevron(true));
                list = list.child(lined_row(inner));
            }
        }
        DirectoryItems::Songs(songs) => {
            for (idx, song) in songs.iter().enumerate() {
                if !needle.is_empty()
                    && !song.title.to_ascii_lowercase().contains(needle)
                    && !song.artist_name.to_ascii_lowercase().contains(needle)
                {
                    continue;
                }
                matches += 1;
                let sub = match song.heard.days.filter(|&d| d > 0) {
                    Some(d) => format!("{} · {}", song.artist_name, plural(d, "day")),
                    None => song.artist_name.clone(),
                };
                let subj = HistorySubjectRef::from_song(song);
                let inner = row_inner(("dir-song", idx), 52., theme::space::SM, true)
                    .on_click(cx.listener(move |page, _, _, cx| {
                        page.open_subject(subj.clone(), cx);
                    }))
                    .child(
                        div()
                            .w(px(30.))
                            .flex_none()
                            .text_right()
                            .text_size(px(theme::text::LABEL))
                            .font_features(crate::bar::tabular())
                            .text_color(theme::faint())
                            .child((idx + 1).to_string()),
                    )
                    .child(name_and_sub(&song.title, Some(&sub)))
                    .child(play_count_column(song.heard.plays, 15.5, 68.))
                    .child(trailing_chevron(true));
                list = list.child(lined_row(inner));
            }
        }
    }

    if matches == 0 {
        return (
            div()
                .py(px(theme::space::XXL))
                .text_size(px(theme::text::BODY))
                .text_color(theme::dim())
                .child(if needle.is_empty() {
                    "Nothing recorded in this period."
                } else {
                    "No matches."
                }),
            0,
        );
    }
    (list, matches)
}

fn name_and_sub(title: &str, sub: Option<&str>) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(theme::space::XXS))
        .child(
            div()
                .text_size(px(theme::text::ROW_TITLE))
                .line_height(px(20.))
                .font_weight(theme::text::WEIGHT_SEMIBOLD)
                .text_color(theme::ink())
                .child(title.to_owned()),
        )
        .when_some(sub.filter(|s| !s.is_empty()), |col, text| {
            col.child(
                div()
                    .text_size(px(theme::text::LABEL))
                    .text_color(theme::dim())
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(text.to_owned()),
            )
        })
        .into_any_element()
}

fn heard_subline(days: Option<u64>, first_date: Option<&str>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(d) = days.filter(|&n| n > 0) {
        parts.push(plural(d, "listening day"));
    }
    if let Some(since) = first_date.and_then(|iso| iso.get(..4)) {
        parts.push(format!("First heard {since}"));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}
