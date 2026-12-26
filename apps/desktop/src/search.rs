//! Search in the title bar: what was typed, the results that drop down under
//! the field, which of them is chosen, and what choosing one does. The
//! server ranks each kind (`library.search`); this keeps the answers in
//! step with the typing and the keys.
//!
//! The results are artists, then records, then songs, a few of each. The
//! lit one starts at the kind the server says matched best, so that
//! "nocturne" lights the song Nocturne and not the album Smoke Nocturne
//! above it. Return before the answer has come asks at once and chooses its
//! first. A record's cover travels from the list to its page; a song opens
//! its album with the song marked, or plays when it is on no record.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Render,
    RenderImage, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription,
    Task, Window, canvas, div, prelude::FluentBuilder, px,
};
use ritornel_contract::methods::LibrarySearch;
use ritornel_contract::{
    AlbumTile, ArtistRow, Event, Id, ListKind, SearchParams, SearchResults, TrackFound,
};
use ritornel_ui::{
    AnchorPlacement, OutsideDismiss, OverlayAnchor, OverlayHost, capture_bounds, popover,
};

use crate::icons::icon;
use crate::input::{Field, FieldEvent};
use crate::link::{Link, LinkEvent};
use crate::net::Net;
use crate::theme;
use crate::wall::TileRow;

/// Transient overlay ID for the Search results dropdown.
const SEARCH_ID: &str = "search-results";
/// How long typing pauses before the library is asked.
pub(crate) const SETTLE: Duration = Duration::from_millis(60);
/// How many results of each kind appear in the dropdown.
const ARTISTS: usize = 3;
const ALBUMS: usize = 4;
const SONGS: usize = 5;
/// Most search-result thumbnails kept at once (four full dropdowns).
const MAX_PICTURES: usize = 48;
/// Search thumbnail resolution (36 pt at 2x).
const THUMB_PX: u32 = 72;

/// One result as it drops down.
#[derive(Debug, Clone)]
enum Hit {
    Artist(ArtistRow),
    Album(AlbumTile),
    Song(TrackFound),
}

/// Stable identity of a hit across refreshed search results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitKey {
    Artist(ritornel_contract::ArtistId),
    Album(ritornel_contract::AlbumRef),
    Song(ritornel_contract::TrackId),
}

impl Hit {
    fn key(&self) -> HitKey {
        match self {
            Self::Artist(row) => HitKey::Artist(row.artist_id),
            Self::Album(tile) => HitKey::Album(tile.album),
            Self::Song(found) => HitKey::Song(found.track.track_id),
        }
    }
}

/// The results as they drop down: artists, then records, then songs.
fn hits_of(results: &SearchResults) -> Vec<Hit> {
    let artists = results
        .artists
        .iter()
        .take(ARTISTS)
        .cloned()
        .map(Hit::Artist);
    let albums = results.albums.iter().take(ALBUMS).cloned().map(Hit::Album);
    let songs = results.tracks.iter().take(SONGS).cloned().map(Hit::Song);
    artists.chain(albums).chain(songs).collect()
}

/// Where the lit row starts: the first of the kind that matched best.
fn top_of(hits: &[Hit], results: &SearchResults) -> usize {
    let found = hits.iter().position(|hit| {
        matches!(
            (hit, &results.top),
            (Hit::Artist(_), Some(ListKind::Artists))
                | (Hit::Album(_), Some(ListKind::Albums))
                | (Hit::Song(_), Some(ListKind::Tracks))
        )
    });
    found.unwrap_or(0)
}

/// What choosing a result does.
pub(crate) enum SearchEvent {
    OpenArtist(Id, SharedString),
    /// A record, its cover lifted from the list; or a song's album, the
    /// song marked.
    OpenAlbum {
        row: Arc<TileRow>,
        lift: Option<(Bounds<Pixels>, Option<Arc<RenderImage>>)>,
        mark: Option<Id>,
    },
    /// A song on no record: it plays.
    Play(Id),
}

/// What pressing Return in an open search or finder query should do.
pub(crate) enum EnterAction {
    /// Already settled: choose the highlighted row.
    Pick(usize),
    /// Still unsettled: ask immediately and choose on arrival.
    AskNow(String, u64),
    /// Closed or empty text: do nothing.
    Ignore,
}

/// Shared debounced query state for the title-bar search dropdown and History's
/// inline music finder.
#[derive(Debug, Clone)]
pub(crate) struct QueryState<T> {
    pub(crate) text: String,
    /// Whether the query session / dropdown is open.
    pub(crate) open: bool,
    pub(crate) hits: Vec<T>,
    /// The chosen result: the best match, until the arrows move it.
    pub(crate) selected: usize,
    /// Whether `hits` answer `text`.
    pub(crate) settled: bool,
    pub(crate) failed: bool,
    pub(crate) sent: bool,
    pub(crate) waiting: bool,
    /// Bumped by every keystroke, reset, away, or retry: stale answers are dropped.
    pub(crate) asked: u64,
    pub(crate) scroll_needed: bool,
}

impl<T> Default for QueryState<T> {
    fn default() -> Self {
        Self {
            text: String::new(),
            open: false,
            hits: Vec::new(),
            selected: 0,
            settled: true,
            failed: false,
            sent: false,
            waiting: false,
            asked: 0,
            scroll_needed: false,
        }
    }
}

impl<T> QueryState<T> {
    pub(crate) fn clear_query(&mut self, keep_open: bool) {
        self.asked = self.asked.wrapping_add(1);
        self.text.clear();
        self.open = keep_open;
        self.hits.clear();
        self.selected = 0;
        self.settled = true;
        self.failed = false;
        self.sent = false;
        self.waiting = false;
        self.scroll_needed = false;
    }

    pub(crate) fn start(&mut self, text: String) -> u64 {
        self.asked = self.asked.wrapping_add(1);
        self.text = text;
        self.open = true;
        self.selected = 0;
        self.settled = false;
        self.failed = false;
        self.sent = false;
        self.waiting = false;
        self.asked
    }

    pub(crate) fn dispatch(&mut self, asked: u64) -> bool {
        asked == self.asked && !self.settled && !std::mem::replace(&mut self.sent, true)
    }

    pub(crate) fn accept(&mut self, hits: Vec<T>, selected: usize, scroll_needed: bool) -> bool {
        self.open = true;
        self.hits = hits;
        self.selected = selected;
        self.settled = true;
        self.failed = false;
        self.sent = true;
        self.scroll_needed = scroll_needed;
        std::mem::take(&mut self.waiting)
    }

    pub(crate) fn fail(&mut self) {
        self.hits.clear();
        self.selected = 0;
        self.settled = true;
        self.failed = true;
        self.waiting = false;
    }

    pub(crate) fn on_away(&mut self) {
        self.asked = self.asked.wrapping_add(1);
        if self.open && !self.text.trim().is_empty() && !self.settled {
            self.fail();
        }
    }

    pub(crate) fn prepare_retry(&mut self, refresh_settled: bool) -> Option<(String, u64, bool)> {
        self.asked = self.asked.wrapping_add(1);
        if !self.open || self.text.trim().is_empty() {
            return None;
        }
        let text = self.text.clone();
        let asked = self.asked;
        if refresh_settled && self.settled && !self.failed {
            return Some((text, asked, true));
        }
        self.selected = 0;
        self.settled = false;
        self.failed = false;
        self.sent = true;
        Some((text, asked, false))
    }

    pub(crate) fn move_by(&mut self, by: i32) -> bool {
        if !self.settled {
            return false;
        }
        let Some(last) = self.hits.len().checked_sub(1) else {
            return false;
        };
        let at = self.selected as i64 + i64::from(by);
        self.selected = at.clamp(0, last as i64) as usize;
        self.scroll_needed = true;
        true
    }

