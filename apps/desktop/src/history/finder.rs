//! Inline music finder in History's chip row ("History tab and Lean back" in
//! docs/internals/desktop.md).
//!
//! Queries `history.search` across all time and maps each result once on
//! arrival into a [`FinderRow`] carrying the server-sent canonical
//! [`ritornel_contract::HistorySubject`], parent crumbs, artwork, stored
//! colour, and all-time play count.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable as _, FontWeight,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement, Pixels,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window,
    div, px,
};
use ritornel_contract::methods::HistorySearch;
use ritornel_contract::{HistorySearchParams, HistorySearchResults, HistorySearchTotals, Id};
use ritornel_ui::{
    AnchorPlacement, InteractiveExt as _, OutsideDismiss, OverlayAnchor, OverlayHost,
    capture_bounds, popover,
};

use super::hub::Hub;
use super::views::small_pic;
use super::{ChosenMusic, HistoryPage, HistoryWhat, THUMB_PX};
use crate::covers::ImageCache;
use crate::icons::icon;
use crate::input::{Field, FieldEvent};
use crate::library_header::CHIP_HEIGHT;
use crate::search::{EnterAction, QueryState, SETTLE};
use crate::theme;
use crate::words::{plural, thousands};

/// Transient overlay ID for History's inline music finder popover.
const FINDER_ID: &str = "history-finder";
/// Number of matches requested per kind from `history.search` and maximum
/// combined rows shown in the finder popover.
const SEARCH_LIMIT: u32 = 8;
const MAX_HITS: usize = 8;

/// One finder result mapped once on arrival from `history.search`.
#[derive(Clone, Debug)]
pub(super) struct FinderRow {
    pub title: String,
    pub detail: String,
    pub plays: Option<u64>,
    pub image_id: Option<Id>,
    pub art_seed: String,
    pub round: bool,
    pub chosen: ChosenMusic,
}

/// Inline music finder state owned by [`HistoryPage`].
#[derive(Default)]
pub(super) struct MusicFinder {
    field: Option<Entity<Field>>,
    _subs: Vec<Subscription>,
    query: QueryState<FinderRow>,
    totals: Option<HistorySearchTotals>,
    asking: Option<Task<()>>,
    box_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    drop_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    scroll: ScrollHandle,
    return_home: bool,
    home: Option<FocusHandle>,
}

