//! History: listening across time ("History tab and Lean back" in
//! docs/internals/desktop.md).
//!
//! Uses the shared Library header (`library_header.rs`) with History's title,
//! facts and time chip row. Under it sits the all-music river in shades of the
//! app's accent (oldest darkest), followed by the music lists (Artists, Albums,
//! Songs) and the time list one step finer (Years at all time, Months in a year).

pub(crate) mod flow;
mod river;
mod views;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext, Bounds, Context, Entity, EventEmitter, IntoElement, Keystroke,
    ParentElement, Pixels, Render, SharedString, Styled, Subscription, Task, Window, div, px,
};
use ritornel_contract::methods::{
    HistoryAlbums, HistoryArtists, HistorySongs, HistorySpanCall, HistoryStreamCall,
};
use ritornel_contract::{
    AlbumTile, Event, HeardAlbum, HeardArtist, HeardListParams, HeardOrder, HeardSong, HistorySpan,
    HistorySpanParams, Id, LibraryChange, NoParams, SpanGranularity,
};
use ritornel_ui::{ScrollState, ScrollView};

use self::flow::{CalendarStream, Feel, RiverPalette, Spring, step_year, year_scope};
use self::river::{RiverHover, river};
use crate::covers::ImageCache;
use crate::library_header::{COLLAPSE, Header, STRIP, TERMS, header_height};
use crate::link::{Link, LinkEvent};
use crate::net::{Net, no_library};
use crate::problem::Problem;
use crate::theme;
use crate::wall::{gutter as wall_gutter, viewport_of};

/// Debounce before refreshing History after incoming plays or library changes settle.
const SETTLE: Duration = Duration::from_secs(2);
/// Collapsed music list row count.
pub(super) const COLLAPSED_LIMIT: u32 = 6;
/// Maximum expanded music list row count.
pub(super) const EXPANDED_LIMIT: u32 = 60;
/// Pixel size requested for 48pt Retina row thumbnails.
pub(super) const THUMB_PX: u32 = 96;
/// Maximum thumbnails cached on the History page (up to three expanded 60-row lists).
const MAX_THUMBS: usize = 200;
/// Maximum cached `(when, sort)` view snapshots kept for instant Back/Forward restoration.
const MAX_CACHED_VIEWS: usize = 16;

/// What music a History page is narrowed to (all music in this step).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum HistoryWhat {
    #[default]
    All,
}

/// Which time period a History page is narrowed to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum HistoryWhen {
    #[default]
    AllTime,
    Year(i32),
}

impl HistoryWhen {
    pub(crate) fn year(self) -> Option<i32> {
        match self {
            Self::AllTime => None,
            Self::Year(y) => Some(y),
        }
    }
}

/// Shared sort order across the music lists on History.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum HistorySort {
    #[default]
    MostPlayed,
    MostDays,
}

impl HistorySort {
    fn heard_order(self) -> HeardOrder {
        match self {
            Self::MostPlayed => HeardOrder::Plays,
            Self::MostDays => HeardOrder::Days,
        }
    }
}

/// Which of the three music lists are expanded to up to 60 rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExpandedLists {
    pub artists: bool,
    pub albums: bool,
    pub songs: bool,
}

impl ExpandedLists {
    fn get(self, kind: ListKind) -> bool {
        match kind {
            ListKind::Artists => self.artists,
            ListKind::Albums => self.albums,
            ListKind::Songs => self.songs,
        }
    }

    fn toggle(&mut self, kind: ListKind) -> bool {
        let slot = match kind {
            ListKind::Artists => &mut self.artists,
            ListKind::Albums => &mut self.albums,
            ListKind::Songs => &mut self.songs,
        };
        *slot = !*slot;
        *slot
    }

    fn limit(self, kind: ListKind) -> u32 {
        if self.get(kind) {
            EXPANDED_LIMIT
        } else {
            COLLAPSED_LIMIT
        }
    }
}

/// Which music list on History is being expanded or updated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ListKind {
    Artists,
    Albums,
    Songs,
}

/// One navigable visit inside History, kept on Shell's Back/Forward stack.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HistoryVisit {
    pub what: HistoryWhat,
    pub when: HistoryWhen,
    pub sort: HistorySort,
    pub expanded: ExpandedLists,
    /// Saved vertical scroll position for Back/Forward restoration.
    pub top: f32,
}

/// Outward navigation emitted by [`HistoryPage`] to [`crate::shell::Shell`].
#[derive(Clone, Debug)]
pub(crate) enum HistoryEvent {
    /// Moved to a new `{what, when}` visit, carrying the outgoing visit state.
    Visit {
        next: HistoryVisit,
        prev: HistoryVisit,
    },
    /// Synchronizes the current Shell visit in place without pushing a Back entry.
    Sync(HistoryVisit),
    /// Opened a library artist's page.
    OpenArtist(Id, SharedString),
    /// Opened a library album's page.
    OpenAlbum(AlbumTile),
}

impl EventEmitter<HistoryEvent> for HistoryPage {}

/// One slice of a ranked History music list.
pub(super) struct ListSlice<T> {
    pub items: Vec<T>,
    pub total: u64,
    pub loaded_limit: u32,
}

impl<T> Default for ListSlice<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            total: 0,
            loaded_limit: 0,
        }
    }
}

/// Loaded river and active-year timeline for all music.
struct StreamData {
    calendar: Option<Arc<CalendarStream>>,
    active_years: Vec<i32>,
}

/// Loaded totals, music lists, and time buckets for one `(when, sort)`.
pub(super) struct ViewSnapshot {
    pub when: HistoryWhen,
    pub sort: HistorySort,
    pub span: HistorySpan,
    pub artists: ListSlice<HeardArtist>,
    pub albums: ListSlice<HeardAlbum>,
    pub songs: ListSlice<HeardSong>,
}