    pub(crate) fn enter(&mut self) -> EnterAction {
        if !self.open || self.text.trim().is_empty() {
            return EnterAction::Ignore;
        }
        if self.settled {
            return EnterAction::Pick(self.selected);
        }
        self.waiting = true;
        EnterAction::AskNow(self.text.clone(), self.asked)
    }
}

pub(crate) struct SearchBox {
    net: Option<Arc<Net>>,
    pub field: Entity<Field>,
    view: QueryState<Hit>,
    asking: Option<Task<()>>,
    /// When the dropdown came down, for it to rise into place.
    dropped: Option<Instant>,
    pictures: crate::covers::ImageCache,
    /// Where each row's picture is, for a record's cover to travel from.
    arts: Rc<std::cell::RefCell<HashMap<Id, Bounds<Pixels>>>>,
    /// Where the search field sits, for anchoring the results popover.
    box_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Where the dropdown is, so a press in it does not close it.
    drop_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Keeps the keyboard-selected result scrolled into view.
    scroll: ScrollHandle,
    /// True when dismissed externally by `OverlayHost` so focus returns to `home` if still here.
    return_home: bool,
    hovered_song: Option<usize>,
    /// What has the keys when the field lets them go: the window's own
    /// keys, so that its shortcuts work again.
    home: FocusHandle,
    _field: Subscription,
    _blur: Subscription,
    _link: Subscription,
}

impl EventEmitter<SearchEvent> for SearchBox {}

impl SearchBox {
    pub(crate) fn new(
        link: Entity<Link>,
        home: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let field = cx.new(|cx| Field::new("Search", cx));
        let field_focus = field.read(cx).focus_handle(cx);
        let blur = cx.on_blur(&field_focus, window, |search: &mut Self, window, cx| {
            if search.view.open || !search.field.read(cx).text().is_empty() {
                search.close(window, cx);
            } else {
                OverlayHost::close(SEARCH_ID, false, window, cx);
            }
        });
        let followed = cx.subscribe_in(
            &field,
            window,
            |search, _, event: &FieldEvent, window, cx| match event {
                FieldEvent::Changed(text) => search.typed(text.to_string(), window, cx),
                FieldEvent::Moved(by) => search.move_by(*by, cx),
                FieldEvent::Entered => search.enter(window, cx),
                FieldEvent::Escaped => search.close(window, cx),
            },
        );
        let session = cx.subscribe_in(
            &link,
            window,
            |search: &mut Self, _, event: &LinkEvent, window, cx| match event {
                LinkEvent::Connected(net) => {
                    search.net = Some(Arc::clone(net));
                    search.pictures.reset_session();
                    search.retry_open(window, cx);
                    cx.notify();
                }
                LinkEvent::Restated(net) => {
                    let back = search
                        .net
                        .as_ref()
                        .is_some_and(|before| crate::away::back(before, net));
                    search.net = Some(Arc::clone(net));
                    if back {
                        search.pictures.reset_retries();
                        search.retry_open(window, cx);
                    }
                    cx.notify();
                }
                LinkEvent::Away => {
                    search.net = None;
                    search.asking = None;
                    search.view.on_away();
                    cx.notify();
                }
                LinkEvent::Server(Event::Library(event)) if crate::covers::have_changed(event) => {
                    search.pictures.retry_missing();
                    // What is still to be asked finds the covers there are by then.
                    if search.view.sent {
                        search.retry_open(window, cx);
                    }
                    cx.notify();
                }
                LinkEvent::Server(_) => {}
            },
        );
        cx.on_release(|search, cx| {
            search.pictures.drain(None, cx);
        })
        .detach();
        let net = link.read(cx).net();
        Self {
            net,
            field,
            view: QueryState::default(),
            asking: None,
            dropped: None,
            pictures: crate::covers::ImageCache::lru_count(MAX_PICTURES).immediate_retry(),
            arts: Rc::default(),
            box_bounds: Rc::default(),
            drop_bounds: Rc::default(),
            scroll: ScrollHandle::new(),
            return_home: false,
            hovered_song: None,
            home,
            _field: followed,
            _blur: blur,
            _link: session,
        }
    }