impl MusicFinder {
    pub(super) fn with_home(home: FocusHandle) -> Self {
        Self {
            home: Some(home),
            ..Self::default()
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.query.open
    }

    pub(super) fn typing(&self, window: &Window, cx: &gpui::App) -> bool {
        self.query.open
            && self
                .field
                .as_ref()
                .is_some_and(|f| f.read(cx).focused(window))
    }

    fn reset_query(&mut self, keep_open: bool) {
        self.asking = None;
        self.totals = None;
        self.query.clear_query(keep_open);
        self.drop_bounds.set(None);
    }

    /// Closes the finder quietly without window focus changes (tab switch, reset, restore).
    pub(super) fn close_quiet(&mut self, cx: &mut Context<HistoryPage>) {
        self.return_home = false;
        self.box_bounds.set(None);
        self.reset_query(false);
        if let Some(field) = &self.field {
            field.update(cx, |f, cx| f.clear_quiet(cx));
        }
    }

    /// Closes the finder for a page that no longer draws it, and hands the
    /// keyboard back at the next frame.
    pub(super) fn withdraw(&mut self, cx: &mut Context<HistoryPage>) {
        self.close_quiet(cx);
        self.return_home = true;
        cx.notify();
    }

    /// Returns the keyboard to the page once the finder has closed without a
    /// window at hand.
    pub(super) fn return_focus(&mut self, window: &mut Window, cx: &mut Context<HistoryPage>) {
        if !std::mem::take(&mut self.return_home) {
            return;
        }
        OverlayHost::close(FINDER_ID, false, window, cx);
        if let Some(field) = &self.field
            && field.read(cx).focused(window)
            && let Some(home) = &self.home
        {
            window.focus(home, cx);
        }
    }

    pub(super) fn close_in(&mut self, window: &mut Window, cx: &mut Context<HistoryPage>) {
        let was_focused = self
            .field
            .as_ref()
            .is_some_and(|f| f.read(cx).focused(window));
        self.return_home = false;
        self.box_bounds.set(None);
        self.reset_query(false);
        if let Some(field) = &self.field {
            field.update(cx, |f, cx| f.clear(window, cx));
        }
        OverlayHost::close(FINDER_ID, false, window, cx);
        if was_focused && let Some(home) = &self.home {
            window.focus(home, cx);
        }
    }

    pub(super) fn on_away(&mut self) {
        self.asking = None;
        self.query.on_away();
    }

    pub(super) fn register_overlay(&mut self, window: &mut Window, cx: &mut Context<HistoryPage>) {
        self.return_home = false;
        let this = cx.entity().downgrade();
        OverlayHost::open(
            FINDER_ID,
            None,
            move |cx| {
                let _ = this.update(cx, |page, cx| {
                    page.finder.return_home = true;
                    page.finder.reset_query(false);
                    if let Some(field) = &page.finder.field {
                        field.update(cx, |f, cx| f.clear_quiet(cx));
                    }
                    cx.notify();
                });
            },
            window,
            cx,
        );
    }

    pub(super) fn open(&mut self, window: &mut Window, cx: &mut Context<HistoryPage>) {
        if self.field.is_none() {
            let field = cx.new(|cx| Field::new("Find an artist, album or song", cx));
            let focus = field.read(cx).focus_handle(cx);
            let sub_field =
                cx.subscribe_in(&field, window, |page, _, event: &FieldEvent, window, cx| {
                    match event {
                        FieldEvent::Changed(text) => {
                            page.finder_typed(text.to_string(), window, cx)
                        }
                        FieldEvent::Moved(by) => {
                            if page.finder.query.move_by(*by) {
                                cx.notify();
                            }
                        }
                        FieldEvent::Entered => page.finder_enter(window, cx),
                        FieldEvent::Escaped => {
                            page.finder.close_in(window, cx);
                            cx.notify();
                        }
                    }
                });
            let sub_blur = cx.on_blur(&focus, window, |page: &mut HistoryPage, window, cx| {
                if page.finder.is_open() {
                    page.finder.close_in(window, cx);
                    cx.notify();
                }
            });
            self.field = Some(field);
            self._subs = vec![sub_field, sub_blur];
        }
        self.query.open = true;
        self.register_overlay(window, cx);
        if let Some(field) = &self.field {
            field.update(cx, |f, cx| f.focus_all(window, cx));
        }
    }

    pub(super) fn typed(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<HistoryPage>,
    ) {
        if text.trim().is_empty() {
            self.reset_query(true);
            return;
        }
        self.register_overlay(window, cx);
        let asked = self.query.start(text.clone());
        self.asking = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            let _ = this.update_in(cx, |page, window, cx| {
                page.finder_ask(text, asked, window, cx);
            });
        }));
    }

    pub(super) fn retry_open(&mut self, hub: Option<Hub>, cx: &mut Context<HistoryPage>) {
        self.asking = None;
        if let Some((text, asked, _)) = self.query.prepare_retry(false) {
            self.send_query(hub, text, asked, cx);
        }
    }

    pub(super) fn ask(
        &mut self,
        hub: Option<Hub>,
        text: String,
        asked: u64,
        cx: &mut Context<HistoryPage>,
    ) {
        if !self.query.dispatch(asked) {
            return;
        }
        self.send_query(hub, text, asked, cx);
    }

    fn send_query(
        &mut self,
        hub: Option<Hub>,
        text: String,
        asked: u64,
        cx: &mut Context<HistoryPage>,
    ) {
        let Some(hub) = hub else {
            self.query.fail();
            return;
        };
        let params = HistorySearchParams {
            query: text,
            scope: None,
            limit: Some(SEARCH_LIMIT),
        };
        self.asking = Some(
            hub.ask::<HistorySearch>(params, cx, move |page, answer, cx| {
                if asked != page.finder.query.asked {
                    return;
                }
                page.finder.asking = None;
                match answer {
                    Ok(results) => {
                        let totals = results.totals.clone();
                        let (rows, selected) = rows_from_history_search(&results);
                        page.finder.totals = Some(totals);
                        let waiting = page.finder.query.accept(rows, selected, true);
                        if waiting && let Some(chosen) = page.finder.chosen_at(selected) {
                            page.finder.close_quiet(cx);
                            page.choose_what(HistoryWhat::Subject(Arc::new(chosen)), true, cx);
                        }
                    }
                    _ => {
                        page.finder.totals = None;
                        page.finder.query.fail();
                    }
                }
                cx.notify();
            }),
        );
    }

    pub(super) fn enter(
        &mut self,
        hub: Option<Hub>,
        window: &mut Window,
        cx: &mut Context<HistoryPage>,
    ) -> Option<ChosenMusic> {
        match self.query.enter() {
            EnterAction::Ignore => None,
            EnterAction::Pick(selected) => {
                let chosen = self.chosen_at(selected)?;
                self.close_in(window, cx);
                Some(chosen)
            }
            EnterAction::AskNow(text, asked) => {
                self.ask(hub, text, asked, cx);
                None
            }
        }
    }

    pub(super) fn chosen_at(&self, index: usize) -> Option<ChosenMusic> {
        self.query.hits.get(index).map(|row| row.chosen.clone())
    }

    #[cfg(feature = "dev-tools")]
    pub(super) fn script_search(
        &mut self,
        hub: Option<Hub>,
        query: String,
        window: &mut Window,
        cx: &mut Context<HistoryPage>,
    ) {
        // The page shows no field to type in while there is nothing to ask.
        if hub.is_none() {
            return;
        }
        self.open(window, cx);
        if let Some(field) = &self.field {
            field.update(cx, |f, cx| f.fill(query.clone(), cx));
        }
        let asked = self.query.start(query.clone());
        self.ask(hub, query, asked, cx);
    }

    /// Renders the finder chip (or expanded inline input) inside the chip row.
    pub(super) fn render_chip(
        &mut self,
        has_music: bool,
        narrow: bool,
        cx: &mut Context<HistoryPage>,
    ) -> AnyElement {
        if !self.query.open {
            let label = if has_music {
                "Find an artist, album or song"
            } else {
                "All music"
            };
            return div()
                .id("history-finder-open")
                .debug_selector(|| "history-finder-open".into())
                .keyboard_button(label, theme::focus_ring())
                .tooltip(|_, cx| {
                    ritornel_ui::button::tooltip_view("Find an artist, album or song", cx)
                })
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
                .cursor_pointer()
                .hover(|s| s.bg(theme::fill2()))
                .active(theme::pressed)
                .on_click(cx.listener(|page, _, window, cx| {
                    page.finder.open(window, cx);
                    cx.notify();
                }))
                .child(icon("search", 13., theme::dim()))
                .when(!has_music, |el| el.child("All music"))
                .into_any_element();
        }

        let Some(field) = self.field.clone() else {
            return div().into_any_element();
        };
        let drop_bounds = Rc::clone(&self.drop_bounds);
        let box_bounds = Rc::clone(&self.box_bounds);
        div()
            .id("history-finder-input")
            .debug_selector(|| "history-finder-input".into())
            .relative()
            .flex()
            .items_center()
            .gap(px(6.))
            .h(px(CHIP_HEIGHT))
            .px(px(8.))
            .rounded(px(7.))
            .bg(theme::raised())
            .border_2()
            .border_color(theme::acc())
            .text_size(px(12.5))
            .text_color(theme::ink())
            .when(narrow, |el| el.w_full())
            .when(!narrow, |el| el.flex_1().min_w(px(92.)).max_w(px(300.)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|page, _, window, cx| {
                    cx.stop_propagation();
                    page.finder.register_overlay(window, cx);
                    if let Some(f) = &page.finder.field {
                        f.update(cx, |field, cx| {
                            let handle = field.focus_handle(cx);
                            window.focus(&handle, cx);
                        });
                    }
                }),
            )
            .on_mouse_down_out(
                cx.listener(move |page, event: &MouseDownEvent, window, cx| {
                    if let Some(bounds) = drop_bounds.get()
                        && bounds.contains(&event.position)
                    {
                        return;
                    }
                    if page.finder.is_open() {
                        page.finder.close_in(window, cx);
                        cx.notify();
                    }
                }),
            )
            .child(icon("search", 13., theme::dim()))
            .child(div().flex_1().min_w_0().child(field))
            .child(capture_bounds(box_bounds))
            .into_any_element()
    }

    /// Renders the floating `#found` popover when the finder is open with non-empty text.
    pub(super) fn render_popover(
        &mut self,
        thumbs: &mut ImageCache,
        gutter: f32,
        window: &mut Window,
        cx: &mut Context<HistoryPage>,
    ) -> Option<AnyElement> {
        if !self.query.open
            || self.query.text.trim().is_empty()
            || (!self.query.settled && self.query.hits.is_empty())
        {
            self.drop_bounds.set(None);
            return None;
        }
        let Some(bounds) = self.box_bounds.get() else {
            window.request_animation_frame();
            return None;
        };
        let viewport = window.viewport_size();
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        let wide = 420f32.min((vw - 2. * gutter).max(200.));
        let max_h = (vh - 235.).clamp(160., 440.);

        let mut card = theme::card(theme::radius::CARD_SM)
            .id("history-finder-results")
            .debug_selector(|| "history-finder-results".into())
            .role(gpui::Role::ListBox)
            .aria_label("Matching listening history")
            .w(px(wide))
            .max_h(px(max_h))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .p(px(5.))
            .text_size(px(theme::text::BODY))
            .text_color(theme::ink())
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            });

        if self.query.failed {
            card = card.child(
                div()
                    .p(px(10.))
                    .text_color(theme::fail_text())
                    .child("Your history could not be searched."),
            );
        } else if self.query.hits.is_empty() {
            card = card.child(
                div()
                    .p(px(10.))
                    .text_color(theme::dim())
                    .child("No matching music"),
            );
        } else {
            let rows = self.query.hits.clone();
            let settled = self.query.settled;
            let selected = self.query.selected;
            let asked = self.query.asked;
            for (idx, row) in rows.iter().enumerate() {
                let lit = settled && idx == selected;
                card = card.child(render_row(idx, row, lit, settled, asked, thumbs, cx));
            }
            if settled
                && let Some(totals) = &self.totals
                && let Some(summary) = finder_totals_note(totals, rows.len())
            {
                card = card.child(
                    div()
                        .debug_selector(|| "history-finder-more".into())
                        .mt(px(4.))
                        .pt(px(6.))
                        .pb(px(4.))
                        .px(px(8.))
                        .border_t_1()
                        .border_color(theme::line())
                        .text_size(px(11.5))
                        .text_color(theme::faint())
                        .font_features(crate::bar::tabular())
                        .child(summary),
                );
            }
            if std::mem::take(&mut self.query.scroll_needed) && settled && selected < rows.len() {
                self.scroll.scroll_to_item(selected);
            }
        }

        let card = card.child(capture_bounds(Rc::clone(&self.drop_bounds)));
        let anchor = OverlayAnchor::Bounds {
            bounds,
            placement: AnchorPlacement::BelowStart,
            gap: 6.,
        };
        Some(popover(
            FINDER_ID,
            anchor,
            OutsideDismiss::Passthrough,
            card,
            window,
        ))
    }
}