pub(crate) struct HistoryPage {
    net: Option<Arc<Net>>,
    stream: Option<StreamData>,
    view: Option<Arc<ViewSnapshot>>,
    cache: Vec<Arc<ViewSnapshot>>,
    problem: Option<Problem>,
    unheld: bool,
    revision: u64,
    stream_epoch: u64,
    view_epoch: u64,
    freshness: crate::stage::Freshness,
    reading_stream: Option<Task<()>>,
    reading_view: Option<Task<()>>,
    expanding: [Option<Task<()>>; 3],
    quiet: Option<Task<()>>,
    pub(super) what: HistoryWhat,
    pub(super) when: HistoryWhen,
    pub(super) sort: HistorySort,
    pub(super) expanded: ExpandedLists,
    column: Spring,
    open: Spring,
    hover: Option<RiverHover>,
    river_bounds: Rc<Cell<Bounds<Pixels>>>,
    pending_top: Option<(f32, u8)>,
    pub(super) thumbs: ImageCache,
    pub(crate) scroll: Entity<ScrollState>,
    link: Entity<Link>,
    _subs: [Subscription; 2],
}

impl HistoryPage {
    /// Creates a dormant page held by [`crate::shell::Shell`] that loads on first display.
    pub(crate) fn new_dormant(link: &Entity<Link>, cx: &mut Context<Self>) -> Self {
        let followed = cx.subscribe(
            link,
            |page: &mut Self, _, event: &LinkEvent, cx| match event {
                LinkEvent::Connected(net) => {
                    page.net = Some(Arc::clone(net));
                    page.revision = 0;
                    page.cache.clear();
                    page.quiet = None;
                    page.cancel_expands();
                    page.thumbs.reset_session();
                    if page.freshness.heard(false).is_some() {
                        page.load_all(cx);
                    }
                }
                LinkEvent::Restated(net) => {
                    page.net = Some(Arc::clone(net));
                    page.revision = 0;
                    page.cache.clear();
                    page.quiet = None;
                    page.cancel_expands();
                    page.thumbs.reset_retries();
                    if page.freshness.heard(false).is_some() {
                        page.load_all(cx);
                    }
                }
                LinkEvent::Away => {
                    page.net = None;
                    page.reading_stream = None;
                    page.reading_view = None;
                    page.cancel_expands();
                    page.quiet = None;
                    page.thumbs.drain(None, cx);
                    if let Some(problem) = &mut page.problem {
                        problem.retrying = false;
                    }
                    cx.notify();
                }
                LinkEvent::Server(Event::Library(event))
                    if event.library_revision > page.revision
                        && event
                            .changed
                            .iter()
                            .any(|change| *change != LibraryChange::Ratings)
                        && page.freshness.heard(true).is_some() =>
                {
                    page.quiet = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(SETTLE).await;
                        this.update(cx, |page, cx| {
                            if page.freshness.heard(true).is_some() {
                                page.load_all(cx);
                            }
                        })
                        .ok();
                    }));
                }
                _ => {}
            },
        );
        let scroll = cx.new(|_| ScrollState::new());
        let scrolled = cx.observe(&scroll, |_, _, cx| cx.notify());
        let mut freshness = crate::stage::Freshness::default();
        freshness.shown(false);
        let _ = freshness.heard(false);
        Self {
            net: link.read(cx).net(),
            stream: None,
            view: None,
            cache: Vec::new(),
            problem: None,
            unheld: false,
            revision: 0,
            stream_epoch: 0,
            view_epoch: 0,
            freshness,
            reading_stream: None,
            reading_view: None,
            expanding: [None, None, None],
            quiet: None,
            what: HistoryWhat::All,
            when: HistoryWhen::AllTime,
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            column: Spring::settled(0.),
            open: Spring::settled(0.),
            hover: None,
            river_bounds: Rc::new(Cell::new(Bounds::default())),
            pending_top: None,
            thumbs: ImageCache::prune_over(MAX_THUMBS),
            scroll,
            link: link.clone(),
            _subs: [followed, scrolled],
        }
    }

    pub(crate) fn seen(&mut self, seen: bool, cx: &mut Context<Self>) {
        if !seen {
            self.hover = None;
            self.scroll.update(cx, |scroll, _| scroll.settle());
        }
        if self.freshness.shown(seen).is_some() {
            self.load_all(cx);
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.view.is_some()
            || self.stream.is_some()
            || self.problem.is_some()
            || self.unheld
            || self.net.is_none()
    }

    /// Snapshots the current History visit state (including live scroll position).
    pub(crate) fn visit(&self, cx: &gpui::App) -> HistoryVisit {
        HistoryVisit {
            what: self.what.clone(),
            when: self.when,
            sort: self.sort,
            expanded: self.expanded,
            top: self
                .pending_top
                .map_or_else(|| self.scroll.read(cx).top(), |(top, _)| top),
        }
    }

    /// Clears loaded data when switching to a different library or hub.
    pub(crate) fn reset(&mut self, cx: &mut Context<Self>) {
        self.stream = None;
        self.view = None;
        self.cache.clear();
        self.problem = None;
        self.unheld = false;
        self.revision = 0;
        self.reading_stream = None;
        self.reading_view = None;
        self.cancel_expands();
        self.quiet = None;
        self.what = HistoryWhat::All;
        self.when = HistoryWhen::AllTime;
        self.sort = HistorySort::MostPlayed;
        self.expanded = ExpandedLists::default();
        self.column.snap(0.);
        self.open.snap(0.);
        self.hover = None;
        self.pending_top = None;
        self.thumbs.reset_session();
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        cx.notify();
    }

    /// Restores a visit from Back/Forward, tab switch, or parked navigation.
    pub(crate) fn restore(&mut self, visit: &HistoryVisit, cx: &mut Context<Self>) {
        self.hover = None;
        self.what = visit.what.clone();
        self.when = visit.when;
        self.sort = visit.sort;
        self.expanded = visit.expanded;
        self.aim_river(self.when);

        let top = visit.top.max(0.);
        if top <= 0. {
            self.pending_top = None;
            self.scroll.update(cx, |s, _| s.shift(-s.top()));
        } else {
            self.pending_top = Some((top, 3));
        }

        if let Some(cached) = self.find_cached(self.when, self.sort) {
            self.view = Some(Arc::clone(&cached));
            self.problem = None;
            let need_expand = [ListKind::Artists, ListKind::Albums, ListKind::Songs]
                .into_iter()
                .filter(|&k| self.expanded.get(k) && self.loaded_limit(&cached, k) < EXPANDED_LIMIT)
                .collect::<Vec<_>>();
            for kind in need_expand {
                self.load_expanded(kind, cx);
            }
        } else if self.stream.is_some() {
            self.load_view(cx);
        }
        cx.notify();
    }

    /// Handles keyboard input on History (scrolling keys).
    pub(crate) fn key(&mut self, keys: &Keystroke, cx: &mut Context<Self>) -> bool {
        self.scroll.update(cx, |s, cx| s.scroll_key(keys, cx))
    }

    #[cfg(test)]
    pub(crate) fn set_pending_top(&mut self, top: f32) {
        self.pending_top = Some((top, 1));
    }

    pub(super) fn choose_when(&mut self, next_when: HistoryWhen, cx: &mut Context<Self>) {
        self.hover = None;
        if self.when == next_when {
            cx.notify();
            return;
        }
        let prev = self.visit(cx);
        self.when = next_when;
        self.expanded = ExpandedLists::default();
        self.aim_river(next_when);
        self.pending_top = None;
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        let next = HistoryVisit {
            what: self.what.clone(),
            when: self.when,
            sort: self.sort,
            expanded: self.expanded,
            top: 0.,
        };
        if let Some(cached) = self.find_cached(self.when, self.sort) {
            self.view = Some(cached);
            self.problem = None;
            self.reading_view = None;
            self.cancel_expands();
        } else {
            self.load_view(cx);
        }
        cx.emit(HistoryEvent::Visit { next, prev });
        cx.notify();
    }

    pub(super) fn step_when(&mut self, dir: i32, cx: &mut Context<Self>) {
        let HistoryWhen::Year(current) = self.when else {
            return;
        };
        let active = self.active_years();
        if let Some(target) = step_year(active, current, dir) {
            self.choose_when(HistoryWhen::Year(target), cx);
        }
    }

    pub(super) fn set_sort(&mut self, sort: HistorySort, cx: &mut Context<Self>) {
        if self.sort == sort {
            return;
        }
        self.sort = sort;
        cx.emit(HistoryEvent::Sync(self.visit(cx)));
        if let Some(cached) = self.find_cached(self.when, self.sort) {
            self.view = Some(Arc::clone(&cached));
            self.problem = None;
            self.reading_view = None;
            self.cancel_expands();
            for kind in [ListKind::Artists, ListKind::Albums, ListKind::Songs] {
                if self.expanded.get(kind) && self.loaded_limit(&cached, kind) < EXPANDED_LIMIT {
                    self.load_expanded(kind, cx);
                }
            }
        } else {
            self.load_view(cx);
        }
        cx.notify();
    }

    pub(super) fn toggle_expand(&mut self, kind: ListKind, cx: &mut Context<Self>) {
        let now_expanded = self.expanded.toggle(kind);
        cx.emit(HistoryEvent::Sync(self.visit(cx)));
        if now_expanded
            && let Some(view) = &self.view
            && view.when == self.when
            && view.sort == self.sort
            && self.loaded_limit(view, kind) < EXPANDED_LIMIT
        {
            self.load_expanded(kind, cx);
        }
        cx.notify();
    }

    fn loaded_limit(&self, view: &ViewSnapshot, kind: ListKind) -> u32 {
        match kind {
            ListKind::Artists => view.artists.loaded_limit,
            ListKind::Albums => view.albums.loaded_limit,
            ListKind::Songs => view.songs.loaded_limit,
        }
    }

    fn cancel_expands(&mut self) {
        for slot in &mut self.expanding {
            *slot = None;
        }
    }

    fn calendar(&self) -> Option<&Arc<CalendarStream>> {
        self.stream.as_ref()?.calendar.as_ref()
    }

    fn active_years(&self) -> &[i32] {
        self.stream
            .as_ref()
            .map_or(&[], |data| data.active_years.as_slice())
    }

    fn aim_river(&mut self, when: HistoryWhen) {
        let now = Instant::now();
        let still = crate::platform::reduce_motion();
        match when {
            HistoryWhen::Year(year) => {
                if let Some(idx) = self.calendar().and_then(|cal| cal.year_index(year)) {
                    if self.open.value() <= 0.05 {
                        self.column.snap(idx as f32);
                    } else {
                        self.column.aim(idx as f32, still, now);
                    }
                    self.open.aim(1., still, now);
                } else {
                    self.open.aim(0., still, now);
                }
            }
            HistoryWhen::AllTime => {
                self.open.aim(0., still, now);
            }
        }
    }

    fn set_hover(&mut self, hover: Option<RiverHover>, cx: &mut Context<Self>) {
        if self.hover != hover {
            self.hover = hover;
            cx.notify();
        }
    }

    fn find_cached(&self, when: HistoryWhen, sort: HistorySort) -> Option<Arc<ViewSnapshot>> {
        self.cache
            .iter()
            .find(|v| v.when == when && v.sort == sort)
            .cloned()
    }

    fn store_cached(&mut self, snapshot: Arc<ViewSnapshot>) {
        self.cache
            .retain(|v| !(v.when == snapshot.when && v.sort == snapshot.sort));
        self.cache.push(snapshot);
        if self.cache.len() > MAX_CACHED_VIEWS {
            self.cache.remove(0);
        }
    }

    fn load_all(&mut self, cx: &mut Context<Self>) {
        let Some(net) = &self.net else { return };
        if let Some(problem) = &mut self.problem {
            problem.retrying = true;
            cx.notify();
        }
        self.stream_epoch = self.stream_epoch.wrapping_add(1);
        let epoch = self.stream_epoch;
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<HistoryStreamCall>(&NoParams {}).await });
        self.reading_stream = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            this.update(cx, |page, cx| {
                if page.stream_epoch != epoch {
                    return;
                }
                page.reading_stream = None;
                match answer {
                    Ok(Ok(stream)) => {
                        page.revision = page.revision.max(stream.library_revision);
                        let calendar = CalendarStream::from_stream(&stream).map(Arc::new);
                        let active_years = calendar
                            .as_ref()
                            .map_or_else(Vec::new, |cal| cal.active_years());
                        page.stream = Some(StreamData {
                            calendar,
                            active_years,
                        });
                        page.unheld = false;
                        page.problem = None;
                        if page.stream.as_ref().is_some_and(|s| s.calendar.is_none())
                            && page.when != HistoryWhen::AllTime
                        {
                            page.when = HistoryWhen::AllTime;
                            cx.emit(HistoryEvent::Sync(page.visit(cx)));
                        }
                        page.aim_river(page.when);
                    }
                    Ok(Err(error)) if no_library(&error) => {
                        page.stream = None;
                        page.view = None;
                        page.cache.clear();
                        page.problem = None;
                        page.unheld = true;
                        page.reading_view = None;
                        page.cancel_expands();
                    }
                    Ok(Err(error)) => page.unreadable(error.to_string(), true),
                    Err(error) => page.unreadable(error.to_string(), true),
                }
                cx.notify();
            })
            .ok();
        }));
        self.load_view(cx);
    }

    fn load_view(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone() else { return };
        self.view_epoch = self.view_epoch.wrapping_add(1);
        let epoch = self.view_epoch;
        self.cancel_expands();
        let when = self.when;
        let sort = self.sort;
        let artists_limit = self.expanded.limit(ListKind::Artists);
        let albums_limit = self.expanded.limit(ListKind::Albums);
        let songs_limit = self.expanded.limit(ListKind::Songs);
        let scope = when.year().map(year_scope);
        let by = match when {
            HistoryWhen::AllTime => SpanGranularity::Year,
            HistoryWhen::Year(_) => SpanGranularity::Day,
        };
        let order = Some(sort.heard_order());
        let client = Arc::clone(&net.client);
        let read = net.rt().spawn(async move {
            let span_p = HistorySpanParams {
                scope: scope.clone(),
                by,
            };
            let artists_p = HeardListParams {
                order,
                limit: Some(artists_limit),
                offset: None,
                scope: scope.clone(),
            };
            let albums_p = HeardListParams {
                order,
                limit: Some(albums_limit),
                offset: None,
                scope: scope.clone(),
            };
            let songs_p = HeardListParams {
                order,
                limit: Some(songs_limit),
                offset: None,
                scope,
            };
            tokio::join!(
                client.call::<HistorySpanCall>(&span_p),
                client.call::<HistoryArtists>(&artists_p),
                client.call::<HistoryAlbums>(&albums_p),
                client.call::<HistorySongs>(&songs_p),
            )
        });
        self.reading_view = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            this.update(cx, |page, cx| {
                if page.view_epoch != epoch {
                    return;
                }
                page.reading_view = None;
                match answer {
                    Ok((Ok(span), artists, albums, songs)) => {
                        let rev = span.library_revision;
                        if rev > page.revision {
                            page.cache.clear();
                            page.revision = rev;
                        }
                        if when == HistoryWhen::AllTime
                            && let Some(stream) = &mut page.stream
                            && stream.active_years.is_empty()
                        {
                            stream.active_years = span
                                .buckets
                                .iter()
                                .filter(|b| b.plays > 0)
                                .filter_map(|b| b.period.parse::<i32>().ok())
                                .collect();
                        }
                        let artists_slice =
                            artists.ok().map_or_else(ListSlice::default, |r| ListSlice {
                                items: r.artists,
                                total: r.total,
                                loaded_limit: artists_limit,
                            });
                        let albums_slice =
                            albums.ok().map_or_else(ListSlice::default, |r| ListSlice {
                                items: r.albums,
                                total: r.total,
                                loaded_limit: albums_limit,
                            });
                        let songs_slice =
                            songs.ok().map_or_else(ListSlice::default, |r| ListSlice {
                                items: r.songs,
                                total: r.total,
                                loaded_limit: songs_limit,
                            });
                        let snapshot = Arc::new(ViewSnapshot {
                            when,
                            sort,
                            span,
                            artists: artists_slice,
                            albums: albums_slice,
                            songs: songs_slice,
                        });
                        page.store_cached(Arc::clone(&snapshot));
                        page.view = Some(snapshot);
                        page.problem = None;
                        page.unheld = false;
                    }
                    Ok((Err(error), _, _, _)) if no_library(&error) => {
                        page.stream = None;
                        page.view = None;
                        page.cache.clear();
                        page.problem = None;
                        page.unheld = true;
                    }
                    Ok((Err(error), _, _, _)) => page.unreadable(error.to_string(), false),
                    Err(error) => page.unreadable(error.to_string(), false),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn set_expand_task(&mut self, kind: ListKind, task: Option<Task<()>>) {
        if let Some(slot) = self.expanding.get_mut(kind as usize) {
            *slot = task;
        }
    }

    fn load_expanded(&mut self, kind: ListKind, cx: &mut Context<Self>) {
        let Some(net) = &self.net else { return };
        let epoch = self.view_epoch;
        let when = self.when;
        let sort = self.sort;
        let params = HeardListParams {
            order: Some(sort.heard_order()),
            limit: Some(EXPANDED_LIMIT),
            offset: None,
            scope: when.year().map(year_scope),
        };
        let client = Arc::clone(&net.client);
        match kind {
            ListKind::Artists => {
                let read = net
                    .rt()
                    .spawn(async move { client.call::<HistoryArtists>(&params).await });
                let task = cx.spawn(async move |this, cx| {
                    if let Ok(Ok(res)) = read.await {
                        let _ = this.update(cx, |page, cx| {
                            page.set_expand_task(kind, None);
                            if page.view_epoch != epoch {
                                return;
                            }
                            page.apply_expanded(when, sort, |snap| {
                                snap.artists = ListSlice {
                                    items: res.artists,
                                    total: res.total,
                                    loaded_limit: EXPANDED_LIMIT,
                                };
                            });
                            cx.notify();
                        });
                    }
                });
                self.set_expand_task(kind, Some(task));
            }
            ListKind::Albums => {
                let read = net
                    .rt()
                    .spawn(async move { client.call::<HistoryAlbums>(&params).await });
                let task = cx.spawn(async move |this, cx| {
                    if let Ok(Ok(res)) = read.await {
                        let _ = this.update(cx, |page, cx| {
                            page.set_expand_task(kind, None);
                            if page.view_epoch != epoch {
                                return;
                            }
                            page.apply_expanded(when, sort, |snap| {
                                snap.albums = ListSlice {
                                    items: res.albums,
                                    total: res.total,
                                    loaded_limit: EXPANDED_LIMIT,
                                };
                            });
                            cx.notify();
                        });
                    }
                });
                self.set_expand_task(kind, Some(task));
            }
            ListKind::Songs => {
                let read = net
                    .rt()
                    .spawn(async move { client.call::<HistorySongs>(&params).await });
                let task = cx.spawn(async move |this, cx| {
                    if let Ok(Ok(res)) = read.await {
                        let _ = this.update(cx, |page, cx| {
                            page.set_expand_task(kind, None);
                            if page.view_epoch != epoch {
                                return;
                            }
                            page.apply_expanded(when, sort, |snap| {
                                snap.songs = ListSlice {
                                    items: res.songs,
                                    total: res.total,
                                    loaded_limit: EXPANDED_LIMIT,
                                };
                            });
                            cx.notify();
                        });
                    }
                });
                self.set_expand_task(kind, Some(task));
            }
        }
    }

    fn apply_expanded(
        &mut self,
        when: HistoryWhen,
        sort: HistorySort,
        update: impl FnOnce(&mut ViewSnapshot),
    ) {
        let Some(current) = self.view.as_ref() else {
            return;
        };
        if current.when != when || current.sort != sort {
            return;
        }
        let mut next = ViewSnapshot {
            when: current.when,
            sort: current.sort,
            span: current.span.clone(),
            artists: ListSlice {
                items: current.artists.items.clone(),
                total: current.artists.total,
                loaded_limit: current.artists.loaded_limit,
            },
            albums: ListSlice {
                items: current.albums.items.clone(),
                total: current.albums.total,
                loaded_limit: current.albums.loaded_limit,
            },
            songs: ListSlice {
                items: current.songs.items.clone(),
                total: current.songs.total,
                loaded_limit: current.songs.loaded_limit,
            },
        };
        update(&mut next);
        let next = Arc::new(next);
        self.store_cached(Arc::clone(&next));
        self.view = Some(next);
    }

    fn unreadable(&mut self, detail: String, from_stream: bool) {
        let missing_requested = self
            .view
            .as_ref()
            .is_none_or(|v| v.when != self.when || v.sort != self.sort);
        if (from_stream && self.stream.is_none()) || missing_requested {
            let now = crate::away::now_ms();
            self.problem = Some(Problem::after(self.problem.as_ref(), detail, now));
        }
    }

    /// Dev-tools helper: moves the virtual pointer over the river at window coordinates `at`.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn point(&mut self, at: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let Some(cal) = self.calendar().cloned() else {
            return;
        };
        let bounds = self.river_bounds.get();
        let w = f32::from(bounds.size.width);
        if w <= 0. {
            return;
        }
        let x = f32::from(at.x - bounds.origin.x).clamp(0., w);
        let spread = cal.flow.spread(&flow::Shape {
            width: w,
            height: river::RIVER_HEIGHT,
            column: self.column.value(),
            open: self.open.value(),
        });
        let year_idx = spread.column_at(x);
        let month = (self.open.value() > 0.85 && year_idx == self.column.value().round() as usize)
            .then(|| spread.step_in_column(year_idx, x))
            .flatten();
        self.set_hover(Some(RiverHover { year_idx, month }), cx);
    }

    /// Dev-tools helper: opens the `n`th active year from the end (`0` = latest).
    #[cfg(feature = "dev-tools")]
    pub(crate) fn hold(&mut self, n: usize, cx: &mut Context<Self>) {
        let active = self.active_years();
        if let Some(&year) = active.get(active.len().saturating_sub(1 + n)) {
            self.choose_when(HistoryWhen::Year(year), cx);
        }
    }

    /// Dev-tools helper for scripted visual inspection.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn scripted(&mut self, cmd: &str, cx: &mut Context<Self>) {
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        match parts.as_slice() {
            ["all"] | ["life"] => self.choose_when(HistoryWhen::AllTime, cx),
            ["leave"] => self.set_hover(None, cx),
            ["step", dir] => {
                if let Ok(d) = dir.parse::<i32>() {
                    self.step_when(d, cx);
                }
            }
            ["sort", "plays"] => self.set_sort(HistorySort::MostPlayed, cx),
            ["sort", "days"] => self.set_sort(HistorySort::MostDays, cx),
            ["expand", "artists"] => self.toggle_expand(ListKind::Artists, cx),
            ["expand", "albums"] => self.toggle_expand(ListKind::Albums, cx),
            ["expand", "songs"] => self.toggle_expand(ListKind::Songs, cx),
            [year] => {
                if let Ok(y) = year.parse::<i32>() {
                    self.choose_when(HistoryWhen::Year(y), cx);
                }
            }
            _ => {}
        }
    }
}

