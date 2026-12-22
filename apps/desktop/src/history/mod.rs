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
    AnyElement, AppContext, Bounds, Context, Entity, EventEmitter, InteractiveElement, IntoElement,
    Keystroke, ParentElement, Pixels, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, div, px,
};
use ritornel_contract::methods::{HistoryAlbums, HistoryArtists, HistorySongs, HistorySpanCall};
use ritornel_contract::{
    AlbumTile, Event, HeardAlbum, HeardArtist, HeardListParams, HeardOrder, HeardSong, HistorySpan,
    HistorySpanParams, Id, LibraryChange, ServerRole, SpanGranularity, SpanLayers,
};
use ritornel_ui::{ScrollState, ScrollView};

use self::flow::{CalendarStream, Feel, RiverPalette, Spring, year_scope};
use self::river::{RiverCache, RiverHover, river, river_cache};
use crate::covers::ImageCache;
use crate::library_header::{COLLAPSE, Header, STRIP, TERMS, header_height};
use crate::link::{Link, LinkEvent};
use crate::net::{Net, no_library};
use crate::problem::Problem;
use crate::theme;
use crate::wall::{gutter as wall_gutter, viewport_of};

/// Debounce before refreshing History after incoming plays or library changes settle.
const SETTLE: Duration = Duration::from_secs(2);
/// Delay after hub connect before warming All time in the background while dormant.
const WARM_DELAY: Duration = Duration::from_secs(2);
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
    pub(super) fn get(self, kind: ListKind) -> bool {
        match kind {
            ListKind::Artists => self.artists,
            ListKind::Albums => self.albums,
            ListKind::Songs => self.songs,
        }
    }

    fn set(&mut self, kind: ListKind, value: bool) {
        match kind {
            ListKind::Artists => self.artists = value,
            ListKind::Albums => self.albums = value,
            ListKind::Songs => self.songs = value,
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

impl ListKind {
    const ALL: [Self; 3] = [Self::Artists, Self::Albums, Self::Songs];

    pub(super) fn noun(self) -> &'static str {
        match self {
            Self::Artists => "artists",
            Self::Albums => "albums",
            Self::Songs => "songs",
        }
    }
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

impl HistoryVisit {
    pub(crate) fn same_position(&self, other: &Self) -> bool {
        self.what == other.what
            && self.when == other.when
            && self.expanded == other.expanded
            && (self.top - other.top).abs() <= 0.5
    }

    pub(crate) fn is_start(&self) -> bool {
        self.same_position(&Self::default())
    }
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

/// Minimum hub contract version required for scoped History reads (`history.span`,
/// `history.songs`, and contract-20 scoped artist/album queries).
const HISTORY_V20_CONTRACT: u32 = 20;

/// Returns true when the connected server (or the hub behind a satellite) is known
/// to speak a contract older than [`HISTORY_V20_CONTRACT`].
fn hub_lacks_history_v20(net: &Net) -> bool {
    let Some(desc) = net.client.descriptor() else {
        return false;
    };
    let hub_version = match desc.server.role {
        ServerRole::Satellite => desc.hub_contract_version,
        ServerRole::Hub | ServerRole::Unassigned => Some(desc.server.contract_version),
    };
    desc.server.contract_version < HISTORY_V20_CONTRACT
        || hub_version.is_some_and(|v| v < HISTORY_V20_CONTRACT)
}

/// One slice of a ranked History music list.
#[derive(Clone)]
pub(super) struct ListSlice<T> {
    pub items: Vec<T>,
    pub total: u64,
    pub loaded_limit: u32,
}

/// Loaded all-music monthly span (`by: month`, `layers: artist_first_played_year`),
/// feeding both the river and All time's header facts and Years list.
struct StreamData {
    span: HistorySpan,
    calendar: Option<Arc<CalendarStream>>,
}

/// Per-read loading/data/error state for each independent part of a History view.
#[derive(Clone)]
pub(super) enum Slot<T, E = ()> {
    Loading,
    Ready(T),
    Failed(E),
}

impl<T, E> Slot<T, E> {
    fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            Self::Loading | Self::Failed(_) => None,
        }
    }

    fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    fn is_failed(&self) -> bool {
        matches!(self, Self::Failed(_))
    }

    fn failed(&self) -> Option<&E> {
        match self {
            Self::Failed(err) => Some(err),
            Self::Loading | Self::Ready(_) => None,
        }
    }

    fn clear_failed(&mut self) {
        if self.is_failed() {
            *self = Self::Loading;
        }
    }
}

/// Loaded totals, music lists, and time buckets for one `(what, when, sort)`.
#[derive(Clone)]
pub(super) struct ViewSnapshot {
    pub what: HistoryWhat,
    pub when: HistoryWhen,
    pub sort: HistorySort,
    pub span: Slot<HistorySpan, Problem>,
    pub artists: Slot<ListSlice<HeardArtist>>,
    pub albums: Slot<ListSlice<HeardAlbum>>,
    pub songs: Slot<ListSlice<HeardSong>>,
}

impl ViewSnapshot {
    fn loading(what: HistoryWhat, when: HistoryWhen, sort: HistorySort) -> Self {
        Self {
            what,
            when,
            sort,
            span: Slot::Loading,
            artists: Slot::Loading,
            albums: Slot::Loading,
            songs: Slot::Loading,
        }
    }

    pub(super) fn matches(&self, what: &HistoryWhat, when: HistoryWhen, sort: HistorySort) -> bool {
        self.what == *what && self.when == when && self.sort == sort
    }

    fn is_complete(&self) -> bool {
        self.span.is_ready()
            && self.artists.is_ready()
            && self.albums.is_ready()
            && self.songs.is_ready()
    }

    fn span_ready(&self) -> Option<&HistorySpan> {
        self.span.ready()
    }

    fn has_data(&self) -> bool {
        self.span_ready().is_some_and(|s| s.plays > 0)
            || self.artists.ready().is_some_and(|s| !s.items.is_empty())
            || self.albums.ready().is_some_and(|s| !s.items.is_empty())
            || self.songs.ready().is_some_and(|s| !s.items.is_empty())
    }

    fn list_meta(&self, kind: ListKind) -> Option<(u64, u32)> {
        match kind {
            ListKind::Artists => self.artists.ready().map(|s| (s.total, s.loaded_limit)),
            ListKind::Albums => self.albums.ready().map(|s| (s.total, s.loaded_limit)),
            ListKind::Songs => self.songs.ready().map(|s| (s.total, s.loaded_limit)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadKind {
    Refresh(u32),
    Expand,
}

#[derive(Default)]
struct ListTasks {
    artists: Option<(Task<()>, ReadKind)>,
    albums: Option<(Task<()>, ReadKind)>,
    songs: Option<(Task<()>, ReadKind)>,
}

impl ListTasks {
    fn slot(&self, kind: ListKind) -> &Option<(Task<()>, ReadKind)> {
        match kind {
            ListKind::Artists => &self.artists,
            ListKind::Albums => &self.albums,
            ListKind::Songs => &self.songs,
        }
    }

    fn slot_mut(&mut self, kind: ListKind) -> &mut Option<(Task<()>, ReadKind)> {
        match kind {
            ListKind::Artists => &mut self.artists,
            ListKind::Albums => &mut self.albums,
            ListKind::Songs => &mut self.songs,
        }
    }

    fn cancel_expand(&mut self, kind: ListKind) {
        let slot = self.slot_mut(kind);
        if slot.as_ref().is_some_and(|(_, k)| *k == ReadKind::Expand) {
            *slot = None;
        }
    }

    fn is_refresh(&self, kind: ListKind) -> bool {
        self.slot(kind)
            .as_ref()
            .is_some_and(|(_, k)| matches!(k, ReadKind::Refresh(_)))
    }

    fn clear(&mut self) {
        self.artists = None;
        self.albums = None;
        self.songs = None;
    }

    fn any_running(&self) -> bool {
        self.artists.is_some() || self.albums.is_some() || self.songs.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProblemSource {
    Stream,
    Span,
}

/// Pending Back/Forward scroll restoration state.
#[derive(Clone, Copy, Debug, PartialEq)]
enum PendingScroll {
    /// Waiting until the restored visit's view and expansions have loaded.
    /// `anchor` tracks the scroll offset (including silent clamps during layout),
    /// so only real scroll input cancels the pending restore.
    WaitingForView { target: f32, anchor: f32 },
    /// Content is ready; render once to measure layout height, then apply once.
    ReadyToApply {
        target: f32,
        anchor: f32,
        laid_out: bool,
    },
}

impl PendingScroll {
    fn target(self) -> f32 {
        match self {
            Self::WaitingForView { target, .. } | Self::ReadyToApply { target, .. } => target,
        }
    }

    fn anchor(self) -> f32 {
        match self {
            Self::WaitingForView { anchor, .. } | Self::ReadyToApply { anchor, .. } => anchor,
        }
    }
}

struct ReadScope {
    epoch: u64,
    what: HistoryWhat,
    when: HistoryWhen,
    sort: HistorySort,
}

enum ListResult {
    Artists(ListSlice<HeardArtist>),
    Albums(ListSlice<HeardAlbum>),
    Songs(ListSlice<HeardSong>),
}

fn flatten_rpc<T>(
    answer: Result<Result<T, ritornel_client::Error>, tokio::task::JoinError>,
) -> Result<T, (String, bool)> {
    match answer {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err((error.to_string(), no_library(&error))),
        Err(error) => Err((error.to_string(), false)),
    }
}

pub(crate) struct HistoryPage {
    net: Option<Arc<Net>>,
    hub_too_old: bool,
    warm: Option<Task<()>>,
    stream: Option<StreamData>,
    view: Option<Arc<ViewSnapshot>>,
    cache: Vec<Arc<ViewSnapshot>>,
    pub(super) stream_problem: Option<Problem>,
    expand_failed: ExpandedLists,
    unheld: bool,
    revision: u64,
    stream_epoch: u64,
    span_epoch: u64,
    view_epoch: u64,
    freshness: crate::stage::Freshness,
    reading_stream: Option<Task<()>>,
    reading_span: Option<((HistoryWhat, HistoryWhen), Task<()>)>,
    reading_lists: ListTasks,
    quiet: Option<Task<()>>,
    pub(super) what: HistoryWhat,
    pub(super) when: HistoryWhen,
    pub(super) sort: HistorySort,
    pub(super) expanded: ExpandedLists,
    column: Spring,
    open: Spring,
    hover: Option<RiverHover>,
    river_bounds: Rc<Cell<Bounds<Pixels>>>,
    river_cache: RiverCache,
    pending_scroll: Option<PendingScroll>,
    pub(super) thumbs: ImageCache,
    pub(crate) scroll: Entity<ScrollState>,
    link: Entity<Link>,
    _subs: [Subscription; 2],
}

/// Library change kinds that can alter visible History data (rows, artwork,
/// colours, or counts). Ratings and unknown wire words are ignored.
fn affects_history(change: &LibraryChange) -> bool {
    matches!(
        change,
        LibraryChange::Membership | LibraryChange::Metadata | LibraryChange::Stats
    )
}

impl HistoryPage {
    /// Creates a dormant page held by [`crate::shell::Shell`] that loads All time
    /// two seconds after connect while hidden, or immediately when shown first.
    pub(crate) fn new_dormant(link: &Entity<Link>, cx: &mut Context<Self>) -> Self {
        let followed = cx.subscribe(
            link,
            |page: &mut Self, _, event: &LinkEvent, cx| match event {
                LinkEvent::Connected(net) => page.on_connect(Arc::clone(net), false, cx),
                LinkEvent::Restated(net) => page.on_connect(Arc::clone(net), true, cx),
                LinkEvent::Away => {
                    page.net = None;
                    page.warm = None;
                    page.stream_epoch = page.stream_epoch.wrapping_add(1);
                    page.reading_stream = None;
                    page.span_epoch = page.span_epoch.wrapping_add(1);
                    page.view_epoch = page.view_epoch.wrapping_add(1);
                    page.reading_span = None;
                    page.reading_lists.clear();
                    page.quiet = None;
                    page.thumbs.drain(None, cx);
                    if let Some(problem) = &mut page.stream_problem {
                        problem.retrying = false;
                    }
                    page.set_span_retrying(false);
                    cx.notify();
                }
                LinkEvent::Server(Event::Library(event))
                    if event.library_revision > page.revision
                        && event.changed.iter().any(affects_history)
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
        let scrolled = cx.observe(&scroll, |page, scroll, cx| {
            // Only real scroll movement cancels a pending Back/Forward restore;
            // scrollbar auto-fade and hover notifications leave it intact.
            if let Some(pending) = page.pending_scroll {
                let state = scroll.read(cx);
                if (state.top() - pending.anchor()).abs() > 0.5
                    || (state.shown() - state.top()).abs() > 0.5
                {
                    page.pending_scroll = None;
                }
            }
            cx.notify();
        });
        let mut freshness = crate::stage::Freshness::default();
        freshness.shown(false);
        let _ = freshness.heard(false);
        let net = link.read(cx).net();
        let hub_too_old = net.as_deref().is_some_and(hub_lacks_history_v20);
        let mut page = Self {
            net,
            hub_too_old,
            warm: None,
            stream: None,
            view: None,
            cache: Vec::new(),
            stream_problem: None,
            expand_failed: ExpandedLists::default(),
            unheld: false,
            revision: 0,
            stream_epoch: 0,
            span_epoch: 0,
            view_epoch: 0,
            freshness,
            reading_stream: None,
            reading_span: None,
            reading_lists: ListTasks::default(),
            quiet: None,
            what: HistoryWhat::All,
            when: HistoryWhen::AllTime,
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            column: Spring::settled(0.),
            open: Spring::settled(0.),
            hover: None,
            river_bounds: Rc::new(Cell::new(Bounds::default())),
            river_cache: river_cache(),
            pending_scroll: None,
            thumbs: ImageCache::prune_over(MAX_THUMBS),
            scroll,
            link: link.clone(),
            _subs: [followed, scrolled],
        };
        if page.net.is_some() && !page.hub_too_old {
            page.schedule_warm(cx);
        }
        page
    }

    fn on_connect(&mut self, net: Arc<Net>, restated: bool, cx: &mut Context<Self>) {
        self.net = Some(net);
        self.update_support(cx);
        self.unheld = false;
        self.revision = 0;
        self.cache.clear();
        self.quiet = None;
        self.warm = None;
        self.invalidate_view_reads();
        if restated {
            self.thumbs.reset_retries();
        } else {
            self.thumbs.reset_session();
        }
        if self.freshness.heard(false).is_some() {
            self.load_all(cx);
        } else {
            self.schedule_warm(cx);
        }
    }

    fn can_warm(&self) -> bool {
        !self.freshness.is_shown()
            && self.net.is_some()
            && !self.hub_too_old
            && !self.unheld
            && self.what == HistoryWhat::All
            && self.when == HistoryWhen::AllTime
            && self.stream.is_none()
            && self.reading_stream.is_none()
    }

    fn schedule_warm(&mut self, cx: &mut Context<Self>) {
        if !self.can_warm() {
            return;
        }
        self.warm = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(WARM_DELAY).await;
            this.update(cx, |page, cx| {
                page.warm = None;
                if page.can_warm() {
                    page.freshness.clear_missed();
                    page.load_all(cx);
                }
            })
            .ok();
        }));
    }

    fn update_support(&mut self, cx: &mut Context<Self>) {
        self.hub_too_old = self.net.as_deref().is_some_and(hub_lacks_history_v20);
        if self.hub_too_old {
            self.stream = None;
            self.stream_problem = None;
            self.stream_epoch = self.stream_epoch.wrapping_add(1);
            self.reading_stream = None;
            if self.when != HistoryWhen::AllTime {
                self.when = HistoryWhen::AllTime;
                self.open.snap(0.);
                cx.emit(HistoryEvent::Sync(self.visit(cx)));
            }
        }
    }

    pub(crate) fn seen(&mut self, seen: bool, cx: &mut Context<Self>) {
        if !seen {
            self.hover = None;
            self.scroll.update(cx, |scroll, _| scroll.settle());
        } else {
            self.warm = None;
        }
        let needs_load = self.freshness.shown(seen).is_some();
        if seen {
            if needs_load {
                self.load_all(cx);
            } else if !self.hub_too_old
                && self.stream_problem.is_some()
                && self.reading_stream.is_none()
            {
                self.load_stream(cx);
            }
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.hub_too_old
            || self.view.is_some()
            || self.stream.is_some()
            || self.stream_problem.is_some()
            || self.unheld
            || self.net.is_none()
    }

    fn reading_any_view(&self) -> bool {
        (self.when == HistoryWhen::AllTime && self.reading_stream.is_some())
            || self.reading_span.is_some()
            || self.reading_lists.any_running()
    }

    fn span_problem(&self) -> Option<&Problem> {
        self.view
            .as_deref()
            .filter(|v| v.matches(&self.what, self.when, self.sort))
            .and_then(|v| v.span.failed())
    }

    fn set_span_retrying(&mut self, retrying: bool) {
        if let Some(current) = self.view.as_ref()
            && current.matches(&self.what, self.when, self.sort)
            && let Slot::Failed(problem) = &current.span
        {
            let mut next = (**current).clone();
            let mut updated = problem.clone();
            updated.retrying = retrying;
            next.span = Slot::Failed(updated);
            self.view = Some(Arc::new(next));
        }
    }

    fn active_problem(&self) -> Option<(&Problem, ProblemSource)> {
        if let Some(p) = &self.stream_problem {
            Some((p, ProblemSource::Stream))
        } else if let Some(p) = self.span_problem() {
            Some((p, ProblemSource::Span))
        } else {
            None
        }
    }

    fn retry_problem(&mut self, source: ProblemSource, cx: &mut Context<Self>) {
        match source {
            ProblemSource::Stream => {
                self.load_stream(cx);
                if !self.hub_too_old
                    && self.when != HistoryWhen::AllTime
                    && self.span_problem().is_some()
                {
                    self.retry_span(cx);
                }
            }
            ProblemSource::Span => {
                if !self.hub_too_old {
                    self.retry_span(cx);
                }
            }
        }
    }

    pub(super) fn retry_span(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        self.set_span_retrying(true);
        if self.when == HistoryWhen::AllTime {
            self.load_stream(cx);
        } else {
            self.load_span(cx);
        }
        cx.notify();
    }

    /// Snapshots the current History visit state (including live scroll position).
    pub(crate) fn visit(&self, cx: &gpui::App) -> HistoryVisit {
        HistoryVisit {
            what: self.what.clone(),
            when: self.when,
            sort: self.sort,
            expanded: self.expanded,
            top: self
                .pending_scroll
                .map_or_else(|| self.scroll.read(cx).top(), PendingScroll::target),
        }
    }

    /// Clears loaded data when switching to a different library or hub.
    pub(crate) fn reset(&mut self, cx: &mut Context<Self>) {
        self.hub_too_old = false;
        self.warm = None;
        self.stream = None;
        self.view = None;
        self.cache.clear();
        self.stream_problem = None;
        self.expand_failed = ExpandedLists::default();
        self.unheld = false;
        self.revision = 0;
        self.stream_epoch = self.stream_epoch.wrapping_add(1);
        self.reading_stream = None;
        self.invalidate_view_reads();
        self.quiet = None;
        self.what = HistoryWhat::All;
        self.when = HistoryWhen::AllTime;
        self.sort = HistorySort::MostPlayed;
        self.expanded = ExpandedLists::default();
        self.column.snap(0.);
        self.open.snap(0.);
        self.hover = None;
        self.pending_scroll = None;
        self.thumbs.reset_session();
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        cx.notify();
    }

    /// Restores a visit from Back/Forward, tab switch, or parked navigation.
    pub(crate) fn restore(&mut self, visit: &HistoryVisit, cx: &mut Context<Self>) {
        self.hover = None;
        self.what = visit.what.clone();
        let dropped_year = self.hub_too_old && visit.when != HistoryWhen::AllTime;
        self.when = if self.hub_too_old {
            HistoryWhen::AllTime
        } else {
            visit.when
        };
        self.sort = visit.sort;
        self.expanded = visit.expanded;
        self.aim_river(self.when);

        let top = visit.top.max(0.);
        if top <= 0. {
            self.pending_scroll = None;
            self.scroll.update(cx, |s, _| s.shift(-s.top()));
        } else {
            let anchor = self.scroll.read(cx).top();
            self.pending_scroll = Some(PendingScroll::WaitingForView {
                target: top,
                anchor,
            });
        }
        if dropped_year {
            cx.emit(HistoryEvent::Sync(self.visit(cx)));
        }

        self.sync_view(cx);
        cx.notify();
    }

    /// Handles keyboard input on History (scrolling keys).
    pub(crate) fn key(&mut self, keys: &Keystroke, cx: &mut Context<Self>) -> bool {
        self.scroll.update(cx, |s, cx| s.scroll_key(keys, cx))
    }

    #[cfg(test)]
    pub(crate) fn set_pending_top(&mut self, top: f32) {
        self.pending_scroll = Some(PendingScroll::WaitingForView {
            target: top,
            anchor: 0.,
        });
    }

    #[cfg(test)]
    pub(crate) fn view_epoch(&self) -> u64 {
        self.view_epoch
    }

    pub(super) fn choose_when(&mut self, next_when: HistoryWhen, cx: &mut Context<Self>) {
        self.hover = None;
        if self.hub_too_old && next_when != HistoryWhen::AllTime {
            return;
        }
        if self.when == next_when {
            cx.notify();
            return;
        }
        let prev = self.visit(cx);
        self.when = next_when;
        self.expanded = ExpandedLists::default();
        self.aim_river(next_when);
        self.pending_scroll = None;
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        let next = HistoryVisit {
            what: self.what.clone(),
            when: self.when,
            sort: self.sort,
            expanded: self.expanded,
            top: 0.,
        };
        self.sync_view(cx);
        cx.emit(HistoryEvent::Visit { next, prev });
        cx.notify();
    }

    fn step_target(&self, dir: i32) -> Option<i32> {
        let HistoryWhen::Year(_) = self.when else {
            return None;
        };
        let span = self
            .view
            .as_deref()
            .filter(|v| v.what == self.what && v.when == self.when)
            .and_then(ViewSnapshot::span_ready)?;
        let ymd = if dir < 0 {
            span.previous_date.as_deref()?
        } else if dir > 0 {
            span.next_date.as_deref()?
        } else {
            return None;
        };
        ymd.get(..4)?.parse().ok()
    }

    pub(super) fn step_when(&mut self, dir: i32, cx: &mut Context<Self>) {
        if let Some(target) = self.step_target(dir) {
            self.choose_when(HistoryWhen::Year(target), cx);
        }
    }

    pub(super) fn set_sort(&mut self, sort: HistorySort, cx: &mut Context<Self>) {
        if self.sort == sort {
            return;
        }
        self.sort = sort;
        self.pending_scroll = None;
        cx.emit(HistoryEvent::Sync(self.visit(cx)));
        self.sync_view(cx);
        cx.notify();
    }

    pub(super) fn toggle_expand(&mut self, kind: ListKind, cx: &mut Context<Self>) {
        let now_expanded = self.expanded.toggle(kind);
        self.expand_failed.set(kind, false);
        cx.emit(HistoryEvent::Sync(self.visit(cx)));
        if !now_expanded {
            self.reading_lists.cancel_expand(kind);
        } else if !self.hub_too_old {
            let matching = self
                .view
                .as_ref()
                .filter(|v| v.matches(&self.what, self.when, self.sort));
            if self.reading_lists.is_refresh(kind) {
                self.load_list(kind, EXPANDED_LIMIT, ReadKind::Refresh(EXPANDED_LIMIT), cx);
            } else if let Some((_, limit)) = matching.and_then(|v| v.list_meta(kind)) {
                if limit < EXPANDED_LIMIT {
                    self.load_list(kind, EXPANDED_LIMIT, ReadKind::Expand, cx);
                }
            } else if self.reading_any_view() {
                self.load_list(kind, EXPANDED_LIMIT, ReadKind::Refresh(EXPANDED_LIMIT), cx);
            }
        }
        cx.notify();
    }

    pub(super) fn retry_list(&mut self, kind: ListKind, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        if let Some(current) = self.view.as_ref()
            && current.matches(&self.what, self.when, self.sort)
        {
            let mut next = (**current).clone();
            match kind {
                ListKind::Artists => next.artists = Slot::Loading,
                ListKind::Albums => next.albums = Slot::Loading,
                ListKind::Songs => next.songs = Slot::Loading,
            }
            self.view = Some(Arc::new(next));
        }
        let limit = self.expanded.limit(kind);
        self.load_list(kind, limit, ReadKind::Refresh(limit), cx);
        cx.notify();
    }

    pub(super) fn expand_failed(&self, kind: ListKind) -> bool {
        self.expand_failed.get(kind)
    }

    pub(super) fn known_list_total(&self, kind: ListKind) -> Option<u64> {
        self.view
            .iter()
            .chain(self.cache.iter().rev())
            .filter(|v| v.what == self.what && v.when == self.when)
            .find_map(|v| v.list_meta(kind).map(|(total, _)| total))
    }

    fn invalidate_span_read(&mut self) {
        self.span_epoch = self.span_epoch.wrapping_add(1);
        self.reading_span = None;
    }

    fn invalidate_list_reads(&mut self) {
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.reading_lists.clear();
        self.expand_failed = ExpandedLists::default();
    }

    fn invalidate_view_reads(&mut self) {
        self.invalidate_span_read();
        self.invalidate_list_reads();
    }

    fn reading_span_for(&self, what: &HistoryWhat, when: HistoryWhen) -> bool {
        self.reading_span
            .as_ref()
            .is_some_and(|((w, t), _)| w == what && *t == when)
    }

    fn promote_pending_scroll(&mut self, cx: &gpui::App) {
        if let Some(PendingScroll::WaitingForView { target, .. }) = self.pending_scroll {
            self.pending_scroll = Some(PendingScroll::ReadyToApply {
                target,
                anchor: self.scroll.read(cx).top(),
                laid_out: false,
            });
        }
    }

    /// Starts any expanded list reads missing from `view`, upgrading an in-flight
    /// collapsed refresh or expanding an already-ready collapsed slice. Returns
    /// whether any read was started.
    fn start_missing_expansions(&mut self, view: &ViewSnapshot, cx: &mut Context<Self>) -> bool {
        let mut started = false;
        for kind in ListKind::ALL {
            if !self.expanded.get(kind) {
                continue;
            }
            match self.reading_lists.slot(kind) {
                Some((_, ReadKind::Refresh(limit))) if *limit < EXPANDED_LIMIT => {
                    let refresh = ReadKind::Refresh(EXPANDED_LIMIT);
                    self.load_list(kind, EXPANDED_LIMIT, refresh, cx);
                    started = true;
                }
                None if view
                    .list_meta(kind)
                    .is_some_and(|(_, limit)| limit < EXPANDED_LIMIT) =>
                {
                    self.load_list(kind, EXPANDED_LIMIT, ReadKind::Expand, cx);
                    started = true;
                }
                _ => {}
            }
        }
        started
    }

    /// Reconciles the view with the current `(what, when, sort, expanded)`.
    /// Keeps in-flight reads that already target this view; otherwise
    /// invalidates stale view reads before applying a cache hit or loading.
    fn sync_view(&mut self, cx: &mut Context<Self>) {
        self.sync_view_with(false, cx);
    }

    fn sync_view_with(&mut self, refresh_span: bool, cx: &mut Context<Self>) {
        if self.hub_too_old {
            self.invalidate_view_reads();
            self.view = None;
            self.pending_scroll = None;
            return;
        }
        if !refresh_span
            && !self.freshness.is_stale()
            && self.reading_any_view()
            && let Some(view) = self
                .view
                .as_ref()
                .filter(|v| v.matches(&self.what, self.when, self.sort))
                .cloned()
        {
            self.start_missing_expansions(&view, cx);
            return;
        }
        self.invalidate_list_reads();
        if refresh_span
            || self.freshness.is_stale()
            || !self.reading_span_for(&self.what, self.when)
        {
            self.invalidate_span_read();
        }
        if !refresh_span && let Some(cached) = self.find_cached(&self.what, self.when, self.sort) {
            self.invalidate_span_read();
            let expanding = self.start_missing_expansions(&cached, cx);
            self.view = Some(cached);
            if !expanding {
                self.promote_pending_scroll(cx);
            }
        } else if !self.unheld && !self.freshness.is_stale() {
            self.load_view(refresh_span, cx);
        }
    }

    fn calendar(&self) -> Option<&Arc<CalendarStream>> {
        self.stream.as_ref()?.calendar.as_ref()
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

    fn find_cached(
        &self,
        what: &HistoryWhat,
        when: HistoryWhen,
        sort: HistorySort,
    ) -> Option<Arc<ViewSnapshot>> {
        self.cache
            .iter()
            .find(|v| v.matches(what, when, sort))
            .cloned()
    }

    fn store_cached(&mut self, snapshot: Arc<ViewSnapshot>) {
        if self.reading_any_view() || !snapshot.is_complete() {
            return;
        }
        self.cache
            .retain(|v| !v.matches(&snapshot.what, snapshot.when, snapshot.sort));
        self.cache.push(snapshot);
        if self.cache.len() > MAX_CACHED_VIEWS {
            self.cache.remove(0);
        }
    }

    fn load_all(&mut self, cx: &mut Context<Self>) {
        self.update_support(cx);
        if self.net.is_none() {
            return;
        }
        // Drop pre-reload cached snapshots and in-flight reads directly on
        // reload; keep `self.view` visible until refreshed parts arrive.
        self.unheld = false;
        self.cache.clear();
        self.invalidate_view_reads();
        self.load_stream(cx);
        self.sync_view_with(true, cx);
    }

    fn load_stream(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        let Some(net) = self.net.clone() else { return };
        if let Some(problem) = &mut self.stream_problem {
            problem.retrying = true;
            cx.notify();
        }
        self.stream_epoch = self.stream_epoch.wrapping_add(1);
        let epoch = self.stream_epoch;
        let params = HistorySpanParams {
            scope: None,
            by: SpanGranularity::Month,
            top: None,
            layers: Some(SpanLayers::ArtistFirstPlayedYear),
        };
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<HistorySpanCall>(&params).await });
        self.reading_stream = Some(cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(read.await);
            this.update(cx, |page, cx| {
                if page.stream_epoch != epoch {
                    return;
                }
                page.reading_stream = None;
                match answer {
                    Ok(span) => {
                        page.revision = page.revision.max(span.library_revision);
                        let calendar = CalendarStream::from_all_music_span(&span).map(Arc::new);
                        let empty = calendar.is_none();
                        page.stream = Some(StreamData {
                            span: span.clone(),
                            calendar,
                        });
                        page.unheld = false;
                        page.stream_problem = None;
                        if empty && page.when != HistoryWhen::AllTime {
                            page.when = HistoryWhen::AllTime;
                            cx.emit(HistoryEvent::Sync(page.visit(cx)));
                            page.sync_view(cx);
                        } else if page.when == HistoryWhen::AllTime && !page.hub_too_old {
                            let req = ReadScope {
                                epoch: page.view_epoch,
                                what: page.what.clone(),
                                when: page.when,
                                sort: page.sort,
                            };
                            let mut next = page.editable_view(&req);
                            next.span = Slot::Ready(span);
                            let next = Arc::new(next);
                            page.store_cached(Arc::clone(&next));
                            page.view = Some(next);
                            if !page.reading_any_view() {
                                page.promote_pending_scroll(cx);
                            }
                        }
                        page.aim_river(page.when);
                    }
                    Err((_, true)) => {
                        page.handle_no_library();
                    }
                    Err((detail, false)) => {
                        let now = crate::away::now_ms();
                        let problem = Problem::after(page.stream_problem.as_ref(), detail, now);
                        page.stream_problem = Some(problem.clone());
                        if page.when == HistoryWhen::AllTime && !page.hub_too_old {
                            page.pending_scroll = None;
                            let req = ReadScope {
                                epoch: page.view_epoch,
                                what: page.what.clone(),
                                when: page.when,
                                sort: page.sort,
                            };
                            let mut next = page.editable_view(&req);
                            next.span = Slot::Failed(problem);
                            page.view = Some(Arc::new(next));
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn handle_no_library(&mut self) {
        self.stream = None;
        self.view = None;
        self.cache.clear();
        self.stream_problem = None;
        self.unheld = true;
        self.pending_scroll = None;
        self.invalidate_view_reads();
    }

    fn load_view(&mut self, refresh_span: bool, cx: &mut Context<Self>) {
        if self.hub_too_old || self.net.is_none() {
            return;
        }
        let owned_by_river = self.when == HistoryWhen::AllTime;
        let span_in_flight = if owned_by_river {
            self.reading_stream.is_some()
        } else {
            !refresh_span && self.reading_span_for(&self.what, self.when)
        };
        let same_scope_span = if refresh_span {
            None
        } else if owned_by_river {
            self.stream.as_ref().map(|s| s.span.clone())
        } else {
            self.view
                .as_ref()
                .filter(|v| v.what == self.what && v.when == self.when)
                .and_then(|v| v.span_ready().cloned())
                .or_else(|| {
                    self.cache
                        .iter()
                        .rev()
                        .find(|v| v.what == self.what && v.when == self.when)
                        .and_then(|v| v.span_ready().cloned())
                })
        };
        let mut next = if let Some(current) = self.view.as_ref()
            && current.matches(&self.what, self.when, self.sort)
        {
            let mut next = (**current).clone();
            if let Slot::Failed(problem) = &mut next.span {
                problem.retrying = true;
            }
            next.artists.clear_failed();
            next.albums.clear_failed();
            next.songs.clear_failed();
            next
        } else {
            ViewSnapshot::loading(self.what.clone(), self.when, self.sort)
        };
        if let Some(span) = same_scope_span {
            next.span = Slot::Ready(span);
            if !owned_by_river && !span_in_flight {
                self.invalidate_span_read();
            }
        } else if owned_by_river
            && !refresh_span
            && let Some(problem) = &self.stream_problem
        {
            next.span = Slot::Failed(problem.clone());
        }
        if owned_by_river {
            self.invalidate_span_read();
        }
        let need_span = if owned_by_river {
            (refresh_span || (!next.span.is_ready() && self.stream_problem.is_none()))
                && !span_in_flight
        } else {
            refresh_span || (!matches!(next.span, Slot::Ready(_)) && !span_in_flight)
        };
        self.view = Some(Arc::new(next));
        if need_span {
            if owned_by_river {
                self.load_stream(cx);
            } else {
                self.load_span(cx);
            }
        }
        for kind in ListKind::ALL {
            let limit = self.expanded.limit(kind);
            self.load_list(kind, limit, ReadKind::Refresh(limit), cx);
        }
    }

    fn load_span(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        let Some(net) = self.net.clone() else { return };
        self.span_epoch = self.span_epoch.wrapping_add(1);
        let epoch = self.span_epoch;
        let what = self.what.clone();
        let when = self.when;
        let params = HistorySpanParams {
            scope: when.year().map(year_scope),
            by: match when {
                HistoryWhen::AllTime => SpanGranularity::Month,
                HistoryWhen::Year(_) => SpanGranularity::Day,
            },
            top: None,
            layers: match when {
                HistoryWhen::AllTime => Some(SpanLayers::ArtistFirstPlayedYear),
                HistoryWhen::Year(_) => None,
            },
        };
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<HistorySpanCall>(&params).await });
        let key = (what.clone(), when);
        let task = cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(read.await);
            this.update(cx, |page, cx| {
                page.finish_span_read(epoch, what, when, answer, cx);
            })
            .ok();
        });
        self.reading_span = Some((key, task));
    }

    fn finish_span_read(
        &mut self,
        epoch: u64,
        what: HistoryWhat,
        when: HistoryWhen,
        answer: Result<HistorySpan, (String, bool)>,
        cx: &mut Context<Self>,
    ) {
        if self.span_epoch != epoch {
            return;
        }
        self.reading_span = None;
        if self.what != what || self.when != when {
            return;
        }
        let req = ReadScope {
            epoch: self.view_epoch,
            what,
            when,
            sort: self.sort,
        };
        match answer {
            Ok(span) => {
                self.revision = self.revision.max(span.library_revision);
                let mut next = self.editable_view(&req);
                next.span = Slot::Ready(span);
                let next = Arc::new(next);
                self.unheld = false;
                self.store_cached(Arc::clone(&next));
                self.view = Some(next);
                if !self.reading_any_view() {
                    self.promote_pending_scroll(cx);
                }
            }
            Err((_, true)) => self.handle_no_library(),
            Err((detail, false)) => {
                self.pending_scroll = None;
                let now = crate::away::now_ms();
                let mut next = self.editable_view(&req);
                let problem = Problem::after(next.span.failed(), detail, now);
                next.span = Slot::Failed(problem);
                self.view = Some(Arc::new(next));
            }
        }
        cx.notify();
    }

    fn load_list(&mut self, kind: ListKind, limit: u32, read: ReadKind, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        let Some(net) = self.net.clone() else { return };
        self.expand_failed.set(kind, false);
        let req = ReadScope {
            epoch: self.view_epoch,
            what: self.what.clone(),
            when: self.when,
            sort: self.sort,
        };
        let params = HeardListParams {
            order: Some(req.sort.heard_order()),
            limit: Some(limit),
            offset: None,
            scope: req.when.year().map(year_scope),
            filter: None,
            series_by: None,
        };
        let client = Arc::clone(&net.client);
        let rpc = net.rt().spawn(async move {
            match kind {
                ListKind::Artists => client.call::<HistoryArtists>(&params).await.map(|r| {
                    ListResult::Artists(ListSlice {
                        items: r.artists,
                        total: r.total,
                        loaded_limit: limit,
                    })
                }),
                ListKind::Albums => client.call::<HistoryAlbums>(&params).await.map(|r| {
                    ListResult::Albums(ListSlice {
                        items: r.albums,
                        total: r.total,
                        loaded_limit: limit,
                    })
                }),
                ListKind::Songs => client.call::<HistorySongs>(&params).await.map(|r| {
                    ListResult::Songs(ListSlice {
                        items: r.songs,
                        total: r.total,
                        loaded_limit: limit,
                    })
                }),
            }
        });
        let task = cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(rpc.await);
            let _ = this.update(cx, |page, cx| {
                page.finish_list_read(req, kind, read, answer, cx);
            });
        });
        *self.reading_lists.slot_mut(kind) = Some((task, read));
    }

    fn finish_list_read(
        &mut self,
        req: ReadScope,
        kind: ListKind,
        read_kind: ReadKind,
        answer: Result<ListResult, (String, bool)>,
        cx: &mut Context<Self>,
    ) {
        if self.view_epoch != req.epoch {
            return;
        }
        *self.reading_lists.slot_mut(kind) = None;
        if self.what != req.what || self.when != req.when || self.sort != req.sort {
            return;
        }
        match answer {
            Ok(slice) => {
                let mut next = self.editable_view(&req);
                match slice {
                    ListResult::Artists(s) => next.artists = Slot::Ready(s),
                    ListResult::Albums(s) => next.albums = Slot::Ready(s),
                    ListResult::Songs(s) => next.songs = Slot::Ready(s),
                }
                let next = Arc::new(next);
                self.expand_failed.set(kind, false);
                self.store_cached(Arc::clone(&next));
                self.view = Some(next);
                if !self.reading_any_view() {
                    self.promote_pending_scroll(cx);
                }
            }
            Err((_, true)) => self.handle_no_library(),
            Err((_, false)) => {
                if read_kind == ReadKind::Expand {
                    self.expanded.set(kind, false);
                    self.expand_failed.set(kind, true);
                    cx.emit(HistoryEvent::Sync(self.visit(cx)));
                } else {
                    let mut next = self.editable_view(&req);
                    match kind {
                        ListKind::Artists => next.artists = Slot::Failed(()),
                        ListKind::Albums => next.albums = Slot::Failed(()),
                        ListKind::Songs => next.songs = Slot::Failed(()),
                    }
                    self.view = Some(Arc::new(next));
                }
                if !self.reading_any_view() {
                    self.promote_pending_scroll(cx);
                }
            }
        }
        cx.notify();
    }

    fn editable_view(&self, req: &ReadScope) -> ViewSnapshot {
        self.view
            .as_ref()
            .filter(|v| v.matches(&req.what, req.when, req.sort))
            .map_or_else(
                || ViewSnapshot::loading(req.what.clone(), req.when, req.sort),
                |v| (**v).clone(),
            )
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
        let active = self
            .calendar()
            .map(|c| c.active_years())
            .unwrap_or_default();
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

        let mut animating = false;
        match self.pending_scroll {
            Some(PendingScroll::ReadyToApply {
                target,
                anchor,
                laid_out: false,
            }) => {
                // This frame lays out the restored view; apply on the next frame once
                // ScrollView has recorded the new content height.
                self.pending_scroll = Some(PendingScroll::ReadyToApply {
                    target,
                    anchor,
                    laid_out: true,
                });
                let id = cx.entity_id();
                cx.defer(move |cx| cx.notify(id));
                animating = true;
            }
            Some(PendingScroll::ReadyToApply {
                target,
                laid_out: true,
                ..
            }) => {
                let clamped = target.min(self.scroll.read(cx).max());
                self.scroll.update(cx, |s, _| s.shift(clamped - s.top()));
                self.pending_scroll = None;
            }
            Some(PendingScroll::WaitingForView { .. }) | None => {}
        }

        let now = Instant::now();
        let still = crate::platform::reduce_motion();
        let frame = self
            .scroll
            .update(cx, |scroll, cx| scroll.frame(viewport, window, cx));
        // A silent layout clamp moves `scroll.top()` without user input; sync the
        // waiting anchor so a later scrollbar fade notify does not cancel the restore.
        if let Some(PendingScroll::WaitingForView { anchor, .. }) = &mut self.pending_scroll {
            *anchor = frame.top;
        }
        animating |= frame.animating;
        let (col_val, m_col) = self.column.step_to(Feel::SMOOTH, still, now);
        let (open_val, m_open) = self.open.step_to(Feel::SMOOTH, still, now);
        animating |= m_col || m_open;

        let cal = self.calendar().cloned();
        let view = self.view.clone();
        let has_data = cal.is_some() || view.as_deref().is_some_and(ViewSnapshot::has_data);
        let confirmed_empty = self.unheld
            || (self.stream.is_some()
                && cal.is_none()
                && (self.hub_too_old
                    || view
                        .as_deref()
                        .and_then(ViewSnapshot::span_ready)
                        .is_some_and(|s| s.plays == 0)));

        let matching_span = view
            .as_deref()
            .filter(|v| v.what == self.what && v.when == self.when)
            .and_then(ViewSnapshot::span_ready);
        let loading_span = self.reading_span.is_some()
            || (self.when == HistoryWhen::AllTime && self.reading_stream.is_some());
        let facts = if self.hub_too_old {
            None
        } else if let Some(span) = matching_span {
            (has_data || self.when != HistoryWhen::AllTime)
                .then(|| views::render_facts(self.when, span, cal.as_ref(), width))
        } else if loading_span && (has_data || self.when != HistoryWhen::AllTime) {
            Some(views::render_pending_facts(width))
        } else {
            None
        };
        let show_panel = !self.hub_too_old && (has_data || self.when != HistoryWhen::AllTime);
        let can_step = (
            self.step_target(-1).is_some(),
            self.step_target(1).is_some(),
        );
        let panel = show_panel.then(|| views::render_time_panel(self.when, can_step, gutter, cx));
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
        } else if let Some((problem, source)) = self.active_problem()
            && !has_data
        {
            body = body.child(
                div()
                    .px(px(gutter))
                    .my(px(theme::space::MD))
                    .child(problem.notice(
                        "Your history could not be read.",
                        cx.listener(move |page, _, _, cx| page.retry_problem(source, cx)),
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
        } else if !has_data && (self.reading_stream.is_some() || self.reading_any_view()) {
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
                let mut river_el = river("history-river", Arc::clone(cal_arc), palette.clone())
                    .open(col_val, open_val, self.when.year())
                    .hover(self.hover)
                    .cache(Rc::clone(&self.river_cache))
                    .report_bounds(Rc::clone(&self.river_bounds))
                    .on_hover(cx.listener(|page, hover: &Option<RiverHover>, _, cx| {
                        page.set_hover(*hover, cx);
                    }));
                if !self.hub_too_old {
                    river_el = river_el.on_pick(cx.listener(|page, year: &i32, _, cx| {
                        page.choose_when(HistoryWhen::Year(*year), cx);
                    }));
                }
                let legend = views::render_river_legend(cal_arc, &palette);
                body = body.child(
                    div()
                        .id("history-river-region")
                        .role(gpui::Role::Image)
                        .aria_label("Listening history stream")
                        .px(px(gutter))
                        .pt(px(16.))
                        .flex()
                        .flex_col()
                        .child(river_el)
                        .child(legend),
                );
            }
            if let Some(problem) = &self.stream_problem {
                body = body.child(
                    div()
                        .debug_selector(|| "history-stream-notice".into())
                        .px(px(gutter))
                        .pt(px(16.))
                        .child(problem.notice(
                            "Your history could not be read.",
                            cx.listener(|page, _, _, cx| {
                                page.retry_problem(ProblemSource::Stream, cx);
                            }),
                        )),
                );
            }

            if self.hub_too_old {
                body = body.child(views::render_older_hub_notice(gutter));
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

        // Only the part below the pinned header can paint or answer input, so
        // scrolled rows never bleed through the header during Shell page fades.
        let scale = window.scale_factor();
        let hairline = (scale - 0.5).ceil().max(1.);
        let mask = ((current_header_h * scale).ceil() + hairline) / scale;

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
        .wrap_content(move |area| {
            div()
                .debug_selector(|| "history-scrolled".into())
                .absolute()
                .inset_0()
                .top(px(mask))
                .overflow_hidden()
                .child(div().absolute().inset_0().top(px(-mask)).child(area))
                .into_any_element()
        })
        .overlay(header)
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use gpui::{VisualContext as _, size};
    use ritornel_contract::{
        CONTRACT_VERSION, ClientKind, Descriptor, ErrorCode, Frame, Heard, HeardAlbums,
        HeardArtists, HelloParams, HistorySubject, LibraryEvent, Limits, MIN_CONTRACT_VERSION,
        Permission, PublicDescriptor, Response, RpcError,
    };
    use serde_json::Value;
    use tokio::sync::oneshot;

    use super::*;

    fn shown_page(link: &Entity<Link>, cx: &mut Context<HistoryPage>) -> HistoryPage {
        let mut page = HistoryPage::new_dormant(link, cx);
        page.seen(true, cx);
        page
    }

    fn wait_for(
        cx: &mut gpui::TestAppContext,
        what: &str,
        mut done: impl FnMut(&mut gpui::TestAppContext) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(Instant::now() < deadline, "timed out waiting for: {what}");
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::yield_now();
        }
    }

    fn is_idle(page: &Entity<HistoryPage>, cx: &gpui::TestAppContext) -> bool {
        page.read_with(cx, |p, _| {
            p.reading_stream.is_none() && !p.reading_any_view()
        })
    }

    fn two_year_gap_span_json(rev: u64) -> Value {
        // 2016 active, 2017 silent (0 plays), 2018 active.
        serde_json::json!({
            "plays": 35,
            "days": 12,
            "undated": 0,
            "todayDate": "2018-12-01",
            "series": [
                {"name": "2016", "cohortYear": 2016, "plays": 35}
            ],
            "buckets": [
                {
                    "period": "2016-03", "plays": 10, "days": 4,
                    "layers": [{"series": 0, "plays": 10}],
                },
                {
                    "period": "2018-03", "plays": 25, "days": 8,
                    "layers": [{"series": 0, "plays": 25}],
                },
            ],
            "libraryRevision": rev,
        })
    }

    fn empty_span_json() -> Value {
        serde_json::json!({
            "plays": 0, "days": 0, "undated": 0, "todayDate": "2026-12-20",
            "buckets": [], "series": [], "libraryRevision": 1,
        })
    }

    fn span_json(plays: u64, days: u64, rev: u64, buckets: Value) -> Value {
        serde_json::json!({
            "plays": plays, "days": days, "undated": 0, "todayDate": "2026-12-20",
            "buckets": buckets, "series": [], "libraryRevision": rev,
        })
    }

    fn empty_lists() -> Vec<(String, Result<Value, RpcError>)> {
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

    fn rich_artists_json(count: usize, total: u64, rev: u64) -> Value {
        let artists = (0..count)
            .map(|i| HeardArtist {
                key: format!("artist-{i}"),
                name: format!("Artist {i}"),
                artist_id: None,
                subject: Some(HistorySubject::Artist {
                    artist_id: None,
                    key: Some(format!("artist-{i}")),
                }),
                image_id: None,
                portrait: None,
                dominant_color: None,
                heard: Heard {
                    plays: (100 - i) as u64,
                    days: Some(10),
                    ..Default::default()
                },
            })
            .collect();
        serde_json::to_value(HeardArtists {
            artists,
            total,
            library_revision: rev,
        })
        .unwrap()
    }

    fn rich_albums_json(count: usize, total: u64, rev: u64) -> Value {
        let albums = (0..count)
            .map(|i| HeardAlbum {
                artist_key: format!("artist-{i}"),
                key: format!("album-{i}"),
                name: format!("Album {i}"),
                artist_name: format!("Artist {i}"),
                release_group_id: None,
                subject: Some(HistorySubject::Album {
                    album: None,
                    artist_key: Some(format!("artist-{i}")),
                    key: Some(format!("album-{i}")),
                }),
                artist_subject: None,
                image_id: None,
                dominant_color: None,
                heard: Heard {
                    plays: (80 - i) as u64,
                    days: Some(8),
                    ..Default::default()
                },
            })
            .collect();
        serde_json::to_value(HeardAlbums {
            albums,
            total,
            library_revision: rev,
        })
        .unwrap()
    }

    fn tall_span_json(rev: u64) -> Value {
        let buckets: Vec<Value> = (2005..2025)
            .map(|y| {
                serde_json::json!({
                    "period": format!("{y}-03"),
                    "plays": 100,
                    "days": 30,
                    "layers": [{"series": 0, "plays": 100}]
                })
            })
            .collect();
        serde_json::json!({
            "plays": 2000,
            "days": 600,
            "undated": 0,
            "todayDate": "2024-12-01",
            "series": [
                {"name": "2005", "cohortYear": 2005, "plays": 2000}
            ],
            "buckets": buckets,
            "libraryRevision": rev,
        })
    }

    fn reply_matches(planned: &str, method: &str, params: &Value) -> bool {
        if planned == method {
            return true;
        }
        if method == "history.span"
            && let Some(by) = planned.strip_prefix("history.span:")
        {
            return params["by"] == by;
        }
        false
    }

    /// Programmable in-memory hub whose individual replies can be gated behind
    /// a `oneshot::Receiver<()>` to test slow/out-of-order responses deterministically.
    struct GatedReply {
        method: &'static str,
        outcome: Result<Value, RpcError>,
        gate: Option<oneshot::Receiver<()>>,
    }

    type AskedCalls = Arc<Mutex<Vec<(String, Value)>>>;

    fn gated_hub(replies: Vec<GatedReply>, descriptor: Option<Descriptor>) -> (Net, AskedCalls) {
        let (send, mut calls) = tokio::sync::mpsc::channel::<String>(64);
        let (answer, receive) = tokio::sync::mpsc::channel::<String>(64);
        let _guard = crate::net::rt().enter();
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let asked: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let asked_bg = Arc::clone(&asked);
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let hello_desc = descriptor.clone();
        crate::net::rt().spawn(async move {
            while let Some(text) = calls.recv().await {
                let Ok(Frame::Request(req)) = Frame::decode(&text) else {
                    continue;
                };
                if req.method == "server.hello"
                    && let Some(desc) = &hello_desc
                {
                    let res = serde_json::to_value(desc).unwrap();
                    let frame = Frame::Response(Response {
                        id: Some(req.id),
                        outcome: Ok(res),
                    })
                    .encode();
                    let _ = answer.send(frame).await;
                    continue;
                }
                let params = req.params.clone().unwrap_or(Value::Null);
                asked_bg
                    .lock()
                    .unwrap()
                    .push((req.method.clone(), params.clone()));
                let planned = {
                    let mut q = queue.lock().unwrap();
                    q.iter()
                        .position(|r| reply_matches(r.method, &req.method, &params))
                        .and_then(|idx| q.remove(idx))
                };
                let answer_tx = answer.clone();
                let id = req.id;
                let method = req.method;
                tokio::spawn(async move {
                    let outcome = match planned {
                        Some(GatedReply { outcome, gate, .. }) => {
                            if let Some(rx) = gate {
                                let _ = rx.await;
                            }
                            outcome
                        }
                        None => Err(RpcError::new(
                            ErrorCode::Internal,
                            format!("unexpected {method}"),
                        )),
                    };
                    let resp = Response {
                        id: Some(id),
                        outcome,
                    };
                    let _ = answer_tx.send(Frame::Response(resp).encode()).await;
                });
            }
        });
        let role = descriptor
            .as_ref()
            .map_or(ServerRole::Hub, |d| d.server.role);
        if descriptor.is_some() {
            let hello = crate::net::rt().block_on(client.hello(&HelloParams {
                presence: None,
                name: "ritornel-desktop-gpui".to_owned(),
                kind: ClientKind::Desktop,
                version: "0.2.0".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            }));
            assert!(hello.is_ok(), "test hello failed: {hello:?}");
        }
        let net = match role {
            ServerRole::Satellite => Net::satellite(client, true),
            _ => Net::test_session(client, role),
        };
        (net, asked)
    }

    fn reply(method: &'static str, val: Value) -> GatedReply {
        GatedReply {
            method,
            outcome: Ok(val),
            gate: None,
        }
    }

    fn err_reply(method: &'static str, code: ErrorCode, msg: &str) -> GatedReply {
        GatedReply {
            method,
            outcome: Err(RpcError::new(code, msg)),
            gate: None,
        }
    }

    fn empty_list_replies() -> Vec<GatedReply> {
        vec![
            reply(
                "history.artists",
                serde_json::json!({ "artists": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply(
                "history.albums",
                serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ]
    }

    fn descriptor_with_contract(
        role: ServerRole,
        server_version: u32,
        hub_version: Option<u32>,
    ) -> Descriptor {
        Descriptor {
            server: PublicDescriptor {
                server_id: Id::from_bytes([0x41; 16]).into(),
                name: "Test Hub".to_owned(),
                role,
                revision: 1,
                contract_version: server_version,
                min_contract_version: MIN_CONTRACT_VERSION,
                capabilities: Vec::new(),
                limits: Limits {
                    max_message_bytes: 1_048_576,
                    max_page_rows: 200,
                },
                lists: Vec::new(),
                image_sizes: Vec::new(),
                public_key: None,
                proof: None,
            },
            permissions: vec![Permission::LibraryRead],
            token_role: None,
            hub_permissions: (role == ServerRole::Satellite).then(|| vec![Permission::LibraryRead]),
            hub_contract_version: hub_version,
            hub_min_contract_version: hub_version.map(|_| MIN_CONTRACT_VERSION),
            hub_capabilities: (role == ServerRole::Satellite).then(Vec::new),
        }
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
        use crate::places::tests::{Answers, hub};

        cx.executor().allow_parking();
        let refused_span = || {
            (
                "history.span".to_owned(),
                Err(RpcError::new(ErrorCode::Internal, "the store is busy")),
            )
        };
        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.push_back(refused_span());
            answers.extend(empty_lists());
            answers.push_back(refused_span());
            answers.push_back(("history.span".to_owned(), Ok(empty_span_json())));
        }
        let (net, asked) = hub(Vec::new(), answers);
        let net = Arc::new(net);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(net)));
        wait_for(cx, "first failure settled", |cx| is_idle(&page, cx));
        let first = page.read_with(cx, |page, _| page.stream_problem.clone());
        assert!(first.is_some());
        assert!(page.read_with(cx, |page, _| page.ready()));

        for refusals in [2, 3] {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            let button = cx.debug_bounds("try-again");
            assert!(button.is_some(), "Try again is drawn");
            cx.simulate_click(button.unwrap_or_default().center(), gpui::Modifiers::none());
            wait_for(cx, "retry settled", |cx| {
                asked.of("history.span").len() == refusals && is_idle(&page, cx)
            });
            if refusals == 2 {
                assert_eq!(
                    page.read_with(cx, |page, _| page.stream_problem.clone()),
                    first
                );
            }
        }
        page.read_with(cx, |page, _| {
            assert!(
                page.stream_problem.is_none()
                    && page.span_problem().is_none()
                    && page.stream.is_some()
                    && page.view.is_some()
            );
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("notice").is_none());
    }

    #[gpui::test]
    fn disconnect_clears_inflight_reads_and_reconnect_loads_again(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, hub};

        cx.executor().allow_parking();
        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.push_back(("history.span".to_owned(), Ok(empty_span_json())));
            answers.extend(empty_lists());
        }
        let (first, _) = hub(Vec::new(), answers);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(first))));
        wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.stream.is_some() && p.view.is_some()));

        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        page.read_with(cx, |page, _| {
            assert!(page.net.is_none());
            assert!(page.reading_stream.is_none());
            assert!(!page.reading_any_view());
            assert!(page.quiet.is_none());
            assert!(
                page.stream.is_some(),
                "keeps loaded data on screen while away"
            );
            assert!(page.ready());
        });

        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.push_back(("history.span".to_owned(), Ok(empty_span_json())));
            answers.extend(empty_lists());
        }
        let (second, asked) = hub(Vec::new(), answers);
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(second))));
        wait_for(cx, "reconnect load settled", |cx| is_idle(&page, cx));
        assert_eq!(asked.of("history.stream").len(), 0);
        assert_eq!(asked.of("history.span").len(), 1);
    }

    #[gpui::test]
    fn year_stepping_sort_and_expansion_query_with_expected_params(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let mut y2016_span = span_json(
            10,
            4,
            1,
            serde_json::json!([{"period": "2016-03-01", "plays": 10, "days": 1, "layers": []}]),
        );
        y2016_span["nextDate"] = serde_json::json!("2018-03-10");
        let mut y2018_span = span_json(
            25,
            8,
            1,
            serde_json::json!([{"period": "2018-03-10", "plays": 25, "days": 1, "layers": []}]),
        );
        y2018_span["previousDate"] = serde_json::json!("2016-03-01");

        let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
        replies.extend(empty_list_replies());
        // Open 2016:
        replies.push(reply("history.span:day", y2016_span));
        replies.extend(empty_list_replies());
        // Step later -> 2018 (skips silent 2017):
        replies.push(reply("history.span:day", y2018_span));
        replies.extend(empty_list_replies());
        // Switch sort to MostDays (reuses visible 2018 span):
        replies.extend(empty_list_replies());
        // Expand Artists on 2018 (MostDays):
        replies.push(reply("history.artists", rich_artists_json(12, 80, 1)));

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time settled", |cx| is_idle(&page, cx));
        {
            let calls = asked.lock().unwrap();
            let spans: Vec<&Value> = calls
                .iter()
                .filter(|(m, _)| m == "history.span")
                .map(|(_, p)| p)
                .collect();
            assert_eq!(spans.len(), 1, "All time must make one history.span call");
            assert_eq!(spans[0]["by"], "month");
            assert_eq!(spans[0]["layers"], "artist_first_played_year");
            assert!(calls.iter().all(|(m, _)| m != "history.stream"));
        }

        // Open 2016 and verify full-year scope (2016-01-01..=2016-12-31).
        page.update(cx, |page, cx| page.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "2016 settled", |cx| is_idle(&page, cx));
        {
            let calls = asked.lock().unwrap();
            let span_2016 = calls
                .iter()
                .rev()
                .find(|(m, _)| m == "history.span")
                .unwrap();
            assert_eq!(span_2016.1["scope"]["fromDate"], "2016-01-01");
            assert_eq!(span_2016.1["scope"]["toDate"], "2016-12-31");
        }

        // Stepping earlier at the first active year must do nothing.
        page.update(cx, |page, cx| page.step_when(-1, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2016));

        // Stepping later skips silent 2017 and lands on 2018.
        page.update(cx, |page, cx| page.step_when(1, cx));
        wait_for(cx, "2018 settled", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2018));
        assert_eq!(
            page.read_with(cx, |p, _| p.view.as_ref().map(|v| v.when)),
            Some(HistoryWhen::Year(2018))
        );

        // Stepping later at the last active year must do nothing.
        page.update(cx, |page, cx| page.step_when(1, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2018));

        // Switching sort queries with order = days.
        page.update(cx, |page, cx| page.set_sort(HistorySort::MostDays, cx));
        wait_for(cx, "MostDays settled", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p.view.as_ref().map(|v| v.sort)),
            Some(HistorySort::MostDays)
        );

        // Expanding Artists sends exact limit = 60 and loads the expanded items.
        page.update(cx, |page, cx| page.toggle_expand(ListKind::Artists, cx));
        wait_for(cx, "Artists expand settled", |cx| is_idle(&page, cx));
        {
            let calls = asked.lock().unwrap();
            let expand_call = calls
                .iter()
                .rev()
                .find(|(m, _)| m == "history.artists")
                .unwrap();
            assert_eq!(expand_call.1["order"], "days");
            assert_eq!(expand_call.1["limit"], 60);
            assert_eq!(expand_call.1["scope"]["fromDate"], "2018-01-01");
            assert_eq!(expand_call.1["scope"]["toDate"], "2018-12-31");
        }
        page.read_with(cx, |p, _| {
            let v = p.view.as_ref().unwrap();
            let artists = v.artists.ready().unwrap();
            assert_eq!(artists.loaded_limit, 60);
            assert_eq!(artists.items.len(), 12);
        });
    }

    #[gpui::test]
    fn slow_answer_for_earlier_time_cannot_overwrite_cached_back_target(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (release_2018, gate_2018) = oneshot::channel();
        let y2016_span = span_json(10, 4, 1, serde_json::json!([]));
        let y2018_span = span_json(99, 30, 1, serde_json::json!([]));

        let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
        replies.extend(empty_list_replies());
        // Open 2016 (cached):
        replies.push(reply("history.span:day", y2016_span));
        replies.extend(empty_list_replies());
        // Open 2018 (held behind gate):
        replies.push(GatedReply {
            method: "history.span:day",
            outcome: Ok(y2018_span),
            gate: Some(gate_2018),
        });
        replies.extend(empty_list_replies());

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

        // Open 2016 so it is in cache.
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));
        let visit_2016 = page.read_with(cx, |p, cx| p.visit(cx));

        // Open 2018 (slow; stays in flight).
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        wait_for(cx, "2018 request reached hub", |_| {
            asked
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| m == "history.span")
                .count()
                >= 3
        });
        assert!(page.read_with(cx, |p, _| p.reading_any_view()));

        // Press Back to 2016 (cached) BEFORE 2018 answers.
        page.update(cx, |p, cx| p.restore(&visit_2016, cx));
        assert!(page.read_with(cx, |p, _| !p.reading_any_view()));

        // Now 2018's slow answer arrives; it must be ignored.
        let _ = release_2018.send(());
        wait_for(cx, "settled after stale release", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.when, HistoryWhen::Year(2016));
            let v = p.view.as_ref().unwrap();
            assert_eq!(v.when, HistoryWhen::Year(2016));
            assert_eq!(v.span_ready().unwrap().plays, 10);
        });
    }

    #[gpui::test]
    fn reload_after_library_change_clears_cached_views(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let mut replies = vec![
            // Initial load (rev 1):
            reply("history.span:month", two_year_gap_span_json(1)),
        ];
        replies.extend(empty_list_replies());
        // Open 2016 at rev 1 (10 plays):
        replies.push(reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ));
        replies.extend(empty_list_replies());
        // Settled reload at rev 2:
        replies.push(reply("history.span:month", two_year_gap_span_json(2)));
        replies.extend(empty_list_replies());
        // Opening 2016 again after reload must re-read and get updated 22 plays:
        replies.push(reply(
            "history.span:day",
            span_json(22, 9, 2, serde_json::json!([])),
        ));
        replies.extend(empty_list_replies());

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "rev 1 all time loaded", |cx| is_idle(&page, cx));

        // Open 2016 (cached with 10 plays) then return to All time.
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "rev 1 2016 loaded", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            10
        );
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));

        // Library changes to rev 2 and settles.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "rev 2 reload settled", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.revision == 2)
        });

        // Opening 2016 again must NOT serve the stale 10-play cache entry.
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "rev 2 2016 loaded", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            22
        );
    }

    #[gpui::test]
    fn older_contract_hub_and_satellite_show_quiet_notice_with_no_history_calls(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        for (role, server_ver, hub_ver) in [
            (ServerRole::Hub, 19, None),
            (ServerRole::Satellite, 20, Some(19)),
        ] {
            let desc = descriptor_with_contract(role, server_ver, hub_ver);
            let (net, asked) = gated_hub(Vec::new(), Some(desc));
            let link = cx.update(crate::link::unlinked);
            let followed = link.clone();
            let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
            link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
            wait_for(cx, "older hub settled", |cx| is_idle(&page, cx));

            page.read_with(cx, |p, _| {
                assert!(p.hub_too_old);
                assert!(p.ready());
                assert!(p.stream.is_none());
                assert!(p.active_problem().is_none(), "must not show failure notice");
                assert!(p.view.is_none());
            });
            assert!(
                asked.lock().unwrap().is_empty(),
                "older hub must receive zero History RPCs"
            );

            cx.simulate_window_resize(cx.window_handle(), size(px(1000.), px(700.)));
            assert!(cx.refresh().is_ok());
            assert!(cx.debug_bounds("history-hub-too-old").is_some());
            assert!(cx.debug_bounds("try-again").is_none());
            assert!(cx.debug_bounds("notice").is_none());
        }
    }

    #[gpui::test]
    fn expanding_list_while_new_time_is_loading_honours_expansion(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (release_first, gate_first) = oneshot::channel();
        let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
        replies.extend(empty_list_replies());
        // First (collapsed) 2016 load: span & artists held behind gate:
        let (release_artists_first, gate_artists_first) = oneshot::channel();
        replies.push(GatedReply {
            method: "history.span:day",
            outcome: Ok(span_json(10, 4, 1, serde_json::json!([]))),
            gate: Some(gate_first),
        });
        replies.push(GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(6, 40, 1)),
            gate: Some(gate_artists_first),
        });
        replies.push(reply(
            "history.albums",
            serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 }),
        ));
        replies.push(reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ));
        // Restarted (expanded) Artists read for 2016:
        replies.push(reply("history.artists", rich_artists_json(15, 40, 1)));

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

        // Start loading 2016, wait until its collapsed calls reach the hub while span/artists are
        // gated, then expand Artists before 2016 answers.
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "first 2016 batch reached hub", |_| {
            let log = asked.lock().unwrap();
            [
                "history.span",
                "history.artists",
                "history.albums",
                "history.songs",
            ]
            .iter()
            .all(|method| log.iter().filter(|(m, _)| m == method).count() >= 2)
        });
        page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
        let _ = release_first.send(());
        let _ = release_artists_first.send(());
        wait_for(cx, "expanded 2016 loaded", |cx| is_idle(&page, cx));

        page.read_with(cx, |p, _| {
            let v = p.view.as_ref().unwrap();
            assert_eq!(v.when, HistoryWhen::Year(2016));
            let artists = v.artists.ready().unwrap();
            assert_eq!(artists.loaded_limit, 60);
            assert_eq!(artists.items.len(), 15);
        });
        let last_artists = asked
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, _)| m == "history.artists")
            .unwrap()
            .1
            .clone();
        assert_eq!(last_artists["limit"], 60);
    }

    #[gpui::test]
    fn partial_list_failure_shows_problem_and_caches_nothing(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
        replies.extend(empty_list_replies());
        // Opening 2016: span/artists/albums succeed, songs fails, then songs retry succeeds!
        replies.push(reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ));
        replies.push(reply("history.artists", rich_artists_json(3, 3, 1)));
        replies.push(reply("history.albums", rich_albums_json(3, 3, 1)));
        replies.push(err_reply(
            "history.songs",
            ErrorCode::Internal,
            "songs failed",
        ));
        replies.push(reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ));

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "partial failure settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            let v = p.view.as_ref().unwrap();
            assert!(v.artists.is_ready(), "sibling Artists must stay visible");
            assert!(v.albums.is_ready(), "sibling Albums must stay visible");
            assert!(v.songs.is_failed(), "failed Songs slot must record error");
            assert!(
                p.find_cached(
                    &HistoryWhat::All,
                    HistoryWhen::Year(2016),
                    HistorySort::MostPlayed
                )
                .is_none(),
                "incomplete view with failed list must not be cached"
            );
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-list-error-songs").is_some());

        // Retrying just Songs completes and caches the view.
        page.update(cx, |p, cx| p.retry_list(ListKind::Songs, cx));
        wait_for(cx, "songs retry settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert!(p.view.as_ref().unwrap().songs.is_ready());
            assert!(
                p.find_cached(
                    &HistoryWhat::All,
                    HistoryWhen::Year(2016),
                    HistorySort::MostPlayed
                )
                .is_some(),
                "completed view after list retry should cache"
            );
        });
    }

    #[gpui::test]
    fn expand_failure_keeps_other_lists_and_survives_sibling_success(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (release_albums, gate_albums) = oneshot::channel();
        let mut replies = vec![
            reply("history.span:month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(6, 40, 1)),
            reply("history.albums", rich_albums_json(6, 30, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Open 2016 so we can restore the cached All time visit with expansions:
            reply(
                "history.span:day",
                span_json(10, 4, 1, serde_json::json!([])),
            ),
        ];
        replies.extend(empty_list_replies());
        // Restored All time expands Artists (fails) and Albums (succeeds AFTER Artists fails):
        replies.push(err_reply(
            "history.artists",
            ErrorCode::Internal,
            "artists expand failed",
        ));
        replies.push(GatedReply {
            method: "history.albums",
            outcome: Ok(rich_albums_json(15, 30, 1)),
            gate: Some(gate_albums),
        });

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));

        // Restore cached All time with both Artists and Albums expanded.
        let visit = HistoryVisit {
            what: HistoryWhat::All,
            when: HistoryWhen::AllTime,
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists {
                artists: true,
                albums: true,
                songs: false,
            },
            top: 0.,
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        wait_for(cx, "artists expand failure landed", |cx| {
            page.read_with(cx, |p, _| p.reading_lists.slot(ListKind::Artists).is_none())
        });

        // Now Albums succeeds AFTER Artists failed; Artists' failure must stay visible.
        let _ = release_albums.send(());
        wait_for(cx, "albums expand settled", |cx| is_idle(&page, cx));

        page.read_with(cx, |p, _| {
            assert!(
                p.active_problem().is_none(),
                "single-list expand failure must not replace whole body with full notice"
            );
            assert!(
                p.expand_failed(ListKind::Artists),
                "Artists inline failure must survive Albums succeeding"
            );
            assert!(!p.expand_failed(ListKind::Albums));
            assert!(
                !p.expanded.artists,
                "failed Artists expansion must not remain marked expanded with 6 rows"
            );
            assert!(p.expanded.albums);
            let v = p.view.as_ref().unwrap();
            assert_eq!(v.artists.ready().unwrap().items.len(), 6);
            assert_eq!(v.albums.ready().unwrap().items.len(), 15);
        });

        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-expand-error-artists").is_some());
        assert!(cx.debug_bounds("history-expand-error-albums").is_none());
    }

    #[gpui::test]
    fn header_facts_stay_pending_until_new_time_view_matches(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (release_2016, gate_2016) = oneshot::channel();
        let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
        replies.extend(empty_list_replies());
        replies.push(GatedReply {
            method: "history.span:day",
            outcome: Ok(span_json(10, 4, 1, serde_json::json!([]))),
            gate: Some(gate_2016),
        });
        replies.extend(empty_list_replies());

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-facts-pending").is_none());

        // Switch to 2016 while its view is still loading: facts must show pending, not All time.
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        cx.run_until_parked();
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-facts-pending").is_some());

        // Once 2016 answers, pending clears and matching facts render.
        let _ = release_2016.send(());
        wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-facts-pending").is_none());
        assert!(cx.debug_bounds("header-facts").is_some());
    }

    #[gpui::test]
    fn uncached_back_visit_waits_for_view_and_layout_before_restoring_scroll(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (release_restore, gate_restore) = oneshot::channel();
        let mut replies = vec![reply("history.span:month", tall_span_json(1))];
        replies.extend(empty_list_replies());
        // Restored uncached AllTime MostDays visit (reuses AllTime's span; artists gated):
        replies.push(GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(6, 6, 1)),
            gate: Some(gate_restore),
        });
        replies.push(reply(
            "history.albums",
            serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 }),
        ));
        replies.push(reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ));

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(900.), px(500.)));
        assert!(cx.refresh().is_ok());

        // Restore an uncached visit with scroll = 240.
        let target_visit = HistoryVisit {
            what: HistoryWhat::All,
            when: HistoryWhen::AllTime,
            sort: HistorySort::MostDays,
            expanded: ExpandedLists::default(),
            top: 240.,
        };
        page.update(cx, |p, cx| p.restore(&target_visit, cx));

        // Render 8 frames while the uncached response is still in flight; scroll must stay pending!
        for _ in 0..8 {
            assert!(cx.refresh().is_ok());
        }
        assert_eq!(
            page.read_with(cx, |p, _| p.pending_scroll),
            Some(PendingScroll::WaitingForView {
                target: 240.,
                anchor: 0.,
            })
        );

        // Release the response; frame 1 measures layout height and frame 2 applies scroll.
        let _ = release_restore.send(());
        wait_for(cx, "restored view loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        assert!(cx.refresh().is_ok());

        page.read_with(cx, |p, cx| {
            assert_eq!(p.pending_scroll, None);
            assert!(
                (p.scroll.read(cx).top() - 240.).abs() < 1.,
                "expected scroll ~240 after layout, got {}",
                p.scroll.read(cx).top()
            );
        });
    }

    #[gpui::test]
    fn scrollbar_fade_timer_keeps_pending_scroll_and_user_scroll_cancels_it(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        // Part (i): jump to 120, restore uncached visit with top 240, advance 2s (past 900ms
        // scrollbar fade timer) with no input -> restore stays pending and applies when view lands.
        let (release_restore, gate_restore) = oneshot::channel();
        let (release_cancel, gate_cancel) = oneshot::channel();
        let replies = vec![
            reply("history.span:month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(6, 6, 1)),
            reply("history.albums", rich_albums_json(6, 6, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // First uncached restore (MostDays reuses AllTime's span):
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(6, 6, 1)),
                gate: Some(gate_restore),
            },
            reply("history.albums", rich_albums_json(6, 6, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Second uncached restore (Year 2016) to test real user scroll cancellation:
            GatedReply {
                method: "history.span:day",
                outcome: Ok(tall_span_json(1)),
                gate: Some(gate_cancel),
            },
            reply("history.artists", rich_artists_json(6, 6, 1)),
            reply("history.albums", rich_albums_json(6, 6, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial tall view loaded", |cx| is_idle(&page, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(900.), px(500.)));
        assert!(cx.refresh().is_ok());

        // Jump to 120 (arms ScrollState's 900ms fade timer).
        let scroll = page.read_with(cx, |p, _| p.scroll.clone());
        scroll.update(cx, |s, cx| s.jump(120., 500., cx));
        assert!((scroll.read_with(cx, |s, _| s.top()) - 120.).abs() < 1.);

        // Restore uncached visit with top 240, then advance 2s with no input.
        let visit_days = HistoryVisit {
            what: HistoryWhat::All,
            when: HistoryWhen::AllTime,
            sort: HistorySort::MostDays,
            expanded: ExpandedLists::default(),
            top: 240.,
        };
        page.update(cx, |p, cx| p.restore(&visit_days, cx));
        cx.background_executor.advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert_eq!(
            page.read_with(cx, |p, _| p.pending_scroll),
            Some(PendingScroll::WaitingForView {
                target: 240.,
                anchor: 120.,
            }),
            "scrollbar fade timer must not cancel pending Back scroll restore"
        );

        let _ = release_restore.send(());
        wait_for(cx, "restored MostDays loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        assert!(cx.refresh().is_ok());
        assert!(
            (scroll.read_with(cx, |s, _| s.top()) - 240.).abs() < 1.,
            "restore must still apply 240 after fade timer fired"
        );

        // Part (ii): a real user scroll while waiting DOES cancel the pending restore.
        let visit_year = HistoryVisit {
            what: HistoryWhat::All,
            when: HistoryWhen::Year(2016),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 360.,
        };
        page.update(cx, |p, cx| p.restore(&visit_year, cx));
        assert!(page.read_with(cx, |p, _| p.pending_scroll.is_some()));

        // User scrolls down by 40pt (240 -> 280) while the response is still in flight.
        scroll.update(cx, |s, cx| s.jump(40., 500., cx));
        cx.run_until_parked();
        assert_eq!(
            page.read_with(cx, |p, _| p.pending_scroll),
            None,
            "real user scroll must cancel pending restore"
        );

        let _ = release_cancel.send(());
        wait_for(cx, "2016 loaded after cancel", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        assert!(cx.refresh().is_ok());
        assert!(
            (scroll.read_with(cx, |s, _| s.top()) - 280.).abs() < 1.,
            "scroll must stay at user position 280 instead of jumping to cancelled 360"
        );
    }

    #[gpui::test]
    fn history_emptied_while_in_year_settles_on_all_time(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
        replies.extend(empty_list_replies());
        // Open 2016:
        replies.push(reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ));
        replies.extend(empty_list_replies());
        // Settled reload at rev 2: all-music span is now empty!
        let (release_old_year, gate_old_year) = oneshot::channel();
        replies.push(reply(
            "history.span:month",
            span_json(0, 0, 2, serde_json::json!([])),
        ));
        // The reload's initial 2016 read (held until stream resets to AllTime):
        replies.push(GatedReply {
            method: "history.span:day",
            outcome: Ok(span_json(0, 0, 2, serde_json::json!([]))),
            gate: Some(gate_old_year),
        });
        replies.extend(empty_list_replies());
        // The replacement AllTime lists started by sync_view (reuses the empty all-music span):
        replies.extend(empty_list_replies());

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));

        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        let _ = release_old_year.send(());
        wait_for(cx, "emptied history settled on all time", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.when == HistoryWhen::AllTime)
        });
        page.read_with(cx, |p, _| {
            assert_eq!(p.when, HistoryWhen::AllTime);
            assert!(!p.reading_any_view());
            let v = p.view.as_ref().unwrap();
            assert_eq!(v.when, HistoryWhen::AllTime);
            assert_eq!(v.span_ready().unwrap().plays, 0);
        });
    }

    #[gpui::test]
    fn older_hub_drops_year_back_to_all_time_and_emits_sync(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let mut v20_replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
        v20_replies.extend(empty_list_replies());
        v20_replies.push(reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ));
        v20_replies.extend(empty_list_replies());
        let (v20_net, _) = gated_hub(v20_replies, None);

        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        let synced: Arc<Mutex<Vec<HistoryWhen>>> = Arc::new(Mutex::new(Vec::new()));
        let synced_log = Arc::clone(&synced);
        let _sub = cx.update(|cx| {
            cx.subscribe(&page, move |_, event: &HistoryEvent, _| {
                if let HistoryEvent::Sync(visit) = event {
                    synced_log.lock().unwrap().push(visit.when);
                }
            })
        });

        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(v20_net))));
        wait_for(cx, "v20 all time loaded", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "v20 2016 loaded", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2016));

        // Reconnect to a contract-19 hub: Year(2016) must drop to AllTime AND emit Sync,
        // clearing the prior hub's river and sending zero History RPCs.
        let v19_desc = descriptor_with_contract(ServerRole::Hub, 19, None);
        let (v19_net, v19_asked) = gated_hub(Vec::new(), Some(v19_desc));
        synced.lock().unwrap().clear();
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(v19_net))));
        wait_for(cx, "v19 settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert!(p.hub_too_old);
            assert_eq!(p.when, HistoryWhen::AllTime);
            assert!(p.stream.is_none());
            assert!(p.view.is_none());
        });
        assert!(v19_asked.lock().unwrap().is_empty());
        assert!(
            synced.lock().unwrap().contains(&HistoryWhen::AllTime),
            "dropping Year to AllTime on older hub must emit HistoryEvent::Sync"
        );
    }

    #[gpui::test]
    fn older_hub_recovers_when_hub_upgrades_while_open(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let v19_desc = descriptor_with_contract(ServerRole::Hub, 19, None);
        let (v19_net, _) = gated_hub(Vec::new(), Some(v19_desc));
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(v19_net))));
        wait_for(cx, "v19 settled", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.hub_too_old));

        // Hub is updated to contract 20 while the app stays open: hub_too_old must clear.
        let mut upgraded_replies = vec![reply("history.span:month", two_year_gap_span_json(2))];
        upgraded_replies.extend(empty_list_replies());
        upgraded_replies.push(reply(
            "history.span:day",
            span_json(12, 5, 2, serde_json::json!([])),
        ));
        upgraded_replies.extend(empty_list_replies());
        let (upgraded_net, _) = gated_hub(upgraded_replies, None);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(upgraded_net)))
        });
        wait_for(cx, "upgraded v20 loaded", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert!(!p.hub_too_old, "hub_too_old must clear after hub upgrade");
            assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 35);
        });
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "post-upgrade 2016 loaded", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            12
        );
    }

    #[gpui::test]
    fn reload_while_view_read_in_flight_drops_late_old_answer(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (release_old, gate_old) = oneshot::channel();
        let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
        replies.extend(empty_list_replies());
        // First 2016 read (old epoch, 10 plays) held behind gate:
        replies.push(GatedReply {
            method: "history.span:day",
            outcome: Ok(span_json(10, 4, 1, serde_json::json!([]))),
            gate: Some(gate_old),
        });
        replies.extend(empty_list_replies());
        // Reload at rev 2 for the SAME Year(2016) (new epoch, 22 plays, answers immediately):
        replies.push(reply("history.span:month", two_year_gap_span_json(2)));
        replies.push(reply(
            "history.span:day",
            span_json(22, 9, 2, serde_json::json!([])),
        ));
        replies.extend(empty_list_replies());

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

        // Open 2016 (old read is held at hub).
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        let old_span_epoch = page.read_with(cx, |p, _| p.span_epoch);
        wait_for(cx, "old 2016 read reached hub", |_| {
            let log = asked.lock().unwrap();
            [
                "history.span",
                "history.artists",
                "history.albums",
                "history.songs",
            ]
            .iter()
            .all(|method| log.iter().filter(|(m, _)| m == method).count() >= 2)
        });

        // Trigger a settled reload while still on Year(2016); newer 22-play answer lands first.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "reload 2016 answer landed", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.revision == 2)
        });
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            22
        );

        // Old 10-play answer for the SAME (All, Year(2016), MostPlayed) arrives last: must drop
        // both via task cancellation and via the epoch guard in finish_span_read.
        let _ = release_old.send(());
        cx.run_until_parked();
        let stale_span: HistorySpan =
            serde_json::from_value(span_json(10, 4, 1, serde_json::json!([]))).unwrap();
        page.update(cx, |p, cx| {
            p.finish_span_read(
                old_span_epoch,
                HistoryWhat::All,
                HistoryWhen::Year(2016),
                Ok(stale_span),
                cx,
            );
        });
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            22,
            "late old-epoch answer for same view must not overwrite newer reload"
        );
    }

    #[gpui::test]
    fn cache_hit_restore_loads_missing_expansions(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let mut replies = vec![
            reply("history.span:month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(6, 40, 1)),
            reply("history.albums", rich_albums_json(6, 6, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // 2016:
            reply(
                "history.span:day",
                span_json(10, 4, 1, serde_json::json!([])),
            ),
        ];
        replies.extend(empty_list_replies());
        // Missing Artists expansion fetched on cache-hit restore of All time:
        replies.push(reply("history.artists", rich_artists_json(15, 40, 1)));

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time loaded collapsed", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));

        let visit = HistoryVisit {
            what: HistoryWhat::All,
            when: HistoryWhen::AllTime,
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists {
                artists: true,
                albums: false,
                songs: false,
            },
            top: 0.,
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        wait_for(cx, "missing expansion loaded", |cx| is_idle(&page, cx));

        page.read_with(cx, |p, _| {
            let v = p.view.as_ref().unwrap();
            assert_eq!(v.when, HistoryWhen::AllTime);
            let artists = v.artists.ready().unwrap();
            assert_eq!(artists.loaded_limit, 60);
            assert_eq!(artists.items.len(), 15);
        });
        let last_artists = asked
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, _)| m == "history.artists")
            .unwrap()
            .1
            .clone();
        assert_eq!(last_artists["limit"], 60);
    }

    #[gpui::test]
    fn each_read_renders_as_it_arrives_with_placeholders_for_pending_lists(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_span, gate_span) = oneshot::channel();
        let (rel_artists, gate_artists) = oneshot::channel();
        let (rel_albums, gate_albums) = oneshot::channel();
        let (rel_songs, gate_songs) = oneshot::channel();
        let replies = vec![
            GatedReply {
                method: "history.span:month",
                outcome: Ok(tall_span_json(1)),
                gate: Some(gate_span),
            },
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(6, 40, 1)),
                gate: Some(gate_artists),
            },
            GatedReply {
                method: "history.albums",
                outcome: Ok(rich_albums_json(6, 30, 1)),
                gate: Some(gate_albums),
            },
            GatedReply {
                method: "history.songs",
                outcome: Ok(serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 })),
                gate: Some(gate_songs),
            },
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(900.)));

        // Step 1: Artists arrives while all-music span, Albums, and Songs are still in flight ->
        // Artists draws, facts pending, Albums/Songs/Years hold quiet placeholders.
        let _ = rel_artists.send(());
        wait_for(cx, "artists landed", |cx| {
            page.read_with(cx, |p, _| {
                p.view.as_ref().is_some_and(|v| v.artists.is_ready())
            })
        });
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-facts-pending").is_some());
        assert!(cx.debug_bounds("history-placeholder-artists").is_none());
        assert!(cx.debug_bounds("history-placeholder-albums").is_some());
        assert!(cx.debug_bounds("history-placeholder-songs").is_some());
        assert!(cx.debug_bounds("history-placeholder-times").is_some());

        // Step 2: all-music span arrives -> river, header facts & Years draw immediately.
        let _ = rel_span.send(());
        wait_for(cx, "span landed", |cx| {
            page.read_with(cx, |p, _| {
                p.stream.is_some()
                    && p.view
                        .as_deref()
                        .and_then(ViewSnapshot::span_ready)
                        .is_some()
            })
        });
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("header-facts").is_some());
        assert!(cx.debug_bounds("history-facts-pending").is_none());
        assert!(cx.debug_bounds("history-placeholder-times").is_none());
        assert!(cx.debug_bounds("history-placeholder-albums").is_some());
        assert!(cx.debug_bounds("history-placeholder-songs").is_some());

        // Step 3: albums arrives -> Albums renders while Songs keeps placeholder.
        let _ = rel_albums.send(());
        wait_for(cx, "albums landed", |cx| {
            page.read_with(cx, |p, _| p.view.as_ref().unwrap().albums.is_ready())
        });
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-placeholder-albums").is_none());
        assert!(cx.debug_bounds("history-placeholder-songs").is_some());

        // Step 4: songs arrives -> all placeholders gone and full view cached.
        let _ = rel_songs.send(());
        wait_for(cx, "songs landed", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-placeholder-songs").is_none());
        assert!(page.read_with(cx, |p, _| {
            p.find_cached(
                &HistoryWhat::All,
                HistoryWhen::AllTime,
                HistorySort::MostPlayed,
            )
            .is_some()
        }));
    }

    #[gpui::test]
    fn dormant_history_warms_all_time_after_delay_and_opening_reuses_it(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
        replies.extend(empty_list_replies());

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        cx.run_until_parked();
        assert_eq!(
            asked.lock().unwrap().len(),
            0,
            "must not read before WARM_DELAY"
        );

        cx.background_executor.advance_clock(WARM_DELAY);
        wait_for(cx, "background warm completed", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.stream.is_some())
        });
        let warm_calls = asked.lock().unwrap().len();
        assert_eq!(warm_calls, 4);

        // Opening History after warm finished reuses the loaded data with zero extra RPCs:
        // page must stay idle immediately after seen(true), not start a second load.
        page.update(cx, |p, cx| p.seen(true, cx));
        assert!(
            is_idle(&page, cx),
            "opening History after dormant load must stay idle immediately"
        );
        cx.run_until_parked();
        assert_eq!(asked.lock().unwrap().len(), warm_calls);
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            35
        );
    }

    #[gpui::test]
    fn silent_layout_clamp_before_scrollbar_fade_does_not_cancel_back_restore(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (release_back, gate_back) = oneshot::channel();
        let replies = vec![
            reply("history.span:month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(6, 60, 1)),
            reply("history.albums", rich_albums_json(6, 6, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Expanding Artists to 60 makes the page very tall:
            reply("history.artists", rich_artists_json(60, 60, 1)),
            // Back to uncached collapsed MostDays visit (shorter than 60-row Artists;
            // reuses AllTime's span):
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(6, 60, 1)),
                gate: Some(gate_back),
            },
            reply("history.albums", rich_albums_json(6, 6, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(500.)));
        assert!(cx.refresh().is_ok());

        // Expand Artists to 60 and scroll to the bottom (arms 900ms scrollbar fade timer).
        page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
        wait_for(cx, "60 artists loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let scroll = page.read_with(cx, |p, _| p.scroll.clone());
        let tall_max = scroll.read_with(cx, |s, _| s.max());
        assert!(
            tall_max > 1500.,
            "expanded 60-row page must be tall, got {tall_max}"
        );
        scroll.update(cx, |s, cx| s.jump(tall_max, 500., cx));
        let bottom = scroll.read_with(cx, |s, _| s.top());
        assert!(bottom > 1500.);

        // Press Back within 0.9s to an uncached collapsed visit saved at 240.
        let back_visit = HistoryVisit {
            what: HistoryWhat::All,
            when: HistoryWhen::AllTime,
            sort: HistorySort::MostDays,
            expanded: ExpandedLists::default(),
            top: 240.,
        };
        page.update(cx, |p, cx| p.restore(&back_visit, cx));
        // Frame 1 lays out the shorter loading placeholders (updating ScrollState's extent);
        // Frame 2 runs scroll.frame(), silently clamping scroll.top() to the shorter max.
        assert!(cx.refresh().is_ok());
        page.update(cx, |_, cx| cx.notify());
        assert!(cx.refresh().is_ok());
        let clamped = scroll.read_with(cx, |s, _| s.top());
        assert!(clamped < bottom, "shorter content must clamp scroll.top()");

        // Advance past the 900ms scrollbar fade timer: silent clamp must NOT cancel pending_scroll!
        cx.background_executor.advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert!(
            matches!(
                page.read_with(cx, |p, _| p.pending_scroll),
                Some(PendingScroll::WaitingForView { target, .. }) if (target - 240.).abs() < 0.5
            ),
            "scrollbar fade after silent layout clamp must not cancel pending Back restore"
        );

        let _ = release_back.send(());
        wait_for(cx, "restored collapsed visit loaded", |cx| {
            is_idle(&page, cx)
        });
        assert!(cx.refresh().is_ok());
        assert!(cx.refresh().is_ok());
        assert!(
            (scroll.read_with(cx, |s, _| s.top()) - 240.).abs() < 1.,
            "scroll must restore to 240 after layout"
        );
    }

    #[gpui::test]
    fn empty_history_stream_retry_clears_notice_even_when_view_lands_first(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_retry_stream, gate_retry_stream) = oneshot::channel();
        let mut replies = vec![
            // First load: all-music span fails, empty lists succeed.
            err_reply("history.span:month", ErrorCode::Internal, "stream failed"),
        ];
        replies.extend(empty_list_replies());
        // Retry: empty lists land first, THEN empty all-music span succeeds.
        replies.push(GatedReply {
            method: "history.span:month",
            outcome: Ok(empty_span_json()),
            gate: Some(gate_retry_stream),
        });
        replies.extend(empty_list_replies());

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial stream failure settled", |cx| {
            is_idle(&page, cx)
        });
        assert!(page.read_with(cx, |p, _| p.stream_problem.is_some()));

        // Trigger full retry (`load_all`), let lists land while all-music span is still gated.
        page.update(cx, |p, cx| p.load_all(cx));
        wait_for(cx, "retry lists landed first", |cx| {
            page.read_with(cx, |p, _| !p.reading_lists.any_running())
        });
        // Stream hasn't answered yet -> stream_problem must still be present (retrying).
        assert!(page.read_with(cx, |p, _| p.stream_problem.is_some()));

        let _ = rel_retry_stream.send(());
        wait_for(cx, "retry stream succeeded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        assert!(page.read_with(cx, |p, _| p.active_problem().is_none()));
        assert!(cx.debug_bounds("notice").is_none());
    }

    #[gpui::test]
    fn stream_failure_with_view_success_yields_same_state_in_either_order(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        for stream_fails_first in [true, false] {
            let (rel_stream, gate_stream) = oneshot::channel();
            let (rel_span, gate_span) = oneshot::channel();
            let mut replies = vec![
                // Initial load at AllTime succeeds so we can open Year(2016) and test reload.
                reply("history.span:month", two_year_gap_span_json(1)),
            ];
            replies.extend(empty_list_replies());
            replies.push(reply(
                "history.span:day",
                span_json(10, 4, 1, serde_json::json!([])),
            ));
            replies.extend(empty_list_replies());
            // Reload at Year(2016): monthly all-music span fails while 2016's daily span succeeds.
            replies.push(GatedReply {
                method: "history.span:month",
                outcome: Err(RpcError::new(ErrorCode::Internal, "stream failed")),
                gate: Some(gate_stream),
            });
            replies.push(GatedReply {
                method: "history.span:day",
                outcome: Ok(span_json(35, 12, 2, serde_json::json!([]))),
                gate: Some(gate_span),
            });
            replies.extend(empty_list_replies());
            let (net, _) = gated_hub(replies, None);
            let link = cx.update(crate::link::unlinked);
            let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
            link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
            wait_for(cx, "initial settled", |cx| is_idle(&page, cx));
            page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
            wait_for(cx, "2016 settled", |cx| is_idle(&page, cx));

            page.update(cx, |p, cx| p.load_all(cx));
            if stream_fails_first {
                let _ = rel_stream.send(());
                wait_for(cx, "stream failed first", |cx| {
                    page.read_with(cx, |p, _| p.reading_stream.is_none())
                });
                let _ = rel_span.send(());
            } else {
                let _ = rel_span.send(());
                wait_for(cx, "view succeeded first", |cx| {
                    page.read_with(cx, |p, _| !p.reading_any_view())
                });
                let _ = rel_stream.send(());
            }
            wait_for(cx, "both reads settled", |cx| is_idle(&page, cx));
            page.read_with(cx, |p, _| {
                assert!(
                    p.stream_problem.is_some(),
                    "stream error must persist (first={stream_fails_first})"
                );
                assert!(p.span_problem().is_none());
                assert_eq!(
                    p.view.as_ref().unwrap().span_ready().unwrap().plays,
                    35,
                    "view data must persist (first={stream_fails_first})"
                );
            });
        }
    }

    #[gpui::test]
    fn reload_partial_arrival_is_never_cached_mixed_with_stale_lists(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_reload_artists, gate_reload_artists) = oneshot::channel();
        let replies = vec![
            // Initial All time load (rev 1, artists total = 40):
            reply("history.span:month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(6, 40, 1)),
            reply("history.albums", rich_albums_json(6, 10, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Reload after library change (rev 2): span arrives before artists!
            reply(
                "history.span:month",
                serde_json::json!({
                    "plays": 36,
                    "days": 13,
                    "undated": 0,
                    "todayDate": "2018-12-01",
                    "series": [{"name": "2016", "cohortYear": 2016, "plays": 36}],
                    "buckets": [
                        {
                            "period": "2016-03", "plays": 11, "days": 5,
                            "layers": [{"series": 0, "plays": 11}],
                        },
                        {
                            "period": "2018-03", "plays": 25, "days": 8,
                            "layers": [{"series": 0, "plays": 25}],
                        },
                    ],
                    "libraryRevision": 2,
                }),
            ),
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(6, 41, 2)),
                gate: Some(gate_reload_artists),
            },
            reply("history.albums", rich_albums_json(6, 10, 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
            // Year 2016:
            reply(
                "history.span:day",
                span_json(10, 4, 2, serde_json::json!([])),
            ),
            reply("history.artists", rich_artists_json(2, 2, 2)),
            reply("history.albums", rich_albums_json(2, 2, 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
            // Back to All time reuses rev 2 span and fetches fresh rev 2 lists (total 41):
            reply("history.artists", rich_artists_json(6, 41, 2)),
            reply("history.albums", rich_albums_json(6, 10, 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));

        // Trigger reload (rev 2):
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "reloaded span landed while artists still gated", |cx| {
            page.read_with(cx, |p, _| {
                p.view
                    .as_deref()
                    .and_then(ViewSnapshot::span_ready)
                    .is_some_and(|s| s.plays == 36)
                    && p.reading_lists.slot(ListKind::Artists).is_some()
            })
        });
        assert!(
            page.read_with(cx, |p, _| p
                .find_cached(
                    &HistoryWhat::All,
                    HistoryWhen::AllTime,
                    HistorySort::MostPlayed
                )
                .is_none()),
            "partial reload snapshot must never be cached"
        );

        // Navigate away to Year 2016 while artists reload is still in flight, then Back.
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        let _ = rel_reload_artists.send(());
        wait_for(cx, "year 2016 loaded", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
        wait_for(cx, "All time reloaded cleanly on Back", |cx| {
            is_idle(&page, cx)
        });
        let total = page.read_with(cx, |p, _| {
            p.view.as_ref().unwrap().artists.ready().unwrap().total
        });
        assert_eq!(
            total, 41,
            "Back must show reloaded artists total 41, not 40"
        );
    }

    #[gpui::test]
    fn collapsing_list_during_reload_still_refreshes_it(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_reload_artists, gate_reload_artists) = oneshot::channel();
        let replies = vec![
            // Initial load (total 40) + expand Artists to 60:
            reply("history.span:month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(6, 40, 1)),
            reply("history.albums", rich_albums_json(6, 10, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply("history.artists", rich_artists_json(60, 40, 1)),
            // Reload (rev 2, total 41):
            reply("history.span:month", two_year_gap_span_json(2)),
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(60, 41, 2)),
                gate: Some(gate_reload_artists),
            },
            reply("history.albums", rich_albums_json(6, 10, 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
        wait_for(cx, "artists expanded", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .unwrap()
                .artists
                .ready()
                .unwrap()
                .total),
            40
        );

        // Library change starts reload; collapse Artists while the refresh is in flight.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "artists refresh in flight", |cx| {
            page.read_with(cx, |p, _| p.reading_lists.is_refresh(ListKind::Artists))
        });

        page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
        assert!(
            page.read_with(cx, |p, _| !p.expanded.artists
                && p.reading_lists.is_refresh(ListKind::Artists)),
            "collapsing must not cancel an in-flight refresh"
        );

        let _ = rel_reload_artists.send(());
        wait_for(cx, "reload settled", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .unwrap()
                .artists
                .ready()
                .unwrap()
                .total),
            41,
            "collapsed list must still receive its refreshed total 41"
        );
    }

    #[gpui::test]
    fn stream_failure_while_hidden_retries_and_shows_notice_on_return(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_first_stream, gate_first_stream) = oneshot::channel();
        let replies = vec![
            GatedReply {
                method: "history.span:month",
                outcome: Err(RpcError::new(ErrorCode::Internal, "stream down")),
                gate: Some(gate_first_stream),
            },
            reply("history.artists", rich_artists_json(3, 3, 1)),
            reply("history.albums", rich_albums_json(3, 3, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Auto-retry when returning to History also fails -> notice must show:
            err_reply("history.span:month", ErrorCode::Internal, "still down"),
            // Clicking Try again succeeds -> river draws and notice clears:
            reply("history.span:month", two_year_gap_span_json(1)),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "lists loaded while stream gated", |cx| {
            page.read_with(cx, |p, _| {
                !p.reading_lists.any_running() && p.reading_stream.is_some()
            })
        });

        // Switch away to Library before stream answers, then let stream fail while hidden.
        page.update(cx, |p, cx| p.seen(false, cx));
        let _ = rel_first_stream.send(());
        wait_for(cx, "hidden stream failure recorded", |cx| {
            page.read_with(cx, |p, _| p.reading_stream.is_none())
        });
        assert!(
            page.read_with(cx, |p, _| p.stream_problem.is_some()),
            "failure while hidden must be recorded in its real slot"
        );

        // Return to History -> auto-retries stream once; when that also fails, notice is shown.
        page.update(cx, |p, cx| p.seen(true, cx));
        assert!(
            page.read_with(cx, |p, _| p.reading_stream.is_some()),
            "returning to History must auto-retry failed stream once"
        );
        wait_for(cx, "auto-retry failed", |cx| is_idle(&page, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-stream-notice").is_some());
        let retry = cx.debug_bounds("try-again").unwrap();

        cx.simulate_click(retry.center(), gpui::Modifiers::none());
        wait_for(cx, "manual retry succeeded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        assert!(page.read_with(cx, |p, _| p.stream.is_some() && p.stream_problem.is_none()));
        assert!(cx.debug_bounds("history-stream-notice").is_none());
    }

    #[gpui::test]
    fn opening_history_while_dormant_load_in_flight_adopts_reads(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_stream, gate_stream) = oneshot::channel();
        let (rel_artists, gate_artists) = oneshot::channel();
        let (rel_albums, gate_albums) = oneshot::channel();
        let (rel_songs, gate_songs) = oneshot::channel();
        let replies = vec![
            GatedReply {
                method: "history.span:month",
                outcome: Ok(two_year_gap_span_json(1)),
                gate: Some(gate_stream),
            },
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(3, 3, 1)),
                gate: Some(gate_artists),
            },
            GatedReply {
                method: "history.albums",
                outcome: Ok(rich_albums_json(3, 3, 1)),
                gate: Some(gate_albums),
            },
            GatedReply {
                method: "history.songs",
                outcome: Ok(serde_json::json!({
                    "songs": [], "total": 0, "libraryRevision": 1
                })),
                gate: Some(gate_songs),
            },
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        cx.background_executor.advance_clock(WARM_DELAY);
        wait_for(cx, "dormant load started", |cx| {
            page.read_with(cx, |p, _| {
                p.reading_stream.is_some() && p.reading_any_view()
            })
        });

        // Open History in Shell's real order (restore before seen) while all 4 reads
        // are in flight: must adopt them, never cancel and restart!
        page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
        page.update(cx, |p, cx| p.seen(true, cx));
        let _ = rel_stream.send(());
        let _ = rel_artists.send(());
        let _ = rel_albums.send(());
        let _ = rel_songs.send(());
        wait_for(cx, "adopted reads settled", |cx| is_idle(&page, cx));

        let calls = asked.lock().unwrap();
        let count = |m: &str| calls.iter().filter(|(method, _)| method == m).count();
        assert_eq!(count("history.stream"), 0);
        assert_eq!(count("history.span"), 1);
        assert_eq!(count("history.artists"), 1);
        assert_eq!(count("history.albums"), 1);
        assert_eq!(count("history.songs"), 1);
    }

    #[gpui::test]
    fn span_failure_during_reload_keeps_loaded_lists_on_screen(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let replies = vec![
            reply("history.span:month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(3, 3, 1)),
            reply("history.albums", rich_albums_json(3, 3, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Open Year(2016):
            reply(
                "history.span:day",
                span_json(10, 4, 1, serde_json::json!([])),
            ),
            reply("history.artists", rich_artists_json(3, 3, 1)),
            reply("history.albums", rich_albums_json(3, 3, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Background reload at Year(2016): all-music span & lists succeed, daily span fails!
            reply("history.span:month", two_year_gap_span_json(2)),
            err_reply("history.span:day", ErrorCode::Internal, "span busy"),
            reply("history.artists", rich_artists_json(4, 4, 2)),
            reply("history.albums", rich_albums_json(3, 3, 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));

        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "reload with span failure settled", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.span_problem().is_some())
        });

        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-span-notice").is_some());
        assert!(cx.debug_bounds("history-stream-notice").is_none());
        assert!(cx.debug_bounds("header-facts").is_none());
        // Loaded lists stay on screen (Artists/Albums rendered, not replaced by full-page notice):
        assert!(cx.debug_bounds("history-placeholder-artists").is_none());
        page.read_with(cx, |p, _| {
            let v = p.view.as_ref().unwrap();
            assert!(v.span.is_failed());
            assert_eq!(v.artists.ready().unwrap().total, 4);
            assert_eq!(v.albums.ready().unwrap().total, 3);
        });
    }

    #[gpui::test]
    fn stream_and_span_both_failing_with_data_shows_single_notice(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let replies = vec![
            reply("history.span:month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(3, 3, 1)),
            reply("history.albums", rich_albums_json(3, 3, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Open Year(2016) so river (month span) and year (day span) are distinct reads:
            reply(
                "history.span:day",
                span_json(10, 4, 1, serde_json::json!([])),
            ),
            reply("history.artists", rich_artists_json(3, 3, 1)),
            reply("history.albums", rich_albums_json(3, 3, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Reload at Year(2016): monthly river and daily year spans fail while lists succeed.
            err_reply("history.span:month", ErrorCode::Internal, "stream busy"),
            err_reply("history.span:day", ErrorCode::Internal, "span busy"),
            reply("history.artists", rich_artists_json(3, 3, 2)),
            reply("history.albums", rich_albums_json(3, 3, 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
            // Single notice retry recovers both spans without reloading lists:
            reply("history.span:month", two_year_gap_span_json(2)),
            reply(
                "history.span:day",
                span_json(12, 5, 2, serde_json::json!([])),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "2016 settled", |cx| is_idle(&page, cx));

        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "both stream and span failed", |cx| {
            is_idle(&page, cx)
                && page.read_with(cx, |p, _| {
                    p.stream_problem.is_some() && p.span_problem().is_some()
                })
        });

        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-stream-notice").is_some());
        assert!(
            cx.debug_bounds("history-span-notice").is_none(),
            "must show one notice when both stream and span fail with data on screen"
        );

        let before_retry = asked.lock().unwrap().len();
        let retry = cx.debug_bounds("try-again").unwrap();
        cx.simulate_click(retry.center(), gpui::Modifiers::none());
        wait_for(cx, "retry recovered stream and span", |cx| {
            is_idle(&page, cx)
        });
        assert!(page.read_with(cx, |p, _| p.active_problem().is_none()));
        let after: Vec<(String, Value)> = asked.lock().unwrap()[before_retry..].to_vec();
        assert_eq!(after.len(), 2);
        assert!(
            after
                .iter()
                .any(|(m, p)| m == "history.span" && p["by"] == "month")
        );
        assert!(
            after
                .iter()
                .any(|(m, p)| m == "history.span" && p["by"] == "day")
        );
    }

    #[gpui::test]
    fn dormant_library_change_reloads_when_opened_and_pre_warm_event_keeps_warm(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let mut replies = vec![
            // Warm after pre-warm library event still runs at rev 2:
            reply(
                "history.span:month",
                serde_json::json!({
                    "plays": 40,
                    "days": 14,
                    "undated": 0,
                    "todayDate": "2018-12-01",
                    "series": [{"name": "2016", "cohortYear": 2016, "plays": 40}],
                    "buckets": [{
                        "period": "2016-03", "plays": 40, "days": 14,
                        "layers": [{"series": 0, "plays": 40}],
                    }],
                    "libraryRevision": 2,
                }),
            ),
        ];
        replies.extend(empty_list_replies());
        // Post-warm library event (rev 3) triggers reload when opened:
        replies.push(reply(
            "history.span:month",
            serde_json::json!({
                "plays": 45,
                "days": 15,
                "undated": 0,
                "todayDate": "2018-12-01",
                "series": [{"name": "2016", "cohortYear": 2016, "plays": 45}],
                "buckets": [{
                    "period": "2016-03", "plays": 45, "days": 15,
                    "layers": [{"series": 0, "plays": 45}],
                }],
                "libraryRevision": 3,
            }),
        ));
        replies.extend(empty_list_replies());

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));

        // Library event during first 2 s must NOT cancel the warm timer:
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.background_executor.advance_clock(WARM_DELAY);
        wait_for(cx, "warm still fired after early library event", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.stream.is_some())
        });
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            40
        );

        // Library event after warm finished marks page stale while hidden:
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 3,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        page.update(cx, |p, cx| p.seen(true, cx));
        assert!(
            !is_idle(&page, cx),
            "opening History after dormant library change must start a reload"
        );
        wait_for(cx, "reloaded rev 3", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            45
        );
    }

    #[gpui::test]
    fn dormant_warm_never_runs_while_visible(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let mut replies = vec![err_reply("history.span:month", ErrorCode::Internal, "down")];
        replies.extend(empty_list_replies());

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));

        // Show page BEFORE WARM_DELAY: initial load runs (all-music span fails -> stream is None).
        page.update(cx, |p, cx| p.seen(true, cx));
        wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
        let calls_after_open = asked.lock().unwrap().len();
        assert_eq!(calls_after_open, 4);
        assert!(page.read_with(cx, |p, _| p.stream.is_none()));

        // Advance past WARM_DELAY while visible: dormant timer must NOT fire!
        cx.background_executor
            .advance_clock(WARM_DELAY + Duration::from_secs(1));
        cx.run_until_parked();
        assert!(is_idle(&page, cx));
        assert_eq!(asked.lock().unwrap().len(), calls_after_open);
    }

    #[gpui::test]
    fn list_success_does_not_clear_span_failure_and_span_retry_skips_healthy_lists(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_artists, gate_artists) = oneshot::channel();
        let replies = vec![
            reply("history.span:month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(3, 3, 1)),
            reply("history.albums", rich_albums_json(3, 3, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Year(2016): daily span fails while artists is gated.
            err_reply("history.span:day", ErrorCode::Internal, "span failed"),
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(3, 3, 1)),
                gate: Some(gate_artists),
            },
            reply("history.albums", rich_albums_json(3, 3, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Retry of span alone:
            reply(
                "history.span:day",
                span_json(10, 4, 1, serde_json::json!([])),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time settled", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "span failed while artists gated", |cx| {
            page.read_with(cx, |p, _| {
                p.span_problem().is_some() && p.reading_lists.slot(ListKind::Artists).is_some()
            })
        });

        // Artists succeeds AFTER span failed -> span error must remain!
        let _ = rel_artists.send(());
        wait_for(cx, "artists succeeded", |cx| is_idle(&page, cx));
        assert!(
            page.read_with(cx, |p, _| p.span_problem().is_some()),
            "a list succeeding must not clear the span error"
        );

        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(1200.)));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-span-notice").is_some());

        // Clicking Try again on span notice must call ONLY history.span, not any healthy list!
        let before_retry = asked.lock().unwrap().len();
        let retry = cx.debug_bounds("try-again").unwrap();
        cx.simulate_click(retry.center(), gpui::Modifiers::none());
        wait_for(cx, "span retry settled", |cx| is_idle(&page, cx));
        let retry_calls: Vec<String> = asked.lock().unwrap()[before_retry..]
            .iter()
            .map(|(m, _)| m.clone())
            .collect();
        assert_eq!(retry_calls, vec!["history.span".to_owned()]);
        assert!(page.read_with(cx, |p, _| p.span_problem().is_none()));
    }

    #[gpui::test]
    fn sort_change_reloads_lists_after_stream_failure_and_mismatched_view_draws_placeholders(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let replies = vec![
            // Initial load: all-music span fails, Most played lists succeed.
            err_reply("history.span:month", ErrorCode::Internal, "stream down"),
            reply("history.artists", rich_artists_json(3, 40, 1)),
            reply("history.albums", rich_albums_json(3, 10, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Switching to Most days must reload lists even with all-music span failed:
            reply("history.artists", rich_artists_json(3, 42, 1)),
            reply("history.albums", rich_albums_json(3, 11, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| HistoryPage::new_dormant(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        // Shell's real open order: restore before seen(true).
        page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
        page.update(cx, |p, cx| p.seen(true, cx));
        wait_for(cx, "initial lists loaded under failed stream", |cx| {
            is_idle(&page, cx)
        });
        assert!(page.read_with(cx, |p, _| p.stream.is_none() && p.stream_problem.is_some()));

        // Verify render_body never renders lists for a view whose sort disagrees with page.sort.
        page.update(cx, |p, _| p.sort = HistorySort::MostDays);
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-placeholder-artists").is_some());
        assert!(cx.debug_bounds("history-placeholder-albums").is_some());
        assert!(cx.debug_bounds("history-placeholder-songs").is_some());

        // Restore sort to MostPlayed, then click Most days via set_sort: must reload lists.
        page.update(cx, |p, _| p.sort = HistorySort::MostPlayed);
        let before = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.set_sort(HistorySort::MostDays, cx));
        wait_for(cx, "Most days loaded under failed stream", |cx| {
            is_idle(&page, cx)
        });

        let calls = asked.lock().unwrap();
        assert_eq!(
            calls[before..]
                .iter()
                .filter(|(m, p)| m == "history.artists" && p["order"] == "days")
                .count(),
            1,
            "switching to Most days must issue a Most days list read even when stream failed"
        );
        page.read_with(cx, |p, _| {
            let v = p.view.as_ref().unwrap();
            assert_eq!(v.sort, HistorySort::MostDays);
            assert_eq!(v.artists.ready().unwrap().total, 42);
            assert_eq!(v.albums.ready().unwrap().total, 11);
        });
    }

    #[gpui::test]
    fn returning_after_stream_failure_while_view_loading_finishes_span_and_lists(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_artists, gate_artists) = oneshot::channel();
        let (rel_albums, gate_albums) = oneshot::channel();
        let (rel_songs, gate_songs) = oneshot::channel();
        let replies = vec![
            err_reply("history.span:month", ErrorCode::Internal, "stream down"),
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(3, 40, 1)),
                gate: Some(gate_artists),
            },
            GatedReply {
                method: "history.albums",
                outcome: Ok(rich_albums_json(3, 10, 1)),
                gate: Some(gate_albums),
            },
            GatedReply {
                method: "history.songs",
                outcome: Ok(serde_json::json!({
                    "songs": [], "total": 0, "libraryRevision": 1
                })),
                gate: Some(gate_songs),
            },
            // Auto-retry of failed all-music span when returning to History:
            reply("history.span:month", two_year_gap_span_json(1)),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "stream failed while lists are in flight", |cx| {
            page.read_with(cx, |p, _| {
                p.stream_problem.is_some()
                    && p.reading_stream.is_none()
                    && p.reading_lists.any_running()
            })
        });

        // Switch away to another tab, then return in Shell's real order (restore then seen).
        page.update(cx, |p, cx| p.seen(false, cx));
        page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
        page.update(cx, |p, cx| p.seen(true, cx));

        let _ = rel_artists.send(());
        let _ = rel_albums.send(());
        let _ = rel_songs.send(());
        wait_for(cx, "lists and retried span settled", |cx| {
            is_idle(&page, cx)
        });

        page.read_with(cx, |p, _| {
            let v = p.view.as_ref().unwrap();
            assert_eq!(v.span_ready().unwrap().plays, 35);
            assert_eq!(v.artists.ready().unwrap().total, 40);
            assert_eq!(v.albums.ready().unwrap().total, 10);
            assert!(p.stream.is_some() && p.stream_problem.is_none());
        });
        let calls = asked.lock().unwrap();
        let count = |m: &str| calls.iter().filter(|(method, _)| method == m).count();
        assert_eq!(count("history.span"), 2);
        assert_eq!(count("history.artists"), 1);
        assert_eq!(count("history.albums"), 1);
        assert_eq!(count("history.songs"), 1);
    }

    #[gpui::test]
    fn cache_hit_restore_then_partial_reload_is_never_cached(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_reload_artists, gate_reload_artists) = oneshot::channel();
        let replies = vec![
            // Initial All time (rev 1, total 40):
            reply("history.span:month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(6, 40, 1)),
            reply("history.albums", rich_albums_json(6, 10, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Year 2016:
            reply(
                "history.span:day",
                span_json(10, 4, 1, serde_json::json!([])),
            ),
            reply("history.artists", rich_artists_json(2, 2, 1)),
            reply("history.albums", rich_albums_json(2, 2, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Reload after Back cache-hit (rev 2): span arrives while artists is still gated!
            reply(
                "history.span:month",
                serde_json::json!({
                    "plays": 36,
                    "days": 13,
                    "undated": 0,
                    "todayDate": "2018-12-01",
                    "series": [{"name": "2016", "cohortYear": 2016, "plays": 36}],
                    "buckets": [
                        {
                            "period": "2016-03", "plays": 11, "days": 5,
                            "layers": [{"series": 0, "plays": 11}],
                        },
                        {
                            "period": "2018-03", "plays": 25, "days": 8,
                            "layers": [{"series": 0, "plays": 25}],
                        },
                    ],
                    "libraryRevision": 2,
                }),
            ),
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(6, 41, 2)),
                gate: Some(gate_reload_artists),
            },
            reply("history.albums", rich_albums_json(6, 10, 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
            // Year 2016 after navigating away during partial reload:
            reply(
                "history.span:day",
                span_json(10, 4, 2, serde_json::json!([])),
            ),
            reply("history.artists", rich_artists_json(2, 2, 2)),
            reply("history.albums", rich_albums_json(2, 2, 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
            // Back to All time reuses rev 2 all-music span and reloads rev 2 lists (total 41):
            reply("history.artists", rich_artists_json(6, 41, 2)),
            reply("history.albums", rich_albums_json(6, 10, 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial All time cached", |cx| is_idle(&page, cx));

        // Visit 2016, then restore All time via cache hit:
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
        assert!(is_idle(&page, cx), "All time restore must hit cache");

        // Trigger reload (rev 2) from the cache-hit view:
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "reloaded span landed while artists still gated", |cx| {
            page.read_with(cx, |p, _| {
                p.view
                    .as_deref()
                    .and_then(ViewSnapshot::span_ready)
                    .is_some_and(|s| s.plays == 36)
                    && p.reading_lists.slot(ListKind::Artists).is_some()
            })
        });
        assert!(
            page.read_with(cx, |p, _| p
                .find_cached(
                    &HistoryWhat::All,
                    HistoryWhen::AllTime,
                    HistorySort::MostPlayed
                )
                .is_none()),
            "partial reload over a cache-hit view must never be cached"
        );

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        let _ = rel_reload_artists.send(());
        wait_for(cx, "2016 reloaded", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
        wait_for(cx, "All time reloaded cleanly on Back", |cx| {
            is_idle(&page, cx)
        });
        let total = page.read_with(cx, |p, _| {
            p.view.as_ref().unwrap().artists.ready().unwrap().total
        });
        assert_eq!(total, 41);
    }

    #[gpui::test]
    fn adoption_does_not_retry_failed_expanded_list_as_expand(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_span, gate_span) = oneshot::channel();
        let replies = vec![
            GatedReply {
                method: "history.span:month",
                outcome: Ok(two_year_gap_span_json(1)),
                gate: Some(gate_span),
            },
            err_reply("history.artists", ErrorCode::Internal, "artists down"),
            reply("history.albums", rich_albums_json(6, 10, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        // Start with Artists expanded before the load begins.
        page.update(cx, |p, _| p.expanded.artists = true);
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "artists failed while span still in flight", |cx| {
            page.read_with(cx, |p, _| {
                p.reading_stream.is_some()
                    && p.reading_lists.slot(ListKind::Artists).is_none()
                    && p.view.as_ref().is_some_and(|v| v.artists.is_failed())
            })
        });

        let visit = page.read_with(cx, |p, cx| p.visit(cx));
        assert!(visit.expanded.artists);

        // Switch away and return while span is still in flight: adoption must NOT
        // treat the failed expanded Artists slot as a missing expansion read.
        page.update(cx, |p, cx| p.seen(false, cx));
        page.update(cx, |p, cx| p.restore(&visit, cx));
        page.update(cx, |p, cx| p.seen(true, cx));

        let _ = rel_span.send(());
        wait_for(cx, "span settled", |cx| is_idle(&page, cx));

        let artists_calls = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "history.artists")
            .count();
        assert_eq!(artists_calls, 1, "failed expanded list must be read once");
        page.read_with(cx, |p, _| {
            assert!(p.expanded.artists, "list must stay expanded");
            assert!(p.view.as_ref().unwrap().artists.is_failed());
        });
    }

    #[gpui::test]
    fn sort_change_while_reads_in_flight_reloads_new_sort(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_old_artists, gate_old_artists) = oneshot::channel();
        let replies = vec![
            reply("history.span:month", two_year_gap_span_json(1)),
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(3, 40, 1)),
                gate: Some(gate_old_artists),
            },
            reply("history.albums", rich_albums_json(3, 10, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Most days reload issued while Most played artists read is still in flight:
            reply("history.artists", rich_artists_json(3, 42, 1)),
            reply("history.albums", rich_albums_json(3, 11, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "Most played artists parked on server", |cx| {
            page.read_with(cx, |p, _| p.reading_lists.slot(ListKind::Artists).is_some())
                && asked
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(m, p)| m == "history.artists" && p["order"] == "plays")
        });

        page.update(cx, |p, cx| p.set_sort(HistorySort::MostDays, cx));
        let _ = rel_old_artists.send(());
        wait_for(cx, "Most days loaded", |cx| is_idle(&page, cx));

        let days_calls = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p)| m == "history.artists" && p["order"] == "days")
            .count();
        assert_eq!(days_calls, 1, "changing sort mid-load must read Most days");
        page.read_with(cx, |p, _| {
            let v = p.view.as_ref().unwrap();
            assert_eq!(v.sort, HistorySort::MostDays);
            assert_eq!(v.artists.ready().unwrap().total, 42);
        });
    }

    #[gpui::test]
    fn empty_library_loads_lists_after_first_plays_arrive(cx: &mut gpui::TestAppContext) {
        use ritornel_contract::ErrorReason;

        cx.executor().allow_parking();
        let no_lib = |method: &'static str| GatedReply {
            method,
            outcome: Err(RpcError::new(ErrorCode::Unavailable, "no library")
                .with_reason(ErrorReason::NoLibrary)),
            gate: None,
        };
        let replies = vec![
            no_lib("history.span:month"),
            no_lib("history.artists"),
            no_lib("history.albums"),
            no_lib("history.songs"),
            // First plays arrive on rev 1:
            reply(
                "history.span:month",
                serde_json::json!({
                    "plays": 12,
                    "days": 4,
                    "undated": 0,
                    "todayDate": "2018-12-01",
                    "series": [{"name": "2018", "cohortYear": 2018, "plays": 12}],
                    "buckets": [{
                        "period": "2018-03", "plays": 12, "days": 4,
                        "layers": [{"series": 0, "plays": 12}],
                    }],
                    "libraryRevision": 1,
                }),
            ),
            reply("history.artists", rich_artists_json(3, 8, 1)),
            reply("history.albums", rich_albums_json(3, 5, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "unheld state recorded", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.unheld)
        });

        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 1,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "lists loaded after first plays", |cx| {
            is_idle(&page, cx)
        });

        page.read_with(cx, |p, _| {
            assert!(!p.unheld);
            let v = p.view.as_ref().unwrap();
            assert_eq!(v.span_ready().unwrap().plays, 12);
            assert_eq!(v.artists.ready().unwrap().total, 8);
            assert_eq!(v.albums.ready().unwrap().total, 5);
        });
    }

    #[gpui::test]
    fn adoption_upgrades_collapsed_refresh_and_expands_ready_list(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_span, gate_span) = oneshot::channel();
        let (rel_artists_collapsed, gate_artists_collapsed) = oneshot::channel();
        let replies = vec![
            // Dormant warm (collapsed): span & artists gated, albums & songs finish immediately.
            GatedReply {
                method: "history.span:month",
                outcome: Ok(two_year_gap_span_json(1)),
                gate: Some(gate_span),
            },
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(6, 40, 1)),
                gate: Some(gate_artists_collapsed),
            },
            reply("history.albums", rich_albums_json(6, 20, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Adoption upgrades in-flight collapsed Artists refresh to 60 and expands ready Albums:
            reply("history.artists", rich_artists_json(40, 40, 1)),
            reply("history.albums", rich_albums_json(20, 20, 1)),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        cx.background_executor.advance_clock(WARM_DELAY);
        wait_for(
            cx,
            "albums ready while span and artists still gated",
            |cx| {
                page.read_with(cx, |p, _| {
                    p.reading_stream.is_some()
                        && p.reading_lists.is_refresh(ListKind::Artists)
                        && p.reading_lists.slot(ListKind::Albums).is_none()
                        && p.view.as_ref().is_some_and(|v| v.albums.is_ready())
                })
            },
        );

        let expanded_visit = HistoryVisit {
            expanded: ExpandedLists {
                artists: true,
                albums: true,
                songs: false,
            },
            ..HistoryVisit::default()
        };
        page.update(cx, |p, cx| p.restore(&expanded_visit, cx));
        page.update(cx, |p, cx| p.seen(true, cx));
        let _ = rel_artists_collapsed.send(());
        let _ = rel_span.send(());
        wait_for(cx, "adopted and expanded lists settled", |cx| {
            is_idle(&page, cx)
        });

        page.read_with(cx, |p, _| {
            let v = p.view.as_ref().unwrap();
            assert_eq!(v.artists.ready().unwrap().loaded_limit, EXPANDED_LIMIT);
            assert_eq!(v.albums.ready().unwrap().loaded_limit, EXPANDED_LIMIT);
        });
        let calls = asked.lock().unwrap();
        assert_eq!(
            calls.iter().filter(|(m, _)| m == "history.span").count(),
            1,
            "span must be adopted without restarting"
        );
        assert!(
            calls
                .iter()
                .any(|(m, p)| m == "history.artists" && p["limit"] == EXPANDED_LIMIT)
        );
        assert!(
            calls
                .iter()
                .any(|(m, p)| m == "history.albums" && p["limit"] == EXPANDED_LIMIT)
        );
    }

    #[gpui::test]
    fn incomplete_view_is_not_cached_and_placeholder_reads_total_from_cache(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_days_artists, gate_days_artists) = oneshot::channel();
        let replies = vec![
            // Initial Most played (8 artists) -> complete and cached:
            reply("history.span:month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(6, 8, 1)),
            reply("history.albums", rich_albums_json(6, 10, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Most days (reuses AllTime's span): songs fails while other lists succeed:
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(6, 8, 1)),
                gate: Some(gate_days_artists),
            },
            reply("history.albums", rich_albums_json(6, 10, 1)),
            err_reply("history.songs", ErrorCode::Internal, "songs down"),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "Most played cached", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.set_sort(HistorySort::MostDays, cx));
        wait_for(cx, "Most days artists loading", |cx| {
            page.read_with(cx, |p, _| p.reading_lists.slot(ListKind::Artists).is_some())
        });
        // While MostDays is loading, placeholder total comes from the cached MostPlayed snapshot:
        assert_eq!(
            page.read_with(cx, |p, _| {
                views::music_placeholder_rows(true, p.known_list_total(ListKind::Artists))
            }),
            8
        );

        let _ = rel_days_artists.send(());
        wait_for(cx, "Most days settled with failed songs", |cx| {
            is_idle(&page, cx)
        });
        assert!(
            page.read_with(cx, |p, _| p
                .find_cached(
                    &HistoryWhat::All,
                    HistoryWhen::AllTime,
                    HistorySort::MostDays
                )
                .is_none()),
            "incomplete view with failed list must never be cached"
        );
    }

    fn test_jpeg(rgb: [u8; 3]) -> Vec<u8> {
        let mut body = Vec::new();
        let img = image::RgbImage::from_pixel(32, 32, image::Rgb(rgb));
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut body, 90)
            .encode_image(&img)
            .unwrap();
        body
    }

    enum ArtReply {
        Ok(Vec<u8>),
        NotFound,
        Error,
    }

    /// Loopback HTTP art server responding per image id and recording requested ids.
    fn art_server(
        routes: std::collections::HashMap<Id, ArtReply>,
    ) -> (std::net::SocketAddr, Arc<Mutex<Vec<String>>>) {
        use std::collections::HashMap;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
        let routes: Arc<HashMap<String, ArtReply>> = Arc::new(
            routes
                .into_iter()
                .map(|(id, reply)| (ritornel_contract::ImageId::from(id).to_string(), reply))
                .collect(),
        );
        let prefix = format!("{}/", ritornel_contract::route::IMAGES);
        let addr = crate::net::rt().block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let seen_req = Arc::clone(&seen_bg);
                    let routes = Arc::clone(&routes);
                    let prefix = prefix.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("");
                        let id = path
                            .split('?')
                            .next()
                            .unwrap_or(path)
                            .trim_start_matches(prefix.as_str())
                            .split('/')
                            .next()
                            .unwrap_or("")
                            .to_owned();
                        seen_req.lock().unwrap().push(id.clone());
                        match routes.get(&id) {
                            Some(ArtReply::Ok(bytes)) => {
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\
                                     Connection: close\r\n\r\n",
                                    bytes.len()
                                );
                                let _ = stream.write_all(head.as_bytes()).await;
                                let _ = stream.write_all(bytes).await;
                            }
                            Some(ArtReply::Error) => {
                                let _ = stream
                                    .write_all(
                                        b"HTTP/1.1 500 Internal Server Error\r\n\
                                          Content-Length: 0\r\nConnection: close\r\n\r\n",
                                    )
                                    .await;
                            }
                            Some(ArtReply::NotFound) | None => {
                                let _ = stream
                                    .write_all(
                                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\
                                          Connection: close\r\n\r\n",
                                    )
                                    .await;
                            }
                        }
                    });
                }
            });
            addr
        });
        (addr, seen)
    }

    fn custom_artist(
        idx: usize,
        artist_id: Option<ritornel_contract::ArtistId>,
        image_id: Option<Id>,
        portrait: Option<bool>,
        dominant_color: Option<ritornel_contract::DominantColor>,
    ) -> HeardArtist {
        HeardArtist {
            key: format!("artist-{idx}"),
            name: format!("Artist {idx}"),
            artist_id,
            subject: Some(HistorySubject::Artist {
                artist_id,
                key: artist_id.is_none().then(|| format!("artist-{idx}")),
            }),
            image_id: image_id.map(Into::into),
            portrait,
            dominant_color,
            heard: Heard {
                plays: (100 - idx) as u64,
                days: Some(10),
                ..Default::default()
            },
        }
    }

    fn custom_album(
        idx: usize,
        release_group_id: Option<ritornel_contract::ReleaseGroupId>,
        image_id: Option<Id>,
        dominant_color: Option<ritornel_contract::DominantColor>,
    ) -> HeardAlbum {
        HeardAlbum {
            artist_key: format!("artist-{idx}"),
            key: format!("album-{idx}"),
            name: format!("Album {idx}"),
            artist_name: format!("Artist {idx}"),
            release_group_id,
            subject: Some(HistorySubject::Album {
                album: release_group_id.map(|id| ritornel_contract::AlbumRef::ReleaseGroup { id }),
                artist_key: release_group_id.is_none().then(|| format!("artist-{idx}")),
                key: release_group_id.is_none().then(|| format!("album-{idx}")),
            }),
            artist_subject: None,
            image_id: image_id.map(Into::into),
            dominant_color,
            heard: Heard {
                plays: (80 - idx) as u64,
                days: Some(8),
                ..Default::default()
            },
        }
    }

    fn artists_payload(artists: Vec<HeardArtist>, rev: u64) -> Value {
        let total = artists.len() as u64;
        serde_json::to_value(HeardArtists {
            artists,
            total,
            library_revision: rev,
        })
        .unwrap()
    }

    fn albums_payload(albums: Vec<HeardAlbum>, rev: u64) -> Value {
        let total = albums.len() as u64;
        serde_json::to_value(HeardAlbums {
            albums,
            total,
            library_revision: rev,
        })
        .unwrap()
    }

    #[gpui::test]
    fn picture_says_nothing_about_library_and_does_not_change_row_size(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::collections::HashMap;

        cx.executor().allow_parking();
        let img_artist = Id::from_bytes([0x61; 16]);
        let img_album = Id::from_bytes([0x62; 16]);
        let lib_artist = Id::from_bytes([0x63; 16]);
        let lib_album = Id::from_bytes([0x64; 16]);
        let color = ritornel_contract::DominantColor {
            hue: 24,
            saturation: 72,
        };
        let (art_addr, _) = art_server(HashMap::from([
            (img_artist, ArtReply::Ok(test_jpeg([200, 80, 40]))),
            (img_album, ArtReply::Ok(test_jpeg([40, 120, 200]))),
        ]));
        let artists = vec![
            custom_artist(0, None, Some(img_artist), Some(true), Some(color)),
            custom_artist(1, Some(lib_artist.into()), None, None, None),
        ];
        let albums = vec![
            custom_album(0, None, Some(img_album), Some(color)),
            custom_album(1, Some(lib_album.into()), None, None),
        ];
        let replies = vec![
            reply("history.span:month", two_year_gap_span_json(1)),
            reply("history.artists", artists_payload(artists, 1)),
            reply("history.albums", albums_payload(albums, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];
        let (net, _) = gated_hub(replies, None);
        let net = net.with_art(art_addr, vec![THUMB_PX]);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        let opened_artists = Arc::new(Mutex::new(Vec::new()));
        let opened_albums = Arc::new(Mutex::new(Vec::new()));
        let artists_out = Arc::clone(&opened_artists);
        let albums_out = Arc::clone(&opened_albums);
        cx.update(|_, app| {
            app.subscribe(&page, move |_, event: &HistoryEvent, _| match event {
                HistoryEvent::OpenArtist(id, _) => artists_out.lock().unwrap().push(*id),
                HistoryEvent::OpenAlbum(tile) => albums_out.lock().unwrap().push(tile.album),
                HistoryEvent::Visit { .. } | HistoryEvent::Sync(_) => {}
            })
            .detach();
        });
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "lists settled", |cx| is_idle(&page, cx));
        cx.refresh().unwrap();
        wait_for(cx, "both row pictures decoded", |cx| {
            page.read_with(cx, |p, _| {
                p.thumbs.contains(img_artist, THUMB_PX) && p.thumbs.contains(img_album, THUMB_PX)
            })
        });
        cx.refresh().unwrap();

        let artist_pic_bounds = cx.debug_bounds("hist-artist-0").unwrap();
        let artist_none_bounds = cx.debug_bounds("hist-artist-1").unwrap();
        let album_pic_bounds = cx.debug_bounds("hist-album-0").unwrap();
        let album_none_bounds = cx.debug_bounds("hist-album-1").unwrap();
        assert_eq!(artist_pic_bounds.size, artist_none_bounds.size);
        assert_eq!(album_pic_bounds.size, album_none_bounds.size);

        for bounds in [artist_pic_bounds, album_pic_bounds] {
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        }
        assert!(
            opened_artists.lock().unwrap().is_empty(),
            "history-only artist with picture/portrait/colour must not open a Library artist"
        );
        assert!(
            opened_albums.lock().unwrap().is_empty(),
            "history-only album with picture/colour must not open a Library album"
        );

        cx.simulate_click(artist_none_bounds.center(), gpui::Modifiers::none());
        cx.simulate_click(album_none_bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(*opened_artists.lock().unwrap(), vec![lib_artist]);
        assert_eq!(
            *opened_albums.lock().unwrap(),
            vec![ritornel_contract::AlbumRef::ReleaseGroup {
                id: lib_album.into(),
            }]
        );
    }

    #[gpui::test]
    fn pictures_cached_by_image_id_never_by_subject_on_metadata_reload(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::collections::HashMap;

        cx.executor().allow_parking();
        let img_a = Id::from_bytes([0x71; 16]);
        let img_b = Id::from_bytes([0x72; 16]);
        let (art_addr, art_seen) = art_server(HashMap::from([
            (img_a, ArtReply::Ok(test_jpeg([200, 40, 40]))),
            (img_b, ArtReply::Ok(test_jpeg([40, 120, 220]))),
        ]));
        let replies = vec![
            // Initial load (rev 1): subject artist-0 carries img_a.
            reply("history.span:month", two_year_gap_span_json(1)),
            reply(
                "history.artists",
                artists_payload(vec![custom_artist(0, None, Some(img_a), None, None)], 1),
            ),
            reply("history.albums", albums_payload(Vec::new(), 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Metadata reload (rev 2): same subject artist-0 now carries img_b.
            reply("history.span:month", two_year_gap_span_json(2)),
            reply(
                "history.artists",
                artists_payload(vec![custom_artist(0, None, Some(img_b), None, None)], 2),
            ),
            reply("history.albums", albums_payload(Vec::new(), 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
        ];
        let (net, _) = gated_hub(replies, None);
        let net = net.with_art(art_addr, vec![THUMB_PX]);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "rev 1 settled", |cx| is_idle(&page, cx));
        cx.refresh().unwrap();
        wait_for(cx, "img_a decoded", |cx| {
            page.read_with(cx, |p, _| p.thumbs.contains(img_a, THUMB_PX))
        });
        cx.refresh().unwrap();
        let bounds_a = cx.debug_bounds("hist-artist-0").unwrap();
        page.read_with(cx, |p, _| {
            assert!(p.thumbs.is_protected(img_a));
            assert!(!p.thumbs.is_protected(img_b));
        });

        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 2,
                changed: vec![LibraryChange::Metadata],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "rev 2 settled", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.revision == 2)
        });
        cx.refresh().unwrap();
        wait_for(cx, "img_b decoded", |cx| {
            page.read_with(cx, |p, _| p.thumbs.contains(img_b, THUMB_PX))
        });
        cx.refresh().unwrap();

        assert_eq!(cx.debug_bounds("hist-artist-0").unwrap(), bounds_a);
        page.read_with(cx, |p, _| {
            assert!(p.thumbs.is_protected(img_b), "new image id must be active");
            assert!(
                !p.thumbs.is_protected(img_a),
                "old image id must not stick to the subject"
            );
        });
        let seen = art_seen.lock().unwrap();
        let img_a_wire = ritornel_contract::ImageId::from(img_a).to_string();
        let img_b_wire = ritornel_contract::ImageId::from(img_b).to_string();
        assert!(seen.iter().any(|id| id == &img_a_wire));
        assert!(seen.iter().any(|id| id == &img_b_wire));
    }

    #[gpui::test]
    fn failed_image_load_falls_back_to_no_picture_without_error_or_retry_storm(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::collections::HashMap;

        cx.executor().allow_parking();
        let img_404 = Id::from_bytes([0x81; 16]);
        let img_500 = Id::from_bytes([0x82; 16]);
        let (art_addr, art_seen) = art_server(HashMap::from([
            (img_404, ArtReply::NotFound),
            (img_500, ArtReply::Error),
        ]));
        let artists = vec![
            custom_artist(0, None, None, None, None),
            custom_artist(1, None, Some(img_404), None, None),
            custom_artist(2, None, Some(img_500), None, None),
        ];
        let replies = vec![
            reply("history.span:month", two_year_gap_span_json(1)),
            reply("history.artists", artists_payload(artists, 1)),
            reply("history.albums", albums_payload(Vec::new(), 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];
        let (net, _) = gated_hub(replies, None);
        let net = net.with_art(art_addr, vec![THUMB_PX]);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "lists settled", |cx| is_idle(&page, cx));
        cx.refresh().unwrap();
        let img_404_wire = ritornel_contract::ImageId::from(img_404).to_string();
        let img_500_wire = ritornel_contract::ImageId::from(img_500).to_string();
        wait_for(cx, "both failed image fetches settled", |cx| {
            let seen = art_seen.lock().unwrap();
            let got_both = seen.iter().any(|id| id == &img_404_wire)
                && seen.iter().any(|id| id == &img_500_wire);
            got_both && page.read_with(cx, |p, _| !p.thumbs.has_in_flight())
        });
        // Re-render repeatedly; neither 404 nor 500 may retry in a storm or show an error.
        for _ in 0..5 {
            cx.refresh().unwrap();
            cx.run_until_parked();
        }

        let b_none = cx.debug_bounds("hist-artist-0").unwrap();
        let b_404 = cx.debug_bounds("hist-artist-1").unwrap();
        let b_500 = cx.debug_bounds("hist-artist-2").unwrap();
        assert_eq!(b_404.size, b_none.size);
        assert_eq!(b_500.size, b_none.size);
        page.read_with(cx, |p, _| {
            assert!(!p.thumbs.contains(img_404, THUMB_PX));
            assert!(!p.thumbs.contains(img_500, THUMB_PX));
            assert!(p.active_problem().is_none());
            assert!(p.stream_problem.is_none());
            assert!(p.view.as_ref().unwrap().artists.is_ready());
        });
        let seen = art_seen.lock().unwrap();
        assert_eq!(
            seen.iter().filter(|id| *id == &img_404_wire).count(),
            1,
            "404 image must be remembered as missing without retrying"
        );
        assert_eq!(
            seen.iter().filter(|id| *id == &img_500_wire).count(),
            1,
            "500 image must back off without a render-loop retry storm"
        );
    }

    #[gpui::test]
    fn library_change_kinds_and_unknown_words_handled_without_error(cx: &mut gpui::TestAppContext) {
        use std::collections::HashMap;

        cx.executor().allow_parking();
        let img_late = Id::from_bytes([0x91; 16]);
        let (art_addr, _) = art_server(HashMap::from([(
            img_late,
            ArtReply::Ok(test_jpeg([80, 180, 90])),
        )]));
        let round = |rev: u64, img: Option<Id>| {
            vec![
                reply("history.span:month", two_year_gap_span_json(rev)),
                reply(
                    "history.artists",
                    artists_payload(vec![custom_artist(0, None, img, None, None)], rev),
                ),
                reply("history.albums", albums_payload(Vec::new(), rev)),
                reply(
                    "history.songs",
                    serde_json::json!({ "songs": [], "total": 0, "libraryRevision": rev }),
                ),
            ]
        };
        let mut replies = round(1, None);
        replies.extend(round(6, Some(img_late)));
        replies.extend(round(7, Some(img_late)));
        replies.extend(round(8, Some(img_late)));
        let (net, asked) = gated_hub(replies, None);
        let net = net.with_art(art_addr, vec![THUMB_PX]);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "rev 1 settled", |cx| is_idle(&page, cx));
        cx.refresh().unwrap();
        let bounds_before = cx.debug_bounds("hist-artist-0").unwrap();
        let calls_after_initial = asked.lock().unwrap().len();

        // Unknown LibraryChange wire word while visible: ignored without error or reload.
        let unknown_event: Event = serde_json::from_value(serde_json::json!({
            "topic": "library",
            "libraryRevision": 2,
            "catalogRevision": 2,
            "changed": ["future_history_art"],
        }))
        .unwrap();
        let expected_unknown = LibraryChange::Unrecognized("future_history_art".into());
        assert!(matches!(
            &unknown_event,
            Event::Library(e) if e.changed == vec![expected_unknown]
        ));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Server(unknown_event)));
        assert!(page.read_with(cx, |p, _| p.quiet.is_none()));
        cx.background_executor.advance_clock(SETTLE);
        cx.run_until_parked();
        assert_eq!(asked.lock().unwrap().len(), calls_after_initial);

        // Unknown LibraryChange while hidden must not mark the page stale.
        page.update(cx, |p, cx| p.seen(false, cx));
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 3,
                catalog_revision: 3,
                changed: vec![LibraryChange::Unrecognized("future_history_art".into())],
            })));
        });
        page.update(cx, |p, cx| p.seen(true, cx));
        cx.run_until_parked();
        assert!(is_idle(&page, cx));
        assert_eq!(asked.lock().unwrap().len(), calls_after_initial);

        // Ratings, empty changed list, and unknown event topics are all ignored.
        let unknown_topic: Event =
            serde_json::from_value(serde_json::json!({ "topic": "future_topic" })).unwrap();
        assert_eq!(unknown_topic, Event::Unrecognized);
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 4,
                catalog_revision: 4,
                changed: vec![LibraryChange::Ratings],
            })));
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 5,
                catalog_revision: 5,
                changed: Vec::new(),
            })));
            cx.emit(LinkEvent::Server(unknown_topic));
        });
        cx.background_executor.advance_clock(SETTLE);
        cx.run_until_parked();
        assert_eq!(asked.lock().unwrap().len(), calls_after_initial);

        // Unknown word paired with Metadata reloads visible rows so late art appears in place.
        let mixed: Event = serde_json::from_value(serde_json::json!({
            "topic": "library",
            "libraryRevision": 6,
            "catalogRevision": 6,
            "changed": ["future_history_art", "metadata"],
        }))
        .unwrap();
        link.update(cx, |_, cx| cx.emit(LinkEvent::Server(mixed)));
        assert!(page.read_with(cx, |p, _| p.quiet.is_some()));
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "metadata reload settled", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.revision == 6)
        });
        cx.refresh().unwrap();
        wait_for(cx, "late picture decoded in place", |cx| {
            page.read_with(cx, |p, _| p.thumbs.contains(img_late, THUMB_PX))
        });
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("hist-artist-0").unwrap(), bounds_before);

        // Membership and Stats also schedule reloads.
        for (rev, change) in [(7, LibraryChange::Membership), (8, LibraryChange::Stats)] {
            link.update(cx, |_, cx| {
                cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                    library_revision: rev,
                    catalog_revision: rev,
                    changed: vec![change],
                })));
            });
            assert!(page.read_with(cx, |p, _| p.quiet.is_some()));
            cx.background_executor.advance_clock(SETTLE);
            wait_for(cx, "change reload settled", |cx| {
                is_idle(&page, cx) && page.read_with(cx, |p, _| p.revision == rev)
            });
        }
    }

    #[gpui::test]
    fn year_steppers_use_span_adjacent_dates_even_without_stream(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let mut y2018 = span_json(
            25,
            8,
            1,
            serde_json::json!([{"period": "2018-03-10", "plays": 25, "days": 1, "layers": []}]),
        );
        y2018["previousDate"] = serde_json::json!("2016-11-04");
        y2018["nextDate"] = serde_json::json!("2020-02-19");
        let mut y2016 = span_json(
            10,
            4,
            1,
            serde_json::json!([{"period": "2016-11-04", "plays": 10, "days": 1, "layers": []}]),
        );
        y2016["nextDate"] = serde_json::json!("2018-03-10");

        let mut replies = vec![err_reply(
            "history.span:month",
            ErrorCode::Internal,
            "stream down",
        )];
        replies.extend(empty_list_replies());
        // Open 2018 without any loaded river:
        replies.push(reply("history.span:day", y2018));
        replies.extend(empty_list_replies());
        // Step earlier to 2016 using span.previousDate:
        replies.push(reply("history.span:day", y2016));
        replies.extend(empty_list_replies());

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial settled", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.stream.is_none()));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        wait_for(cx, "2018 settled", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.step_target(-1)), Some(2016));
        assert_eq!(page.read_with(cx, |p, _| p.step_target(1)), Some(2020));

        page.update(cx, |p, cx| p.step_when(-1, cx));
        wait_for(cx, "2016 settled", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2016));
        assert_eq!(page.read_with(cx, |p, _| p.step_target(-1)), None);
        assert_eq!(page.read_with(cx, |p, _| p.step_target(1)), Some(2018));
    }

    #[gpui::test]
    fn pinned_header_clips_scrolled_content_across_scales(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let replies = vec![
            reply("history.span:month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(6, 20, 1)),
            reply("history.albums", rich_albums_json(6, 20, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];
        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(600.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial settled", |cx| is_idle(&page, cx));
        cx.refresh().unwrap();

        // Scroll partway into the music lists so a row straddles the pinned header bottom.
        page.update(cx, |p, cx| {
            p.scroll.update(cx, |s, _| s.shift(260.));
        });
        cx.refresh().unwrap();

        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            cx.simulate_scale_factor_change(scale);
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
            let header = cx.debug_bounds("history-header").unwrap();
            let clip = cx.debug_bounds("history-scrolled").unwrap();
            let gap_dp = (f32::from(clip.top()) - f32::from(header.bottom())) * scale;
            assert!(
                (-1e-3..=1. + 1e-3).contains(&gap_dp),
                "@{scale}x: clip top {:?} vs header bottom {:?} (diff {gap_dp:.3} dp)",
                clip.top(),
                header.bottom(),
            );

            cx.update(|window, _| {
                let scene = window.rendered_scene();
                let header_scaled = header.scale(scale);
                let header_bottom = header_scaled.bottom();
                let header_idx = scene
                    .quads
                    .iter()
                    .position(|q| {
                        (q.bounds.origin.x - header_scaled.origin.x).0.abs() < 1.
                            && (q.bounds.origin.y - header_scaled.origin.y).0.abs() < 1.
                            && (q.bounds.size.width - header_scaled.size.width).0.abs() < 1.
                            && (q.bounds.size.height - header_scaled.size.height).0.abs() < 1.
                    })
                    .unwrap();

                let mut min_straddling_mask_top: Option<f32> = None;
                for q in scene.quads.iter().take(header_idx) {
                    if q.bounds.size.width.0 >= header_scaled.size.width.0 - 1. {
                        continue;
                    }
                    let visible = q.bounds.intersect(&q.content_mask.bounds);
                    assert!(
                        visible.is_empty() || visible.top().0 >= header_bottom.0 - 1e-3,
                        "@{scale}x: scrolled quad painted inside header: bounds={:?}, mask={:?}, \
                         header_bottom={header_bottom:?}",
                        q.bounds,
                        q.content_mask.bounds,
                    );
                    if !visible.is_empty()
                        && q.bounds.top() < header_bottom
                        && q.bounds.bottom().0 > header_bottom.0 + 2. * scale
                    {
                        let top = q.content_mask.bounds.top().0;
                        min_straddling_mask_top =
                            Some(min_straddling_mask_top.map_or(top, |m| m.min(top)));
                    }
                }
                assert!(
                    min_straddling_mask_top.is_some(),
                    "@{scale}x: expected a straddling scrolled quad"
                );
                let mask_top = min_straddling_mask_top.unwrap_or_default();
                let over_dp = mask_top - header_bottom.0;
                assert!(
                    (-1e-3..=1. + 1e-3).contains(&over_dp),
                    "@{scale}x: straddling quad clip mismatch ({over_dp:.2} dp): \
                     mask_top={mask_top}, header_bottom={header_bottom:?}",
                );
            });
        }
    }

    #[gpui::test]
    fn switching_sort_reuses_visible_span_and_adopts_inflight_span(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_year_span, gate_year_span) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let replies = vec![
            // 1) AllTime MostPlayed: span succeeds, songs fails (so snapshot is NOT cached).
            reply("history.span:month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(2, 2, 1)),
            reply("history.albums", empty("albums")),
            err_reply("history.songs", ErrorCode::Internal, "songs busy"),
            // Switch to MostDays at AllTime -> MUST reuse visible span (0 new history.span calls!).
            reply("history.artists", rich_artists_json(2, 2, 1)),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // 2) Open Year(2018) with history.span gated in flight:
            GatedReply {
                method: "history.span:day",
                outcome: Ok(span_json(25, 8, 1, serde_json::json!([]))),
                gate: Some(gate_year_span),
            },
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Switch back to MostPlayed while 2018's span is still in flight ->
            // MUST adopt the in-flight span read (still only 1 span call for 2018!).
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time settled with failed songs", |cx| {
            is_idle(&page, cx)
        });
        assert!(
            page.read_with(cx, |p, _| p.cache.is_empty()),
            "incomplete snapshot must not be cached"
        );

        let before_sort = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.set_sort(HistorySort::MostDays, cx));
        // Span stays ready immediately without blanking.
        assert!(page.read_with(cx, |p, _| {
            p.view.as_ref().and_then(|v| v.span_ready()).is_some()
        }));
        wait_for(cx, "all time MostDays settled", |cx| is_idle(&page, cx));
        assert_eq!(
            asked.lock().unwrap()[before_sort..]
                .iter()
                .filter(|(m, _)| m == "history.span")
                .count(),
            0,
            "switching sort must reuse visible span even when prior snapshot was uncached"
        );

        // Open Year(2018) (span gated), then switch sort while span is in flight.
        let before_year = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        wait_for(cx, "2018 span in flight", |cx| {
            page.read_with(cx, |p, _| p.reading_span.is_some())
                && asked.lock().unwrap()[before_year..]
                    .iter()
                    .any(|(m, _)| m == "history.span")
        });
        page.update(cx, |p, cx| p.set_sort(HistorySort::MostPlayed, cx));
        let _ = rel_year_span.send(());
        wait_for(cx, "2018 adopted span settled", |cx| is_idle(&page, cx));
        assert_eq!(
            asked.lock().unwrap()[before_year..]
                .iter()
                .filter(|(m, _)| m == "history.span")
                .count(),
            1,
            "switching sort mid-load must adopt in-flight span instead of sending a second read"
        );
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .and_then(|v| v.span_ready())
                .map(|s| s.plays)),
            Some(25)
        );
    }

    #[gpui::test]
    fn collapsing_list_cancels_inflight_expansion_read(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_expand, gate_expand) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let replies = vec![
            reply("history.span:month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(6, 20, 1)),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(20, 20, 1)),
                gate: Some(gate_expand),
            },
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
        assert!(page.read_with(cx, |p, _| {
            matches!(
                p.reading_lists.slot(ListKind::Artists),
                Some((_, ReadKind::Expand))
            )
        }));
        // Collapse while expansion is still in flight -> cancels expansion immediately.
        page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
        assert!(page.read_with(cx, |p, _| !p.expanded.artists
            && p.reading_lists.slot(ListKind::Artists).is_none()));
        let _ = rel_expand.send(());
        cx.run_until_parked();
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .unwrap()
                .artists
                .ready()
                .map(|s| s.items.len())),
            Some(6),
            "late answer from cancelled expansion must not replace collapsed list"
        );
    }
}