fn render_row(
    index: usize,
    row: &FinderRow,
    lit: bool,
    settled: bool,
    asked: u64,
    thumbs: &mut ImageCache,
    cx: &Context<HistoryPage>,
) -> AnyElement {
    let pic = small_pic(
        thumbs,
        row.image_id,
        &row.art_seed,
        row.round,
        30.,
        THUMB_PX,
    );
    let id = SharedString::from(format!("history-finder-hit-{index}"));
    div()
        .id(id)
        .role(gpui::Role::ListBoxOption)
        .aria_label(row.title.clone())
        .aria_selected(lit)
        .when(lit, |el| el.aria_active_descendant())
        .w_full()
        .px(px(8.))
        .py(px(5.))
        .rounded(px(6.))
        .flex()
        .items_center()
        .gap(px(10.))
        .cursor_pointer()
        .when(lit, |el| el.bg(theme::fill()))
        .hover(theme::hovered)
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
        .when(settled, |el| {
            el.on_mouse_move(cx.listener(move |page, _, _, cx| {
                if page.finder.query.asked == asked && page.finder.query.selected != index {
                    page.finder.query.selected = index;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |page, _, window, cx| {
                if page.finder.query.asked == asked {
                    page.finder_pick(index, window, cx);
                }
            }))
        })
        .child(pic)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_baseline()
                .gap(px(6.))
                .overflow_hidden()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(theme::text::ROW_TITLE))
                        .text_color(theme::ink())
                        .child(row.title.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .max_w(px(180.))
                        .truncate()
                        .text_size(px(12.5))
                        .text_color(theme::faint())
                        .child(row.detail.clone()),
                ),
        )
        .when_some(row.plays, |el, count| {
            el.child(
                div()
                    .flex_none()
                    .text_size(px(12.5))
                    .text_color(theme::faint())
                    .font_features(crate::bar::tabular())
                    .whitespace_nowrap()
                    .child(plural(count, "play")),
            )
        })
        .into_any_element()
}