    /// Whether the field has the keys: then the window's own keys are not its.
    pub(crate) fn focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.field.read(cx).focused(window)
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self) -> bool {
        self.view.open
    }

    fn register_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.return_home = false;
        let this = cx.entity().downgrade();
        OverlayHost::open(
            SEARCH_ID,
            None,
            move |cx| {
                let _ = this.update(cx, |search, cx| search.dismiss_from_host(cx));
            },
            window,
            cx,
        );
    }

    fn reset_view(&mut self) {
        self.hovered_song = None;
        self.asking = None;
        self.pictures.cancel();
        self.view.clear_query(false);
        self.dropped = None;
        self.arts.borrow_mut().clear();
    }

    fn dismiss_from_host(&mut self, cx: &mut Context<Self>) {
        self.reset_view();
        self.return_home = true;
        self.field.update(cx, |field, cx| field.clear_quiet(cx));
        cx.notify();
    }

    /// ⌘F, from anywhere: to the field, with what is in it selected.
    pub(crate) fn find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.register_overlay(window, cx);
        self.field
            .update(cx, |field, cx| field.focus_all(window, cx));
    }

    /// The field's text changed.
    fn typed(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.hovered_song = None;
        if text.trim().is_empty() {
            self.asking = None;
            self.pictures.cancel();
            self.view.clear_query(false);
            self.dropped = None;
            cx.notify();
            return;
        }
        self.register_overlay(window, cx);
        if !self.view.open {
            self.dropped = Some(Instant::now());
        }
        let asked = self.view.start(text.clone());
        self.asking = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            this.update_in(cx, |search, window, cx| search.ask(text, asked, window, cx))
                .ok();
        }));
        cx.notify();
    }

    /// Invalidates any in-flight search from an earlier session or before the
    /// hub returned, and retries an open query without needing another edit.
    fn retry_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.asking = None;
        if let Some((text, asked, keep_selected)) = self.view.prepare_retry(true) {
            self.send_query(text, asked, keep_selected, window, cx);
        }
    }

    fn ask(&mut self, text: String, asked: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.view.dispatch(asked) {
            return;
        }
        self.send_query(text, asked, false, window, cx);
    }

    fn send_query(
        &mut self,
        text: String,
        asked: u64,
        keep_selected: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(net) = self.net.clone() else {
            self.view.fail();
            cx.notify();
            return;
        };
        let limit = SONGS.max(ALBUMS).max(ARTISTS) as u32;
        let client = Arc::clone(&net.client);
        let answer = net.rt().spawn(async move {
            client
                .call::<LibrarySearch>(&SearchParams {
                    text,
                    limit: Some(limit),
                })
                .await
        });
        self.asking = Some(cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            this.update_in(cx, |search, window, cx| {
                if asked != search.view.asked {
                    return;
                }
                match answer {
                    Ok(Ok(results)) => {
                        let hits = hits_of(&results);
                        let prev_selected = search.view.selected;
                        let selected =
                            keep_selected
                                .then(|| {
                                    search.view.hits.get(prev_selected).map(Hit::key).and_then(
                                        |key| hits.iter().position(|hit| hit.key() == key),
                                    )
                                })
                                .flatten()
                                .unwrap_or_else(|| top_of(&hits, &results));
                        let scroll = !keep_selected || selected != prev_selected;
                        let waiting = search.view.accept(hits, selected, scroll);
                        search.pictures_wanted(cx);
                        if waiting {
                            search.pick(selected, window, cx);
                        }
                    }
                    _ => {
                        // A background refresh over already visible hits keeps
                        // what is on screen instead of wiping it with an error.
                        if !keep_selected {
                            search.view.fail();
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// The pictures of the rows, at 36 points.
    fn pictures_wanted(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone() else {
            return;
        };
        let arts: Vec<Id> = self
            .view
            .hits
            .iter()
            .filter_map(|hit| match hit {
                Hit::Artist(row) => row.image_id.map(Id::from),
                Hit::Album(tile) => tile.image_id.map(Id::from),
                Hit::Song(song) => song.image_id.map(Id::from),
            })
            .collect();
        self.pictures
            .set_protected(arts.iter().copied().collect(), cx);
        for art in arts {
            self.pictures
                .fetch(&net, art, THUMB_PX, cx, |search| &mut search.pictures);
        }
    }

    /// The arrows: moves the choice, staying within the results.
    fn move_by(&mut self, by: i32, cx: &mut Context<Self>) {
        if self.view.move_by(by) {
            cx.notify();
        }
    }

    /// Return: chooses the chosen result; typed faster than the settle, it
    /// asks at once and chooses the first of the answer.
    fn enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.view.enter() {
            EnterAction::Ignore => {}
            EnterAction::Pick(selected) => self.pick(selected, window, cx),
            EnterAction::AskNow(text, asked) => self.ask(text, asked, window, cx),
        }
    }

    /// Chooses the result at `index`, and the dropdown closes.
    fn pick(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.view.hits.get(index).cloned() else {
            return;
        };
        let event = match hit {
            Hit::Artist(row) => {
                SearchEvent::OpenArtist(row.artist_id.into(), row.name.unwrap_or_default().into())
            }
            Hit::Album(tile) => {
                let id = tile.album.id();
                let image = tile
                    .image_id
                    .and_then(|art| self.pictures.get(art.into(), THUMB_PX));
                let lift = self.arts.borrow().get(&id).copied().map(|at| (at, image));
                SearchEvent::OpenAlbum {
                    row: Arc::new(TileRow::of_album(tile)),
                    lift,
                    mark: None,
                }
            }
            Hit::Song(found) => match found.track.release_id {
                None => SearchEvent::Play(found.track.track_id.into()),
                Some(release) => SearchEvent::OpenAlbum {
                    row: crate::menu::release_row(
                        release.into(),
                        found.track.album_title.clone(),
                        found.track.artist_credit.clone(),
                        found.image_id.map(Into::into),
                        found.track.year,
                    ),
                    lift: None,
                    mark: Some(found.track.track_id.into()),
                },
            },
        };
        self.close(window, cx);
        cx.emit(event);
    }

    /// Esc, a press elsewhere, or a choice: the text goes, and the dropdown
    /// with it. If the field still has the keys, they go back to the
    /// window's own. A press elsewhere closes this before it reaches what
    /// it pressed, so a control that takes the keys on a press still takes
    /// them after.
    pub(crate) fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_view();
        self.return_home = false;
        self.field.update(cx, |field, cx| field.clear(window, cx));
        OverlayHost::close(SEARCH_ID, false, window, cx);
        if self.focused(window, cx) {
            window.focus(&self.home, cx);
        }
        cx.notify();
    }
}

/// A heading in the dropdown, and which results are under it.
type Group = (&'static str, fn(&Hit) -> bool);

/// An artist with no picture: their initial, as the walls draw it.
fn initial(name: &str) -> String {
    let filed = ["the ", "a ", "an "]
        .iter()
        .find_map(|article| {
            name.get(..article.len())
                .filter(|start| start.eq_ignore_ascii_case(article))
                .map(|_| name.get(article.len()..).unwrap_or(name))
        })
        .unwrap_or(name);
    filed
        .chars()
        .find(|c| c.is_alphanumeric())
        .map_or_else(|| "?".to_owned(), |c| c.to_uppercase().collect())
}

impl SearchBox {
    /// A row's words, its picture's key, and whether it is round.
    fn shown(hit: &Hit) -> (String, String, Option<Id>, Id, bool) {
        match hit {
            Hit::Artist(row) => (
                row.name
                    .clone()
                    .unwrap_or_else(|| "Unknown artist".to_owned()),
                crate::words::plural(row.album_count, "album"),
                row.image_id.map(Into::into),
                row.artist_id.into(),
                true,
            ),
            Hit::Album(tile) => (
                tile.title.clone().unwrap_or_else(|| "Untitled".to_owned()),
                [
                    Some(
                        tile.artist_credit
                            .as_ref()
                            .map_or_else(|| "Unknown artist".to_owned(), |c| c.text.clone()),
                    ),
                    tile.year.map(|year| year.to_string()),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
                tile.image_id.map(Into::into),
                tile.album.id(),
                false,
            ),
            Hit::Song(found) => (
                found
                    .track
                    .title
                    .clone()
                    .unwrap_or_else(|| "Untitled".to_owned()),
                [
                    Some(
                        found
                            .track
                            .artist_credit
                            .as_ref()
                            .map_or_else(|| "Unknown artist".to_owned(), |c| c.text.clone()),
                    ),
                    found.track.album_title.clone(),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
                found.image_id.map(Into::into),
                found.track.track_id.into(),
                false,
            ),
        }
    }

    /// The dropdown: a raised card 440 points wide at the field's right
    /// edge, its rows 50 points with a 36-point picture in each.
    fn dropdown(&mut self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.view.open || (!self.view.settled && self.view.hits.is_empty()) {
            self.drop_bounds.set(None);
            return None;
        }
        let size = window.viewport_size();
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        let wide = 440f32.min(width - 32.);
        // It rises into place as it comes down.
        let risen = if crate::platform::reduce_motion() {
            1.
        } else {
            self.dropped.map_or(1., |at| {
                crate::moves::progress(
                    crate::moves::since(at, Instant::now()),
                    theme::motion::POPOVER_MS,
                )
            })
        };
        if risen < 1. {
            window.request_animation_frame();
        }
        let mut card = theme::card(theme::radius::CARD_LG)
            .id("search-results")
            .debug_selector(|| "search-results".into())
            .role(gpui::Role::ListBox)
            .aria_label("Search results")
            .w(px(wide))
            .max_h(px(620f32.min(height - 140.)))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .p(px(theme::space::SM))
            .text_size(px(theme::text::BODY))
            .text_color(theme::ink())
            .opacity(risen)
            // A press in the list leaves the keys in the field.
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            });
        let mut child_idx = 0usize;
        if self.view.failed {
            card = card
                .child(empty("The library could not be searched.").text_color(theme::fail_text()));
            child_idx += 1;
        } else if self.view.hits.is_empty() {
            card = card.child(empty("Nothing in your library matches."));
            child_idx += 1;
        }
        let groups: [Group; 3] = [
            ("Artists", |hit| matches!(hit, Hit::Artist(_))),
            ("Albums", |hit| matches!(hit, Hit::Album(_))),
            ("Songs", |hit| matches!(hit, Hit::Song(_))),
        ];
        let hits = self.view.hits.clone();
        let mut selected_child = None;
        for (label, of) in groups {
            let members: Vec<(usize, &Hit)> =
                hits.iter().enumerate().filter(|(_, hit)| of(hit)).collect();
            if members.is_empty() {
                continue;
            }
            card = card.child(
                div()
                    .pt(px(10.))
                    .px(px(10.))
                    .pb(px(4.))
                    .text_size(px(12.))
                    .font_weight(FontWeight(600.))
                    .text_color(theme::dim())
                    .child(label),
            );
            child_idx += 1;
            for (index, hit) in members {
                if self.view.settled && index == self.view.selected {
                    selected_child = Some(child_idx);
                }
                card = card.child(self.row(index, hit, window, cx));
                child_idx += 1;
            }
        }
        if std::mem::take(&mut self.view.scroll_needed)
            && let Some(idx) = selected_child
        {
            self.scroll.scroll_to_item(idx);
        }
        // Where the whole card is, for a press in it not to close it.
        let card = card.child(capture_bounds(Rc::clone(&self.drop_bounds)));
        let gap = 4. + 6. * (1. - risen);
        let bounds = self.box_bounds.get()?;
        let anchor = OverlayAnchor::Bounds {
            bounds,
            placement: AnchorPlacement::BelowEnd,
            gap,
        };
        Some(popover(
            SEARCH_ID,
            anchor,
            OutsideDismiss::Passthrough,
            card,
            window,
        ))
    }

    fn row(
        &mut self,
        index: usize,
        hit: &Hit,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (title, sub, art, key, round) = Self::shown(hit);
        let hit_key = hit.key();
        let asked = self.view.asked;
        let settled = self.view.settled;
        let lit = settled && index == self.view.selected;
        let picture = art.and_then(|art| self.pictures.get(art, THUMB_PX));
        let soft = (art.is_none()).then(|| theme::soft_cached(&format!("{title}{sub}")));
        let song = matches!(hit, Hit::Song(_));
        let playing = settled && self.hovered_song == Some(index) && song;
        let arts = Rc::clone(&self.arts);
        let radius = if round { 18. } else { 6. };
        let mut face = div()
            .relative()
            .size(px(36.))
            .flex_none()
            .rounded(px(radius))
            .bg(theme::fill())
            .flex()
            .items_center()
            .justify_center()
            .children(
                picture
                    .or(soft)
                    .map(|picture| theme::art_image(picture, 36., radius, 1.)),
            )
            .child(
                canvas(
                    move |at, _, _| {
                        arts.borrow_mut().insert(key, at);
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            );
        if round && art.is_none() {
            face = face.child(
                div()
                    .text_size(px(15.))
                    .font_weight(theme::text::WEIGHT_DEMI)
                    .text_color(theme::on_media::initial())
                    .child(initial(&title)),
            );
        }
        // Play over a song's cover, while the pointer is on its row.
        if playing && let Hit::Song(found) = hit {
            let appearance = found.track.track_id;
            face = face.child(
                div()
                    .id(("search-play", index))
                    .absolute()
                    .size_full()
                    .rounded(px(radius))
                    .bg(theme::scrim::cover_overlay())
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |search, _, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                            if search.view.asked == asked {
                                search.close(window, cx);
                                cx.emit(SearchEvent::Play(appearance.into()));
                            }
                        }),
                    )
                    .child(icon("play", 14., theme::on_media::white())),
            );
        }
        div()
            .id(("search-row", index))
            .role(gpui::Role::ListBoxOption)
            .aria_label(title.clone())
            .aria_selected(lit)
            .when(lit, |row| row.aria_active_descendant())
            .h(px(50.))
            .px(px(10.))
            .rounded(px(theme::radius::ROW))
            .flex()
            .items_center()
            .gap(px(theme::space::LG))
            .when(lit, |row| row.bg(theme::fill()))
            .when(settled, |row| {
                row.on_mouse_move(cx.listener(move |search, _, _, cx| {
                    if search.view.asked != asked {
                        return;
                    }
                    let hovered = song.then_some(index);
                    if search.view.selected != index || search.hovered_song != hovered {
                        search.view.selected = index;
                        search.hovered_song = hovered;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |search, _, window, cx| {
                    if search.view.asked == asked
                        && let Some(at) = search.view.hits.iter().position(|h| h.key() == hit_key)
                    {
                        search.pick(at, window, cx);
                    }
                }))
            })
            .child(face)
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().font_weight(FontWeight(550.)).child(title))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(12.5))
                            .text_color(theme::dim())
                            .child(sub),
                    ),
            )
            .into_any_element()
    }
}

fn empty(text: &'static str) -> gpui::Div {
    div()
        .px(px(12.))
        .py(px(14.))
        .text_color(theme::dim())
        .child(text)
}

impl Render for SearchBox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.return_home) && self.focused(window, cx) {
            window.focus(&self.home, cx);
        }
        let focused = self.field.read(cx).focused(window);
        // Close on the first rendered frame after focus leaves (including in
        // inactive windows where GPUI skips `on_blur` focus-path listeners).
        if (self.view.open || !self.field.read(cx).text().is_empty()) && !focused {
            self.close(window, cx);
        }
        let width = f32::from(window.viewport_size().width);
        let wide = (width - 720.).clamp(180., 320.);
        let field = self.field.clone();
        let drop_bounds = Rc::clone(&self.drop_bounds);
        div()
            .id("search")
            .relative()
            .role(gpui::Role::Search)
            .aria_label("Search library")
            .group("search")
            .w(px(wide))
            .flex_none()
            .h(px(theme::control::INPUT))
            .px(px(theme::space::LG))
            .rounded(px(theme::radius::ROW))
            .bg(if focused {
                theme::raised()
            } else {
                theme::fill()
            })
            .when(!focused, |field| field.hover(theme::hovered_on_fill))
            .when(focused, |field| {
                field.shadow(theme::elevation::field_focus())
            })
            .flex()
            .items_center()
            .gap(px(8.))
            .text_color(theme::faint())
            // A press on the field's edge, not on its text, still gives it the keys.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|search, _, window, cx| {
                    cx.stop_propagation();
                    search.register_overlay(window, cx);
                    search.field.update(cx, |field, cx| {
                        let focus = gpui::Focusable::focus_handle(field, cx);
                        window.focus(&focus, cx);
                    });
                }),
            )
            // A press anywhere but the field and its results puts them
            // away, and gives the keys back: also with nothing typed, since a
            // control that keeps its press to itself gives the window
            // nothing to take them back with.
            .on_mouse_down_out(cx.listener(
                move |search, event: &gpui::MouseDownEvent, window, cx| {
                    let inside = drop_bounds
                        .get()
                        .is_some_and(|bounds| bounds.contains(&event.position));
                    if (search.view.open || search.focused(window, cx)) && !inside {
                        search.close(window, cx);
                    }
                },
            ))
            .child(capture_bounds(Rc::clone(&self.box_bounds)))
            .child(icon("search", 16., theme::faint()))
            .child(field)
            .when(!focused, |bar| {
                // ⌘F, or Ctrl+F: the key that finds, as the system writes it.
                let key = window
                    .highest_precedence_binding_for_action(&crate::frame::Find)
                    .and_then(|binding| {
                        binding.keystrokes().first().map(crate::platform::key_text)
                    });
                bar.children(key.map(|key| div().text_size(px(12.)).child(key)))
            })
            .children(self.dropdown(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_top_kind_lights_first_hit() {
        let artist = ArtistRow {
            play_count: None,
            artist_id: (Id::from_bytes([1; 16])).into(),
            name: Some("Harbour".to_owned()),
            sort_name: None,
            album_count: 1,
            track_count: 1,
            image_id: None,
            portrait: false,
        };
        let results = SearchResults {
            albums: Vec::new(),
            artists: vec![artist.clone()],
            catalog_revision: 1,
            library_revision: 1,
            top: Some(ListKind::parse("playlists")),
            tracks: Vec::new(),
        };
        assert_eq!(top_of(&[Hit::Artist(artist)], &results), 0);
    }

    #[test]
    fn previous_hits_stay_visible_until_the_next_search_fails() {
        let mut view = QueryState {
            text: "Harbour".to_owned(),
            hits: vec![Hit::Artist(ArtistRow {
                play_count: None,
                artist_id: (Id::from_bytes([1; 16])).into(),
                name: Some("Harbour".to_owned()),
                sort_name: None,
                album_count: 1,
                track_count: 1,
                image_id: None,
                portrait: false,
            })],
            settled: true,
            open: true,
            ..QueryState::default()
        };
        let asked = view.start("North".to_owned());
        assert_eq!(view.hits.len(), 1);
        assert_eq!(view.selected, 0);
        assert!(!view.settled);
        assert!(view.dispatch(asked));
        view.waiting = true;
        assert!(!view.dispatch(asked));
        view.fail();
        assert!(view.failed && view.settled);
        assert!(!view.waiting);
        assert!(view.hits.get(view.selected).is_none());
    }

    /// The window around the field: it has the keys when nothing else
    /// does, as the shell does, and keeps the keys that reach it.
    struct Host {
        search: Entity<SearchBox>,
        home: gpui::FocusHandle,
        /// Something else that takes the keys when pressed.
        other: gpui::FocusHandle,
        /// How often the control that keeps its press to itself was pressed.
        kept: usize,
        keys: Vec<String>,
        chosen: usize,
        _chosen: Subscription,
    }

    impl Host {
        fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
            crate::input::bind_keys(cx);
            let home = cx.focus_handle();
            window.focus(&home, cx);
            let link = crate::link::unlinked(cx);
            let search = cx.new(|cx| SearchBox::new(link, home.clone(), window, cx));
            let chosen = cx.subscribe(&search, |host: &mut Self, _, _: &SearchEvent, _| {
                host.chosen += 1;
            });
            Self {
                search,
                home,
                other: cx.focus_handle(),
                kept: 0,
                keys: Vec::new(),
                chosen: 0,
                _chosen: chosen,
            }
        }
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .track_focus(&self.home)
                .size_full()
                .on_key_down(cx.listener(|host, event: &gpui::KeyDownEvent, _, _| {
                    host.keys.push(event.keystroke.key.clone());
                }))
                // At the right, as in the title bar: the dropdown hangs
                // from the field's right edge.
                .child(
                    div()
                        .h(px(40.))
                        .flex()
                        .justify_end()
                        .child(self.search.clone()),
                )
                .child(div().id("other").track_focus(&self.other).size(px(100.)))
                // As a tab in the title bar does.
                .child(div().id("keeps").size(px(100.)).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|host, _, _, cx| {
                        host.kept += 1;
                        cx.stop_propagation();
                    }),
                ))
        }
    }

    /// Below the field and the other controls: the page itself.
    const PAGE: gpui::Point<Pixels> = gpui::point(px(400.), px(400.));
    /// Where the control that takes the keys is.
    const OTHER: gpui::Point<Pixels> = gpui::point(px(50.), px(90.));
    /// Where the control that keeps its press to itself is.
    const KEEPS: gpui::Point<Pixels> = gpui::point(px(50.), px(190.));
    const HARBOUR: Id = Id::from_bytes([1; 16]);

    fn open(cx: &mut gpui::TestAppContext) -> (Entity<Host>, &mut gpui::VisualTestContext) {
        let (host, cx) = cx.add_window_view(Host::new);
        let search = host.read_with(cx, |host, _| host.search.clone());
        type_in(&search, "harbour", cx);
        (host, cx)
    }

    /// ⌘F, and `text` typed: the dropdown is down.
    fn type_in(search: &Entity<SearchBox>, text: &str, cx: &mut gpui::VisualTestContext) {
        search.update_in(cx, |search, window, cx| search.find(window, cx));
        cx.simulate_input(text);
        cx.run_until_parked();
        assert!(search.read_with(cx, |search, _| search.view.open));
    }

    /// The library's answer, drawn: one artist, Harbour.
    fn answer(search: &Entity<SearchBox>, cx: &mut gpui::VisualTestContext) {
        search.update(cx, |search, cx| {
            search.view.hits = vec![Hit::Artist(ArtistRow {
                play_count: None,
                artist_id: HARBOUR.into(),
                name: Some("Harbour".to_owned()),
                sort_name: None,
                album_count: 1,
                track_count: 1,
                image_id: None,
                portrait: false,
            })];
            search.view.settled = true;
            cx.notify();
        });
        cx.run_until_parked();
    }

    /// Whether the page has the keys, and so the window's shortcuts work:
    /// keys pressed now reach it, and nothing is typed into the field.
    fn page_has_the_keys(host: &Entity<Host>, cx: &mut gpui::VisualTestContext) -> bool {
        let before = host.read_with(cx, |host, _| host.keys.len());
        let focused = cx.update(|window, cx| host.read(cx).home.is_focused(window));
        cx.simulate_keystrokes("space x");
        let (keys, typed) = host.read_with(cx, |host, cx| {
            (
                host.keys.get(before..).unwrap_or_default().to_vec(),
                host.search.read(cx).view.open,
            )
        });
        focused && keys == ["space", "x"] && !typed
    }

    #[gpui::test]
    fn choosing_a_result_with_return_gives_the_keys_back(cx: &mut gpui::TestAppContext) {
        let (host, cx) = open(cx);
        let search = host.read_with(cx, |host, _| host.search.clone());
        answer(&search, cx);
        cx.simulate_keystrokes("enter");
        assert_eq!(host.read_with(cx, |host, _| host.chosen), 1);
        assert!(page_has_the_keys(&host, cx));
    }

    #[gpui::test]
    fn choosing_a_result_with_a_click_gives_the_keys_back(cx: &mut gpui::TestAppContext) {
        let (host, cx) = open(cx);
        let search = host.read_with(cx, |host, _| host.search.clone());
        answer(&search, cx);
        let row = search.read_with(cx, |search, _| search.arts.borrow().get(&HARBOUR).copied());
        assert!(row.is_some(), "the row is drawn");
        let at = row.map(|row| row.center()).unwrap_or_default();
        cx.simulate_click(at, gpui::Modifiers::none());
        assert_eq!(host.read_with(cx, |host, _| host.chosen), 1);
        assert!(page_has_the_keys(&host, cx));
    }

    #[gpui::test]
    fn escape_gives_the_keys_back(cx: &mut gpui::TestAppContext) {
        let (host, cx) = open(cx);
        cx.simulate_keystrokes("escape");
        assert!(page_has_the_keys(&host, cx));
    }

    #[gpui::test]
    fn a_press_on_the_page_gives_the_keys_back(cx: &mut gpui::TestAppContext) {
        let (host, cx) = open(cx);
        cx.simulate_click(PAGE, gpui::Modifiers::none());
        assert!(page_has_the_keys(&host, cx));
    }

    #[gpui::test]
    fn a_press_on_a_control_that_keeps_it_gives_the_keys_back(cx: &mut gpui::TestAppContext) {
        let (host, cx) = cx.add_window_view(Host::new);
        let search = host.read_with(cx, |host, _| host.search.clone());
        // With nothing typed, and with the dropdown down.
        search.update_in(cx, |search, window, cx| search.find(window, cx));
        cx.simulate_click(KEEPS, gpui::Modifiers::none());
        assert!(page_has_the_keys(&host, cx));
        type_in(&search, "harbour", cx);
        cx.simulate_click(KEEPS, gpui::Modifiers::none());
        assert!(page_has_the_keys(&host, cx));
        assert_eq!(host.read_with(cx, |host, _| host.kept), 2);
    }

    #[gpui::test]
    fn a_press_on_another_control_leaves_it_the_keys(cx: &mut gpui::TestAppContext) {
        let (host, cx) = open(cx);
        cx.simulate_click(OTHER, gpui::Modifiers::none());
        let (open, other) = cx.update(|window, cx| {
            let host = host.read(cx);
            (
                host.search.read(cx).view.open,
                host.other.is_focused(window),
            )
        });
        assert!(!open && other);
    }

    #[gpui::test]
    fn search_opens_again_after_each_way_out(cx: &mut gpui::TestAppContext) {
        let (host, cx) = open(cx);
        let search = host.read_with(cx, |host, _| host.search.clone());
        for out in ["escape", "click", "return", "escape"] {
            match out {
                "escape" => cx.simulate_keystrokes("escape"),
                "click" => cx.simulate_click(PAGE, gpui::Modifiers::none()),
                _ => {
                    answer(&search, cx);
                    cx.simulate_keystrokes("enter");
                }
            }
            assert!(page_has_the_keys(&host, cx));
            // ⌘F again: the field has the keys, and typing goes into it.
            type_in(&search, "north", cx);
            let (typed, field) = cx.update(|window, cx| {
                let search = search.read(cx);
                (search.view.text.clone(), search.focused(window, cx))
            });
            assert_eq!((typed.as_str(), field), ("north", true));
        }
    }

    /// The field over a page that counts what reaches it.
    struct Over {
        search: Entity<SearchBox>,
        reached: Vec<&'static str>,
    }

    impl Render for Over {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .relative()
                .size_full()
                .child(
                    div()
                        .id("under")
                        .absolute()
                        .size_full()
                        .on_hover(cx.listener(|over, hovered: &bool, _, _| {
                            if *hovered {
                                over.reached.push("hover");
                            }
                        }))
                        .on_click(cx.listener(|over, _, _, _| over.reached.push("click")))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|over, _, _, _| over.reached.push("right")),
                        )
                        .on_scroll(cx.listener(|over, _, _, _| over.reached.push("scroll"))),
                )
                .child(
                    div()
                        .h(px(40.))
                        .flex()
                        .justify_end()
                        .child(self.search.clone()),
                )
        }
    }

    #[gpui::test]
    fn results_card_keeps_the_pointer_from_the_page_under_it(cx: &mut gpui::TestAppContext) {
        let (over, cx) = cx.add_window_view(|window, cx| {
            crate::input::bind_keys(cx);
            let home = cx.focus_handle();
            let link = crate::link::unlinked(cx);
            Over {
                search: cx.new(|cx| SearchBox::new(link, home, window, cx)),
                reached: Vec::new(),
            }
        });
        let search = over.read_with(cx, |over, _| over.search.clone());
        type_in(&search, "harbour", cx);
        answer(&search, cx);
        let card = search.read_with(cx, |search, _| search.drop_bounds.get());
        assert!(card.is_some(), "the results card was not drawn");
        let card = card.unwrap_or_default();
        // Hover, a click, a right-click and the wheel, at `at`: what reached the page.
        let reaches = |at: gpui::Point<Pixels>, cx: &mut gpui::VisualTestContext| {
            over.update(cx, |over, _| over.reached.clear());
            cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
            cx.simulate_click(at, gpui::Modifiers::none());
            cx.simulate_mouse_down(at, MouseButton::Right, gpui::Modifiers::none());
            cx.simulate_mouse_up(at, MouseButton::Right, gpui::Modifiers::none());
            cx.simulate_event(gpui::ScrollEvent {
                position: at,
                delta: gpui::ScrollDelta::Lines(gpui::point(0., -1.)),
                ..Default::default()
            });
            cx.run_until_parked();
            over.read_with(cx, |over, _| over.reached.clone())
        };
        // At the card's foot, below its one row.
        let foot = gpui::point(card.center().x, card.bottom() - px(3.));
        assert_eq!(reaches(foot, cx), Vec::<&str>::new());
        // Beside the card, the page has all of it.
        let beside = gpui::point(card.left() - px(20.), card.bottom() - px(3.));
        assert_eq!(reaches(beside, cx), ["hover", "click", "right", "scroll"]);
    }

    #[gpui::test]
    fn arrowing_through_tall_results_scrolls_selected_hit_into_view(cx: &mut gpui::TestAppContext) {
        use gpui::VisualContext as _;

        let (host, cx) = open(cx);
        cx.simulate_window_resize(cx.window_handle(), gpui::size(px(860.), px(560.)));
        assert!(cx.refresh().is_ok());
        let search = host.read_with(cx, |host, _| host.search.clone());
        let hits: Vec<Hit> = (1u8..=12)
            .map(|n| {
                Hit::Artist(ArtistRow {
                    play_count: None,
                    artist_id: Id::from_bytes([n; 16]).into(),
                    name: Some(format!("Artist {n}")),
                    sort_name: None,
                    album_count: 1,
                    track_count: 1,
                    image_id: None,
                    portrait: false,
                })
            })
            .collect();
        search.update(cx, |search, cx| {
            search.view.hits = hits;
            search.view.selected = 0;
            search.view.settled = true;
            search.view.scroll_needed = true;
            cx.notify();
        });
        assert!(cx.refresh().is_ok());
        assert_eq!(
            search.read_with(cx, |s, _| s.scroll.offset().y),
            px(0.),
            "top hit starts at scroll offset 0"
        );
        for _ in 0..11 {
            cx.simulate_keystrokes("down");
            assert!(cx.refresh().is_ok());
        }
        assert_eq!(search.read_with(cx, |s, _| s.view.selected), 11);
        assert!(
            search.read_with(cx, |s, _| s.scroll.offset().y) < px(0.),
            "arrowing to the bottom hit must scroll the results list"
        );
    }

    #[gpui::test]
    fn tab_out_dismisses_search_results_and_moves_focus(cx: &mut gpui::TestAppContext) {
        struct TabHost {
            search: Entity<SearchBox>,
            home: FocusHandle,
            next: FocusHandle,
        }
        impl Render for TabHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .track_focus(&self.home)
                    .on_key_down(|event, window, cx| {
                        if ritornel_ui::handle_tab_navigation(event, None, window, cx) {
                            cx.stop_propagation();
                        }
                    })
                    .size_full()
                    .child(self.search.clone())
                    .child(div().id("next-stop").track_focus(&self.next).size(px(40.)))
            }
        }
        let (host, cx) = cx.add_window_view(|window, cx| {
            crate::input::bind_keys(cx);
            let home = cx.focus_handle();
            let next = cx.focus_handle().tab_stop(true);
            let link = crate::link::unlinked(cx);
            TabHost {
                search: cx.new(|cx| SearchBox::new(link, home.clone(), window, cx)),
                home,
                next,
            }
        });
        let search = host.read_with(cx, |h, _| h.search.clone());
        type_in(&search, "harbour", cx);
        answer(&search, cx);
        assert!(search.read_with(cx, |s, _| s.view.open));
        let tab = gpui::Keystroke::parse("tab").unwrap_or_else(|e| unreachable!("bad key: {e}"));
        cx.update(|window, cx| {
            let _ = window.dispatch_event(
                gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                    keystroke: tab.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }),
                cx,
            );
            let _ = window.dispatch_event(
                gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke: tab }),
                cx,
            );
        });
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();
        let (open, field_focused, next_focused) = cx.update(|window, cx| {
            (
                search.read(cx).view.open,
                search.read(cx).focused(window, cx),
                host.read(cx).next.is_focused(window),
            )
        });
        assert!(
            !open && !field_focused && next_focused,
            "Tab out must dismiss Search results and move focus \
             (open={open}, field_focused={field_focused}, next_focused={next_focused})"
        );
    }

    fn tiny_image() -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(1, 1),
        )]))
    }

    #[test]
    fn search_pictures_stay_bounded_protect_active_hits_and_retry_failures() {
        let mut cache = crate::covers::ImageCache::lru_count(MAX_PICTURES).immediate_retry();
        let active = Id::from_bytes([1; 16]);
        let evictable = Id::from_bytes([2; 16]);
        let failed = Id::from_bytes([250; 16]);
        let now = Instant::now();
        cache.set_protected_raw(std::collections::HashSet::from([active]));

        // Failed requests clear in_flight so a later search can retry.
        let g = cache
            .want(failed, THUMB_PX, now)
            .unwrap_or_else(|| unreachable!());
        assert!(cache.want(failed, THUMB_PX, now).is_none());
        let _ = cache.land(failed, THUMB_PX, g, Err(crate::net::NoArt::Failed), now);
        let g = cache
            .want(failed, THUMB_PX, now)
            .unwrap_or_else(|| unreachable!());
        let _ = cache.land(failed, THUMB_PX, g, Err(crate::net::NoArt::Missing), now);

        let g = cache
            .want(active, THUMB_PX, now)
            .unwrap_or_else(|| unreachable!());
        assert!(
            cache
                .land(active, THUMB_PX, g, Ok((tiny_image(), 4)), now)
                .evicted
                .is_empty()
        );
        let g = cache
            .want(evictable, THUMB_PX, now)
            .unwrap_or_else(|| unreachable!());
        assert!(
            cache
                .land(evictable, THUMB_PX, g, Ok((tiny_image(), 4)), now)
                .evicted
                .is_empty()
        );
        for i in 3..=(MAX_PICTURES + 5) {
            let id = Id::from_bytes([i as u8; 16]);
            let g = cache
                .want(id, THUMB_PX, now)
                .unwrap_or_else(|| unreachable!());
            let evicted = cache
                .land(id, THUMB_PX, g, Ok((tiny_image(), 4)), now)
                .evicted;
            if i > MAX_PICTURES {
                assert_eq!(evicted.len(), 1);
            }
        }
        assert_eq!(cache.len(), MAX_PICTURES);
        // Active hit stays cached even after more than MAX_PICTURES inserts.
        assert!(cache.get(active, THUMB_PX).is_some());
        assert!(cache.get(evictable, THUMB_PX).is_none());
        // Evicted art can be requested again on a later search.
        assert!(cache.want(evictable, THUMB_PX, now).is_some());
    }

    fn search_results(artists: &[(Id, &str)]) -> serde_json::Value {
        let artists: Vec<serde_json::Value> = artists
            .iter()
            .map(|(id, name)| {
                serde_json::json!({
                    "artistId": ritornel_contract::ArtistId::from(*id),
                    "name": name,
                    "albumCount": 1,
                    "trackCount": 1,
                    "portrait": false,
                })
            })
            .collect();
        serde_json::json!({
            "artists": artists,
            "albums": [],
            "tracks": [],
            "top": "artists",
            "libraryRevision": 1,
            "catalogRevision": 1,
        })
    }

    fn search_result(name: &str) -> serde_json::Value {
        search_results(&[(HARBOUR, name)])
    }

    type OpenedArtists = Rc<std::cell::RefCell<Vec<Id>>>;

    fn search_host(
        cx: &mut gpui::TestAppContext,
    ) -> (
        Entity<SearchBox>,
        Entity<Link>,
        OpenedArtists,
        &mut gpui::VisualTestContext,
    ) {
        cx.executor().allow_parking();
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let opened = Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorded = Rc::clone(&opened);
        let (host, cx) = cx.add_window_view(move |window, cx| {
            crate::input::bind_keys(cx);
            let home = cx.focus_handle();
            window.focus(&home, cx);
            let search = cx.new(|cx| SearchBox::new(followed.clone(), home.clone(), window, cx));
            let chosen = cx.subscribe(
                &search,
                move |host: &mut Host, _, event: &SearchEvent, _| {
                    host.chosen += 1;
                    if let SearchEvent::OpenArtist(id, _) = event {
                        recorded.borrow_mut().push(*id);
                    }
                },
            );
            Host {
                search,
                home,
                other: cx.focus_handle(),
                kept: 0,
                keys: Vec::new(),
                chosen: 0,
                _chosen: chosen,
            }
        });
        let search = host.read_with(cx, |host, _| host.search.clone());
        (search, link, opened, cx)
    }

    #[gpui::test]
    fn reconnect_retries_open_query_and_ignores_late_old_session_answer(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::places::tests::{Answers, Gate, hub, scripted, until};

        let (search, link, _, cx) = search_host(cx);

        // Search while disconnected: after settle, the open query fails.
        type_in(&search, "harbour", cx);
        cx.executor().advance_clock(SETTLE);
        cx.run_until_parked();
        assert!(search.read_with(cx, |s, _| s.view.open && s.view.failed));

        // Reconnect: the open query is retried without another edit.
        let answers = Answers::default();
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(("library.search".into(), Ok(search_result("Harbour"))));
        let (net1, asked1) = hub(Vec::new(), answers);
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net1))));
        until(cx, "retried open query after reconnect", |cx| {
            asked1.of("library.search").len() == 1
                && search.read_with(cx, |s, _| {
                    s.view.settled && !s.view.failed && s.view.hits.len() == 1
                })
        });

        // Start a search whose response from the old session is held until
        // after a reconnect; the late old-session response must be ignored.
        let old_answers = Answers::default();
        old_answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back((
                "library.search".into(),
                Ok(search_result("Stale Old Session")),
            ));
        let gate = Gate::on("library.search", 0);
        let (old_client, old_asked) = scripted(old_answers, Some(&gate));
        let old_net = crate::net::Net::test_session(
            Arc::clone(&old_client),
            ritornel_contract::ServerRole::Hub,
        );
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(old_net))));
        until(cx, "old session search in flight", |_| {
            old_asked.of("library.search").len() == 1
        });

        // Disconnect and reconnect to a fresh session answering "Fresh Session".
        let answers2 = Answers::default();
        answers2
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(("library.search".into(), Ok(search_result("Fresh Session"))));
        let (net2, _) = hub(Vec::new(), answers2);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Away);
            cx.emit(LinkEvent::Connected(Arc::new(net2)));
        });
        until(cx, "fresh session answered", |cx| {
            search.read_with(cx, |s, _| {
                s.view.settled
                    && matches!(
                        s.view.hits.first(),
                        Some(Hit::Artist(row)) if row.name.as_deref() == Some("Fresh Session")
                    )
            })
        });
        gate.release_and_flush(&old_client, cx);
        search.read_with(cx, |s, _| {
            assert!(matches!(
                s.view.hits.first(),
                Some(Hit::Artist(row)) if row.name.as_deref() == Some("Fresh Session")
            ));
        });
    }

    #[gpui::test]
    fn hub_return_retries_open_query_and_ignores_late_answer(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, Gate, scripted, until};

        let (search, link, _, cx) = search_host(cx);
        let answers = Answers::default();
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([
                (
                    "library.search".into(),
                    Err(ritornel_contract::RpcError::new(
                        ritornel_contract::ErrorCode::Unavailable,
                        "hub away",
                    )),
                ),
                ("library.search".into(), Ok(search_result("Harbour Back"))),
                (
                    "library.search".into(),
                    Ok(search_result("Stale Before Hub Return")),
                ),
                (
                    "library.search".into(),
                    Ok(search_result("Fresh After Hub Return")),
                ),
            ]);
        let gate = Gate::on("library.search", 2);
        let (client, asked) = scripted(answers, Some(&gate));

        // Connected to a satellite whose hub is away.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client),
                false,
            ))));
        });
        type_in(&search, "harbour", cx);
        cx.executor().advance_clock(SETTLE);
        until(cx, "search failed while hub away", |cx| {
            asked.of("library.search").len() == 1
                && search.read_with(cx, |s, _| s.view.open && s.view.failed)
        });

        // Hub returns within the same local session.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Restated(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client),
                true,
            ))));
        });
        until(cx, "retried open query when hub returned", |cx| {
            asked.of("library.search").len() == 2
                && search.read_with(cx, |s, _| {
                    s.view.settled
                        && !s.view.failed
                        && matches!(
                            s.view.hits.first(),
                            Some(Hit::Artist(row)) if row.name.as_deref() == Some("Harbour Back")
                        )
                })
        });

        // Start another search whose reply is held across a hub drop and return.
        type_in(&search, "north", cx);
        cx.executor().advance_clock(SETTLE);
        until(cx, "in-flight search started before hub drop", |_| {
            asked.of("library.search").len() == 3
        });
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Restated(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client),
                false,
            ))));
            cx.emit(LinkEvent::Restated(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client),
                true,
            ))));
        });
        until(cx, "fresh search landed after hub return", |cx| {
            asked.of("library.search").len() == 4
                && search.read_with(cx, |s, _| {
                    s.view.settled
                        && matches!(
                            s.view.hits.first(),
                            Some(Hit::Artist(row))
                                if row.name.as_deref() == Some("Fresh After Hub Return")
                        )
                })
        });
        gate.release_and_flush(&client, cx);
        search.read_with(cx, |s, _| {
            assert!(matches!(
                s.view.hits.first(),
                Some(Hit::Artist(row)) if row.name.as_deref() == Some("Fresh After Hub Return")
            ));
        });
    }

    /// The results that are on screen are read again, and what the server had no
    /// picture for is asked for again.
    #[gpui::test]
    fn artwork_refreshes_an_open_search(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, scripted, until};

        let (search, link, _, cx) = search_host(cx);
        let answers = Answers::default();
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([
                ("library.search".into(), Ok(search_result("Before"))),
                ("library.search".into(), Ok(search_result("After"))),
            ]);
        let (client, asked) = scripted(answers, None);
        let net = Arc::new(crate::net::Net::satellite(client, true));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(net)));
        let artwork = || {
            LinkEvent::Server(Event::Library(ritornel_contract::LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![ritornel_contract::LibraryChange::Artwork],
            }))
        };
        // Nothing is open yet.
        link.update(cx, |_, cx| cx.emit(artwork()));
        type_in(&search, "harbour", cx);
        cx.executor().advance_clock(SETTLE);
        let shows = |name: &'static str, cx: &mut gpui::VisualTestContext| {
            until(cx, name, |cx| {
                search.read_with(cx, |search, _| {
                    let first = search.view.hits.first();
                    matches!(first, Some(Hit::Artist(row)) if row.name.as_deref() == Some(name))
                })
            });
        };
        shows("Before", cx);
        assert_eq!(asked.of("library.search").len(), 1);
        link.update(cx, |_, cx| cx.emit(artwork()));
        shows("After", cx);
        assert_eq!(asked.of("library.search").len(), 2);
    }

    #[gpui::test]
    fn hub_return_preserves_selection_and_pending_enter(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, Gate, scripted, until};

        let first = Id::from_bytes([1; 16]);
        let second = Id::from_bytes([2; 16]);
        let third = Id::from_bytes([3; 16]);

        // 1. Highlight stays on the same result by ID across a refresh, and
        //    pressing Enter while a refresh is in flight still opens the
        //    highlighted visible row rather than jumping to index 0.
        let (search, link, opened, cx) = search_host(cx);
        let answers = Answers::default();
        answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([
                (
                    "library.search".into(),
                    Ok(search_results(&[(first, "First"), (second, "Second")])),
                ),
                (
                    "library.search".into(),
                    Ok(search_results(&[
                        (third, "New Top"),
                        (first, "First"),
                        (second, "Second"),
                    ])),
                ),
                (
                    "library.search".into(),
                    Err(ritornel_contract::RpcError::new(
                        ritornel_contract::ErrorCode::Unavailable,
                        "hub briefly away again",
                    )),
                ),
                (
                    "library.search".into(),
                    Ok(search_results(&[(first, "First"), (second, "Second")])),
                ),
            ]);
        let hold_second_refresh = Gate::on("library.search", 3);
        let (client, asked) = scripted(answers, Some(&hold_second_refresh));
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client),
                true,
            ))));
        });
        type_in(&search, "harbour", cx);
        cx.executor().advance_clock(SETTLE);
        until(cx, "initial two hits landed", |cx| {
            asked.of("library.search").len() == 1
                && search.read_with(cx, |s, _| s.view.settled && s.view.hits.len() == 2)
        });
        search.update(cx, |s, cx| s.move_by(1, cx));
        assert_eq!(search.read_with(cx, |s, _| s.view.selected), 1);

        // Hub returns with a new top result: highlight follows `second` to index 2.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Restated(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client),
                false,
            ))));
            cx.emit(LinkEvent::Restated(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client),
                true,
            ))));
        });
        until(cx, "refreshed hits preserved selection by id", |cx| {
            asked.of("library.search").len() == 2
                && search.read_with(cx, |s, _| s.view.hits.len() == 3)
        });
        assert_eq!(search.read_with(cx, |s, _| s.view.selected), 2);

        // A failed background refresh keeps the visible hits and highlight intact.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Restated(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client),
                false,
            ))));
            cx.emit(LinkEvent::Restated(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client),
                true,
            ))));
        });
        until(cx, "failed background refresh answered", |_| {
            asked.of("library.search").len() == 3
        });
        crate::net::rt().block_on(async {
            let _ = client.unsubscribe(&[]).await;
        });
        cx.run_until_parked();
        search.read_with(cx, |s, _| {
            assert!(!s.view.failed && s.view.settled && s.view.hits.len() == 3);
            assert_eq!(s.view.selected, 2);
        });

        // Hub returns again and the refresh is held in flight: pressing Enter
        // before it lands still opens `second`, not `third` (index 0).
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Restated(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client),
                false,
            ))));
            cx.emit(LinkEvent::Restated(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client),
                true,
            ))));
        });
        until(cx, "held refresh started", |_| {
            asked.of("library.search").len() == 4
        });
        search.update_in(cx, |s, window, cx| s.enter(window, cx));
        assert_eq!(opened.borrow().as_slice(), &[second]);
        hold_second_refresh.release_and_flush(&client, cx);

        // 2. Pressing Enter while a search is still in flight survives a hub
        //    return and opens the result once the retry answers.
        let answers2 = Answers::default();
        answers2
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([
                (
                    "library.search".into(),
                    Ok(search_results(&[(first, "Stale")])),
                ),
                (
                    "library.search".into(),
                    Ok(search_results(&[(second, "Chosen")])),
                ),
            ]);
        let hold_first = Gate::on("library.search", 0);
        let (client2, asked2) = scripted(answers2, Some(&hold_first));
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client2),
                true,
            ))));
        });
        type_in(&search, "chosen", cx);
        search.update_in(cx, |s, window, cx| s.enter(window, cx));
        until(cx, "enter dispatched initial search", |_| {
            asked2.of("library.search").len() == 1
        });
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Restated(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client2),
                false,
            ))));
            cx.emit(LinkEvent::Restated(Arc::new(crate::net::Net::satellite(
                Arc::clone(&client2),
                true,
            ))));
        });
        until(cx, "pending enter opened retried result", |cx| {
            asked2.of("library.search").len() == 2
                && opened.borrow().as_slice() == [second, second]
                && search.read_with(cx, |s, _| !s.view.open)
        });
        hold_first.release_and_flush(&client2, cx);
        assert_eq!(opened.borrow().as_slice(), &[second, second]);
    }

    #[gpui::test]
    fn blur_during_ime_preedit_clears_search_without_opening_dropdown(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::EntityInputHandler as _;

        struct BlurHost {
            search: gpui::Entity<SearchBox>,
            home: FocusHandle,
            other: FocusHandle,
        }
        impl Render for BlurHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .track_focus(&self.home)
                    .size_full()
                    .child(self.search.clone())
                    .child(div().id("other").track_focus(&self.other).size(px(40.)))
            }
        }
        let (host, cx) = cx.add_window_view(|window, cx| {
            let home = cx.focus_handle();
            let other = cx.focus_handle();
            let link = crate::link::unlinked(cx);
            BlurHost {
                search: cx.new(|cx| SearchBox::new(link, home.clone(), window, cx)),
                home,
                other,
            }
        });
        assert!(cx.refresh().is_ok());

        let (search, other) = host.read_with(cx, |h, _| (h.search.clone(), h.other.clone()));
        let field = search.read_with(cx, |s, _| s.field.clone());
        search.update_in(cx, |search, window, cx| search.find(window, cx));
        field.update_in(cx, |field, window, cx| {
            field.replace_and_mark_text_in_range(None, "ni", None, window, cx);
            assert_eq!(field.text().as_ref(), "ni");
        });
        assert!(!search.read_with(cx, |s, _| s.view.open));

        // Blurring SearchBox mid-preedit must clear the field and keep the dropdown closed.
        cx.update(|window, cx| window.focus(&other, cx));
        assert!(cx.refresh().is_ok());
        assert!(!search.read_with(cx, |s, _| s.view.open));
        assert!(search.read_with(cx, |s, _| s.asking.is_none()));
        assert_eq!(field.read_with(cx, |f, _| f.text().clone()), "");
        assert_eq!(
            field.update_in(cx, |f, window, cx| f.marked_text_range(window, cx)),
            None
        );
    }
}