/// Page margins: 40pt up to 2,000pt max measure (shared with Library),
/// shrinking to 18pt below 700pt.
fn page_gutter(width: f32) -> f32 {
    if width < 700. {
        18.
    } else {
        wall_gutter(width)
    }
}

impl Render for HistoryPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (window_width, viewport) = viewport_of(window);
        let rail = crate::upnext::rail(cx);
        let width = (window_width - rail).max(320.);
        let gutter = page_gutter(width);
        let content = (width - 2. * gutter).max(200.);
        self.thumbs.clear_protected();

        if let Some((target, tries)) = self.pending_top.take() {
            let max = self.scroll.read(cx).max();
            if target <= max + 1. {
                self.scroll.update(cx, |s, _| s.shift(target - s.top()));
            } else if tries > 1 {
                self.pending_top = Some((target, tries - 1));
                window.request_animation_frame();
            } else {
                self.scroll
                    .update(cx, |s, _| s.shift(target.min(max) - s.top()));
            }
        }

        let now = Instant::now();
        let still = crate::platform::reduce_motion();
        let frame = self
            .scroll
            .update(cx, |scroll, cx| scroll.frame(viewport, window, cx));
        let mut animating = frame.animating;
        let (col_val, m_col) = self.column.step_to(Feel::SMOOTH, still, now);
        let (open_val, m_open) = self.open.step_to(Feel::SMOOTH, still, now);
        animating |= m_col || m_open;

        let cal = self.calendar().cloned();
        let view = self.view.clone();
        let has_data = cal.is_some() || view.as_ref().is_some_and(|v| v.span.plays > 0);
        let confirmed_empty = self.unheld
            || (self.stream.is_some()
                && cal.is_none()
                && view.as_ref().is_some_and(|v| v.span.plays == 0));

        let facts = view
            .as_ref()
            .filter(|_| has_data || self.when != HistoryWhen::AllTime)
            .map(|v| views::render_facts(self.when, &v.span, cal.as_ref(), width));
        let show_panel = has_data || self.when != HistoryWhen::AllTime;
        let panel = show_panel
            .then(|| views::render_time_panel(self.when, self.active_years(), gutter, cx));
        let panel_h = if show_panel { TERMS } else { 0. };
        let open_header_h = STRIP + COLLAPSE + panel_h;
        let current_header_h = header_height(frame.top) + panel_h;

        let header: AnyElement = Header {
            title: "History",
            enabled: false,
            count: None,
            facts,
            order: None,
            filter: None,
            panel,
            gutter,
            scroll_start: 0.,
        }
        .render_plain(rail, frame.top);

        let mut body = div().w(px(width)).flex().flex_col();

        if !has_data
            && self.view.is_none()
            && let Some(status) = self.link.read(cx).preparing.clone()
        {
            body = body.child(
                div()
                    .w_full()
                    .pt(px(((viewport - open_header_h) * 0.34).max(80.)))
                    .flex()
                    .justify_center()
                    .child(crate::launch::preparing_column(&status)),
            );
        } else if let Some(problem) = &self.problem
            && !has_data
        {
            body = body.child(
                div()
                    .px(px(gutter))
                    .my(px(theme::space::MD))
                    .child(problem.notice(
                        "Your history could not be read.",
                        cx.listener(|page, _, _, cx| page.load_all(cx)),
                    )),
            );
        } else if confirmed_empty {
            body = body.child(
                crate::blank::Blank::new(
                    "Nothing yet.",
                    "As you listen, this becomes a picture of it: the years left to right, \
                     and what they were made of.",
                )
                .render((viewport - open_header_h).max(120.)),
            );
        } else if !has_data && (self.reading_stream.is_some() || self.reading_view.is_some()) {
            body = body.child(
                div()
                    .w_full()
                    .pt(px(((viewport - open_header_h) * 0.34).max(80.)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(10.))
                    .text_size(px(theme::text::BODY))
                    .text_color(theme::dim())
                    .child(crate::marks::Mark::here(theme::Status::Working).draw(14.))
                    .child("Loading history"),
            );
        } else {
            let band_count = cal.as_ref().map_or(1, |c| c.flow.bands().max(1));
            let palette =
                RiverPalette::from_accent(theme::acc(), theme::bg(), band_count, theme::dark());

            if let Some(cal_arc) = &cal {
                let river_el = river("history-river", Arc::clone(cal_arc), palette.clone())
                    .open(col_val, open_val, self.when.year())
                    .hover(self.hover)
                    .report_bounds(Rc::clone(&self.river_bounds))
                    .on_pick(cx.listener(|page, year: &i32, _, cx| {
                        page.choose_when(HistoryWhen::Year(*year), cx);
                    }))
                    .on_hover(cx.listener(|page, hover: &Option<RiverHover>, _, cx| {
                        page.set_hover(*hover, cx);
                    }));
                let legend = views::render_river_legend(cal_arc, &palette);
                body = body.child(
                    div()
                        .px(px(gutter))
                        .pt(px(16.))
                        .flex()
                        .flex_col()
                        .child(river_el)
                        .child(legend),
                );
            }

            if let Some(problem) = &self.problem {
                body = body.child(div().px(px(gutter)).pt(px(16.)).child(problem.notice(
                    "Your history could not be read.",
                    cx.listener(|page, _, _, cx| page.load_all(cx)),
                )));
            } else if let Some(view_arc) = &view {
                body = body.child(views::render_body(
                    self,
                    view_arc,
                    cal.as_ref(),
                    &palette,
                    content,
                    gutter,
                    cx,
                ));
            }

            if let Some(net) = self.net.clone() {
                self.thumbs
                    .fetch_protected(&net, THUMB_PX, cx, |page| &mut page.thumbs);
            }
        }

        if animating {
            window.request_animation_frame();
        }

        ScrollView::new(
            "history",
            self.scroll.clone(),
            width,
            theme::scrollbar(),
            div()
                .w(px(width))
                .flex()
                .flex_col()
                .child(div().h(px(open_header_h)).flex_none())
                .child(body)
                .child(div().h(px(72.)).flex_none()),
        )
        .wheel_reader(crate::elastic::wheel)
        .aria_label("History")
        .top_inset(current_header_h)
        .scrollbar_inset(crate::upnext::scrollbar_inset(cx))
        .overlay(header)
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use ritornel_contract::LibraryEvent;

    use super::*;

    fn shown_page(link: &Entity<Link>, cx: &mut Context<HistoryPage>) -> HistoryPage {
        let mut page = HistoryPage::new_dormant(link, cx);
        page.seen(true, cx);
        page
    }

    fn empty_stream_json() -> serde_json::Value {
        serde_json::json!({
            "months": 0, "total": [], "layers": [], "artists": [],
            "daysLeftOut": 0, "libraryRevision": 1,
        })
    }

    fn empty_span_json() -> serde_json::Value {
        serde_json::json!({
            "plays": 0, "days": 0, "undated": 0,
            "buckets": [], "series": [], "libraryRevision": 1,
        })
    }

    fn empty_lists() -> Vec<(
        String,
        Result<serde_json::Value, ritornel_contract::RpcError>,
    )> {
        vec![
            (
                "history.artists".to_owned(),
                Ok(serde_json::json!({ "artists": [], "total": 0, "libraryRevision": 1 })),
            ),
            (
                "history.albums".to_owned(),
                Ok(serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 })),
            ),
            (
                "history.songs".to_owned(),
                Ok(serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 })),
            ),
        ]
    }

    #[test]
    fn expanded_lists_toggles_and_limits_independently() {
        let mut expanded = ExpandedLists::default();
        assert_eq!(expanded.limit(ListKind::Artists), COLLAPSED_LIMIT);
        assert_eq!(expanded.limit(ListKind::Albums), COLLAPSED_LIMIT);
        assert_eq!(expanded.limit(ListKind::Songs), COLLAPSED_LIMIT);

        assert!(expanded.toggle(ListKind::Albums));
        assert_eq!(expanded.limit(ListKind::Artists), COLLAPSED_LIMIT);
        assert_eq!(expanded.limit(ListKind::Albums), EXPANDED_LIMIT);
        assert_eq!(expanded.limit(ListKind::Songs), COLLAPSED_LIMIT);

        assert!(!expanded.toggle(ListKind::Albums));
        assert_eq!(expanded.limit(ListKind::Albums), COLLAPSED_LIMIT);
    }

    #[gpui::test]
    fn a_new_session_hears_plays_counted_from_below_the_revision_last_read(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::places::tests::{Answers, hub};

        cx.executor().allow_parking();
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        page.update(cx, |page, _| page.revision = 50);
        let (net, _) = hub(Vec::new(), Answers::default());
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        let plays = LibraryEvent {
            library_revision: 3,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        };
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(plays)));
        });
        page.read_with(cx, |page, _| {
            assert!(
                page.quiet.is_some(),
                "the plays are heard, to be read once they settle"
            );
        });
    }

    #[gpui::test]
    fn album_titles_changed_are_read_again(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, hub};

        cx.executor().allow_parking();
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        let (net, _) = hub(Vec::new(), Answers::default());
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        let titles = LibraryEvent {
            library_revision: 3,
            catalog_revision: 3,
            changed: vec![LibraryChange::Metadata],
        };
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(titles)));
        });
        page.read_with(cx, |page, _| {
            assert!(page.quiet.is_some(), "the titles are read once they settle");
        });
    }

    #[gpui::test]
    fn a_history_that_could_not_be_read_says_so_and_tries_again(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, hub, until};
        use ritornel_contract::{ErrorCode, RpcError};

        cx.executor().allow_parking();
        let refused_stream = || {
            (
                "history.stream".to_owned(),
                Err(RpcError::new(ErrorCode::Internal, "the store is busy")),
            )
        };
        let refused_span = || {
            (
                "history.span".to_owned(),
                Err(RpcError::new(ErrorCode::Internal, "the store is busy")),
            )
        };
        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.extend([
                refused_stream(),
                refused_span(),
                refused_stream(),
                refused_span(),
                ("history.stream".to_owned(), Ok(empty_stream_json())),
                ("history.span".to_owned(), Ok(empty_span_json())),
            ]);
            answers.extend(empty_lists());
        }
        let (net, asked) = hub(Vec::new(), answers);
        let net = Arc::new(net);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(net)));
        until(cx, "said it could not be read", |cx| {
            page.read_with(cx, |page, _| {
                page.problem.is_some()
                    && page.reading_stream.is_none()
                    && page.reading_view.is_none()
            })
        });
        let first = page.read_with(cx, |page, _| page.problem.clone());
        assert!(page.read_with(cx, |page, _| page.ready()));

        for refusals in [2, 3] {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            let button = cx.debug_bounds("try-again");
            assert!(button.is_some(), "Try again is drawn");
            cx.simulate_click(button.unwrap_or_default().center(), gpui::Modifiers::none());
            until(cx, "read it again", |cx| {
                asked.of("history.stream").len() == refusals
                    && page.read_with(cx, |page, _| {
                        page.reading_stream.is_none()
                            && page.reading_view.is_none()
                            && page
                                .problem
                                .as_ref()
                                .is_none_or(|problem| !problem.retrying)
                    })
            });
            if refusals == 2 {
                assert_eq!(page.read_with(cx, |page, _| page.problem.clone()), first);
            }
        }
        page.read_with(cx, |page, _| {
            assert!(page.problem.is_none() && page.stream.is_some() && page.view.is_some());
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("notice").is_none());
    }

    #[gpui::test]
    fn disconnect_clears_inflight_reads_and_reconnect_loads_again(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, hub, until};

        cx.executor().allow_parking();
        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.push_back(("history.stream".to_owned(), Ok(empty_stream_json())));
            answers.push_back(("history.span".to_owned(), Ok(empty_span_json())));
            answers.extend(empty_lists());
        }
        let (first, _) = hub(Vec::new(), answers);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(first))));
        until(cx, "loaded once", |cx| {
            page.read_with(cx, |page, _| page.stream.is_some() && page.view.is_some())
        });

        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        page.read_with(cx, |page, _| {
            assert!(page.net.is_none());
            assert!(page.reading_stream.is_none());
            assert!(page.reading_view.is_none());
            assert!(page.quiet.is_none());
            assert!(
                page.stream.is_some(),
                "keeps loaded data on screen while away"
            );
            assert!(page.ready());
        });

        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.push_back(("history.stream".to_owned(), Ok(empty_stream_json())));
            answers.push_back(("history.span".to_owned(), Ok(empty_span_json())));
            answers.extend(empty_lists());
        }
        let (second, asked) = hub(Vec::new(), answers);
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(second))));
        until(cx, "reloaded after reconnect", |_| {
            asked.of("history.stream").len() == 1 && asked.of("history.span").len() == 1
        });
    }

    #[gpui::test]
    fn year_stepping_and_sort_and_expansion_query_with_expected_params(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::places::tests::{Answers, hub, until};

        cx.executor().allow_parking();
        // 2016 has plays, 2017 is silent, 2018 has plays.
        let mut total = vec![0u64; 36];
        total[2] = 10;
        total[26] = 25;
        let stream = serde_json::json!({
            "fromMonth": "2016-01",
            "months": 36,
            "total": total,
            "layers": [
                {"year": 2016, "plays": total, "most": vec![Vec::<u32>::new(); 36]}
            ],
            "artists": [],
            "daysLeftOut": 0,
            "libraryRevision": 1,
        });
        let all_span = serde_json::json!({
            "plays": 35,
            "days": 12,
            "firstPlayedDate": "2016-03-01",
            "lastPlayedDate": "2018-03-10",
            "undated": 0,
            "buckets": [
                {"period": "2016", "plays": 10, "days": 4, "layers": []},
                {"period": "2018", "plays": 25, "days": 8, "layers": []},
            ],
            "series": [],
            "libraryRevision": 1,
        });
        let y2016_span = serde_json::json!({
            "plays": 10, "days": 4, "undated": 0,
            "buckets": [{"period": "2016-03-01", "plays": 10, "days": 1, "layers": []}],
            "series": [], "libraryRevision": 1,
        });
        let y2018_span = serde_json::json!({
            "plays": 25, "days": 8, "undated": 0,
            "buckets": [{"period": "2018-03-10", "plays": 25, "days": 1, "layers": []}],
            "series": [], "libraryRevision": 1,
        });
        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.push_back(("history.stream".to_owned(), Ok(stream)));
            answers.push_back(("history.span".to_owned(), Ok(all_span)));
            answers.extend(empty_lists());
            // For opening 2016:
            answers.push_back(("history.span".to_owned(), Ok(y2016_span)));
            answers.extend(empty_lists());
            // For stepping later to 2018 (skips silent 2017):
            answers.push_back(("history.span".to_owned(), Ok(y2018_span.clone())));
            answers.extend(empty_lists());
            // For switching sort to MostDays:
            answers.push_back(("history.span".to_owned(), Ok(y2018_span)));
            answers.extend(empty_lists());
        }
        let (net, asked) = hub(Vec::new(), answers);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        until(cx, "loaded all time", |cx| {
            page.read_with(cx, |page, _| page.stream.is_some() && page.view.is_some())
        });

        page.update(cx, |page, cx| page.choose_when(HistoryWhen::Year(2016), cx));
        until(cx, "loaded 2016", |cx| {
            page.read_with(cx, |page, _| {
                page.view
                    .as_ref()
                    .is_some_and(|v| v.when == HistoryWhen::Year(2016))
            })
        });

        // Stepping later skips silent 2017 and lands on 2018.
        page.update(cx, |page, cx| page.step_when(1, cx));
        until(cx, "stepped to 2018", |cx| {
            page.read_with(cx, |page, _| {
                page.when == HistoryWhen::Year(2018)
                    && page
                        .view
                        .as_ref()
                        .is_some_and(|v| v.when == HistoryWhen::Year(2018))
            })
        });

        // Switching sort queries with order = days.
        page.update(cx, |page, cx| page.set_sort(HistorySort::MostDays, cx));
        until(cx, "switched sort to MostDays", |cx| {
            page.read_with(cx, |page, _| {
                page.view
                    .as_ref()
                    .is_some_and(|v| v.sort == HistorySort::MostDays)
            })
        });
        let artist_calls = asked.of("history.artists");
        assert!(
            artist_calls
                .last()
                .is_some_and(|p| p.get("order").and_then(|v| v.as_str()) == Some("days"))
        );
    }
}