/// Formats the finder popover's totals summary from `history.search`'s
/// `totals` and the number of shown rows, naming how many more matches exist
/// when results are truncated.
pub(super) fn finder_totals_note(totals: &HistorySearchTotals, shown: usize) -> Option<String> {
    let total = totals
        .artists
        .saturating_add(totals.albums)
        .saturating_add(totals.songs);
    if total == 0 {
        return None;
    }
    let mut parts = Vec::new();
    if totals.artists > 0 {
        parts.push(plural(totals.artists, "artist"));
    }
    if totals.albums > 0 {
        parts.push(plural(totals.albums, "album"));
    }
    if totals.songs > 0 {
        parts.push(plural(totals.songs, "song"));
    }
    let extra = total.saturating_sub(shown as u64);
    if extra > 0 {
        Some(format!("{} more · {}", thousands(extra), parts.join(", ")))
    } else {
        Some(parts.join(", "))
    }
}

/// Maps a `history.search` response into finder rows without ever reordering
/// within a kind: takes the first row of each non-empty kind (ordered among
/// themselves by all-time plays descending), then fills remaining slots up to
/// [`MAX_HITS`] by merging the remaining tails by plays descending while
/// preserving each kind's server order.
fn rows_from_history_search(results: &HistorySearchResults) -> (Vec<FinderRow>, usize) {
    let mut queues: [VecDeque<FinderRow>; 3] = [
        results
            .artists
            .iter()
            .filter_map(|artist| {
                let chosen = ChosenMusic::from_artist(artist)?;
                Some(FinderRow {
                    art_seed: artist.name.clone(),
                    detail: "Artist".to_owned(),
                    plays: Some(artist.heard.plays),
                    image_id: artist.image_id.map(Id::from),
                    round: true,
                    title: artist.name.clone(),
                    chosen,
                })
            })
            .collect(),
        results
            .albums
            .iter()
            .filter_map(|album| {
                let chosen = ChosenMusic::from_album(album)?;
                let detail = if album.artist_name.is_empty() {
                    "Album".to_owned()
                } else {
                    format!("Album · {}", album.artist_name)
                };
                Some(FinderRow {
                    art_seed: album.name.clone(),
                    detail,
                    plays: Some(album.heard.plays),
                    image_id: album.image_id.map(Id::from),
                    round: false,
                    title: album.name.clone(),
                    chosen,
                })
            })
            .collect(),
        results
            .songs
            .iter()
            .map(|song| {
                let detail = if song.artist_name.is_empty() {
                    "Song".to_owned()
                } else {
                    format!("Song · {}", song.artist_name)
                };
                let art_seed = song
                    .albums
                    .first()
                    .map(|a| a.name.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&song.title)
                    .to_owned();
                FinderRow {
                    title: song.title.clone(),
                    detail,
                    plays: Some(song.heard.plays),
                    image_id: song.image_id.map(Id::from),
                    art_seed,
                    round: false,
                    chosen: ChosenMusic::from_song(song, None),
                }
            })
            .collect(),
    ];

    let rank = |row: &FinderRow, kind_idx: usize| (Reverse(row.plays.unwrap_or(0)), kind_idx);
    let mut leaders: Vec<(usize, FinderRow)> = Vec::with_capacity(queues.len());
    for (kind_idx, queue) in queues.iter_mut().enumerate() {
        if let Some(first) = queue.pop_front() {
            leaders.push((kind_idx, first));
        }
    }
    leaders.sort_by_key(|(kind_idx, row)| rank(row, *kind_idx));

    let mut rows = Vec::with_capacity(MAX_HITS);
    for (_, row) in leaders {
        if rows.len() >= MAX_HITS {
            break;
        }
        rows.push(row);
    }

    while rows.len() < MAX_HITS {
        let next_kind = queues
            .iter()
            .enumerate()
            .filter_map(|(kind_idx, queue)| {
                queue.front().map(|row| (rank(row, kind_idx), kind_idx))
            })
            .min_by_key(|(key, _)| *key)
            .map(|(_, kind_idx)| kind_idx);
        let Some(kind_idx) = next_kind else {
            break;
        };
        if let Some(row) = queues.get_mut(kind_idx).and_then(VecDeque::pop_front) {
            rows.push(row);
        }
    }
    (rows, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ritornel_contract::{Heard, HeardAlbum, HeardArtist, HeardSong, HistorySubject};

    fn heard(plays: u64) -> Heard {
        Heard {
            plays,
            days: Some(plays.min(10)),
            ..Default::default()
        }
    }

    fn artist(name: &str, plays: u64) -> HeardArtist {
        HeardArtist {
            artist_id: None,
            key: name.to_lowercase(),
            subject: Some(HistorySubject::artist_key(name.to_lowercase())),
            name: name.to_owned(),
            image_id: None,
            portrait: None,
            dominant_color: None,
            heard: heard(plays),
        }
    }

    fn album(name: &str, artist_name: &str, plays: u64) -> HeardAlbum {
        HeardAlbum {
            release_group_id: None,
            artist_key: artist_name.to_lowercase(),
            key: name.to_lowercase(),
            subject: Some(HistorySubject::album_keys(
                artist_name.to_lowercase(),
                name.to_lowercase(),
            )),
            artist_subject: None,
            name: name.to_owned(),
            artist_name: artist_name.to_owned(),
            image_id: None,
            dominant_color: None,
            heard: heard(plays),
        }
    }

    fn song(title: &str, artist_name: &str, plays: u64) -> HeardSong {
        HeardSong {
            subject: HistorySubject::song_keys(artist_name.to_lowercase(), title.to_lowercase()),
            artist_subject: None,
            title: title.to_owned(),
            artist_name: artist_name.to_owned(),
            image_id: None,
            dominant_color: None,
            albums: Vec::new(),
            album_count: None,
            heard: heard(plays),
        }
    }

    #[test]
    fn finder_merge_preserves_within_kind_order_with_less_played_first_rows() {
        // Each kind starts with a less-played exact match followed by heavier-played rows.
        // Client merge must never reorder within a kind, must place each kind's first row
        // ahead of tails (ordered among themselves by plays), and merge tails by plays.
        let results = HistorySearchResults {
            artists: vec![
                artist("Dawn", 3),
                artist("Dawn Chorus", 900),
                artist("Dawn Patrol", 400),
            ],
            albums: vec![album("Dawn", "Alder", 1), album("Dawn Light", "Birch", 700)],
            songs: vec![
                song("Dawn", "Cedar", 5),
                song("Dawn Breaks", "Cedar", 800),
                song("Dawn Mist", "Cedar", 100),
            ],
            totals: HistorySearchTotals {
                artists: 3,
                albums: 2,
                songs: 3,
            },
            library_revision: 1,
        };

        let (rows, selected) = rows_from_history_search(&results);
        assert_eq!(selected, 0);
        let summary: Vec<(&str, &str, u64)> = rows
            .iter()
            .map(|r| (r.title.as_str(), r.detail.as_str(), r.plays.unwrap_or(0)))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("Dawn", "Song · Cedar", 5),
                ("Dawn", "Artist", 3),
                ("Dawn", "Album · Alder", 1),
                ("Dawn Chorus", "Artist", 900),
                ("Dawn Breaks", "Song · Cedar", 800),
                ("Dawn Light", "Album · Birch", 700),
                ("Dawn Patrol", "Artist", 400),
                ("Dawn Mist", "Song · Cedar", 100),
            ]
        );
    }

    #[test]
    fn finder_merge_caps_at_eight_rows_without_burying_exact_matches() {
        let results = HistorySearchResults {
            artists: vec![
                artist("Echo", 2),
                artist("Echoes 1", 950),
                artist("Echoes 2", 850),
                artist("Echoes 3", 750),
                artist("Echoes 4", 650),
                artist("Echoes 5", 550),
            ],
            albums: vec![
                album("Echo", "Alder", 4),
                album("Echo Valley", "Alder", 900),
                album("Echo Chamber", "Alder", 500),
            ],
            songs: vec![
                song("Echo", "Birch", 1),
                song("Echoes of Rain", "Birch", 800),
                song("Echo Park", "Birch", 450),
            ],
            totals: HistorySearchTotals {
                artists: 12,
                albums: 5,
                songs: 19,
            },
            library_revision: 1,
        };

        let (rows, _) = rows_from_history_search(&results);
        assert_eq!(rows.len(), MAX_HITS);
        let titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Echo",           // album (4 plays)
                "Echo",           // artist (2 plays)
                "Echo",           // song (1 play)
                "Echoes 1",       // 950
                "Echo Valley",    // 900
                "Echoes 2",       // 850
                "Echoes of Rain", // 800
                "Echoes 3",       // 750
            ]
        );
        assert_eq!(
            finder_totals_note(&results.totals, rows.len()).as_deref(),
            Some("28 more · 12 artists, 5 albums, 19 songs")
        );
        assert_eq!(
            finder_totals_note(
                &HistorySearchTotals {
                    artists: 1,
                    albums: 0,
                    songs: 2,
                },
                3
            )
            .as_deref(),
            Some("1 artist, 2 songs")
        );
        assert_eq!(finder_totals_note(&HistorySearchTotals::default(), 0), None);
    }
}
