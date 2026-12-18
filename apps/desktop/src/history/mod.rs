//! History: listening across time ("History tab and Lean back" in
//! docs/internals/desktop.md).
//!
//! The lifetime river runs across all listening years in one warm Oklab ramp.
//! As the page scrolls, the header compacts and the river folds into a strip;
//! moving the pointer lights a year; picking a year opens that year to its
//! twelve months as one continuous picture.

mod context;
mod directory;
pub(crate) mod flow;
mod jump;
mod periods;
mod river;
pub(crate) mod route;
mod subject;
mod views;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AppContext, Bounds, Context, Entity, EventEmitter, FontStyle, FontWeight,
    HighlightStyle, InteractiveElement, IntoElement, Keystroke, ParentElement, Pixels, Render,
    Rgba, SharedString, StatefulInteractiveElement, Styled, StyledText, Subscription, Task, Window,
    div, linear_color_stop, linear_gradient, px,
};
use ritornel_contract::methods::{
    AlbumsGet, ArtistsGet, HistoryAlbums, HistoryArtist, HistoryArtists, HistoryOnThisDay,
    HistoryPlaysCall, HistorySongs, HistorySpanCall, HistoryStreamCall, LibrarySearch,
};
use ritornel_contract::{
    AlbumGetParams, AlbumRef, AlbumTile, ArtistGetParams, ArtistId, Event, HeardAlbum, HeardArtist,
    HeardListParams, HeardOrder, HistoryArtistParams, HistoryPlaysParams, HistorySpanParams,
    HistorySubject, Id, LibraryChange, NoParams, OnThisDayParams, Phrase, PlayId, ReleaseGroupId,
    SearchParams, SpanGranularity, TrackId, YearPlays,
};
use ritornel_ui::{InteractiveExt as _, ScrollState, ScrollView};

use self::context::{CONTEXT_HEADER_H, ContextRead, render_context_header, render_play_context};
use self::directory::{
    DIR_BAR_H, DirectoryItems, DirectoryRead, render_directory, render_directory_header,
};
use self::flow::{CalendarStream, Feel, RIVER_HUE, Spring, Stage, Waters, lerp, ramp};
use self::jump::{JumpMode, JumpState, date_jump_popover, hover_readout};
use self::periods::{
    PERIOD_TITLE_OPEN, PeriodRead, SongsRead, render_day, render_month, render_period_header,
    render_v20_required,
};
use self::river::{MONTHS_OPEN, MONTHS_STRIP, RiverHover, RiverPick, axis_height, river};
pub(crate) use self::route::{
    DirectoryKind, HistoryPeriod, HistoryScreen, HistorySubjectRef, HistoryVisit,
};
use self::route::{SongAlbumFilter, days_in_month, parse_quick_date, parse_ymd};
use self::subject::{SUBJECT_BAR_H, SubjectRead, render_subject, render_subject_header};
use crate::covers::ImageCache;
use crate::icons::icon;
use crate::input::{Field, FieldEvent};
use crate::library_header::DISPLAY_FONT;
use crate::link::{Link, LinkEvent};
use crate::net::{Net, no_library};
use crate::problem::Problem;
use crate::theme;
use crate::thisday::{self, Remembered};
use crate::wall::viewport_of;
use crate::words::plural;

/// Maximum content measure before centring.
const MEASURE: f32 = 1520.;
/// Debounce before refreshing History after incoming plays settle.
const SETTLE: Duration = Duration::from_secs(2);
/// Expanded title-band heights for Lifetime and Year views.
const TITLE_LIFE: f32 = 104.;
const TITLE_YEAR: f32 = 124.;
/// Compact pinned title-band height when scrolled past the fold.
const TITLE_COMPACT: f32 = 46.;
/// Folded strip height of the river body.
const RIVER_STRIP: f32 = 44.;
/// Top artist and album row limits for the lifetime overview.
const TOP_ARTISTS: u32 = 10;
const TOP_ALBUMS: u32 = 6;
/// Pixel size requested for portrait and album thumbnails (2x Retina).
pub(super) const THUMB_PX: u32 = 96;
/// Maximum thumbnails cached on the History page.
const MAX_THUMBS: usize = 64;
/// Maximum directory rows auto-drained when searching across pages.
const DIR_SEARCH_CAP: usize = 2500;

/// Unfolded river height scaled to the available viewport so body rows show at minimum height.
fn river_open_for(viewport: f32) -> f32 {
    (viewport * 0.26).clamp(136., 204.)
}

/// Outward navigation emitted by [`HistoryPage`] to [`crate::shell::Shell`].
#[derive(Clone, Debug)]
pub(crate) enum HistoryEvent {
    /// Navigated to a new History view, carrying the outgoing visit snapshot.
    Visit {
        target: Box<HistoryVisit>,
        prev: Box<HistoryVisit>,
    },
    /// Synchronizes the current Shell visit when a reload invalidates the open period.
    SyncPeriod(HistoryPeriod),
    /// Opened an owned artist's page.
    OpenArtist(Id, SharedString),
    /// Opened an owned album's page.
    OpenAlbum(AlbumTile),
    /// Starts playback of one or more library-bound tracks from History.
    PlayTracks(Vec<TrackId>),
}

/// Checks whether the connected server (and its hub when on a satellite) supports Contract 20
/// History period reads (`history.span`, `history.songs`, `history.plays`).
pub(super) fn supports_v20(net: Option<&Arc<Net>>) -> bool {
    net.and_then(|n| n.client.descriptor())
        .is_some_and(|desc| desc.can::<HistorySpanCall>())
}

impl EventEmitter<HistoryEvent> for HistoryPage {}

/// Scroll-coupled folding geometry for the header and river overlay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Pose {
    pub title: f32,
    pub river: f32,
    pub river_open: f32,
    pub axis: f32,
    pub closed: f32,
    pub compact: f32,
    pub open_total: f32,
    pub travel: f32,
}

impl Pose {
    fn at(top: f32, open: f32, river_open: f32) -> Self {
        let open_eased = Stage::at(open).eased().value();
        let title_open = lerp(TITLE_LIFE, TITLE_YEAR, open_eased);
        let title_delta = title_open - TITLE_COMPACT;
        let m_open = Stage::at(open).part(0., 0.6).eased().value();
        let months_delta = (MONTHS_OPEN - MONTHS_STRIP) * m_open;
        let river_delta = river_open - RIVER_STRIP;
        let lower_delta = river_delta + months_delta;
        let travel = title_delta + lower_delta;
        let clamped = top.clamp(0., travel);
        let title_stage = Stage::at(ramp(clamped, 0., title_delta * 1.5)).eased();
        let title = title_stage.of(title_open, TITLE_COMPACT);
        let remaining = (clamped - (title_open - title)).max(0.);
        let closed = if lower_delta > 0. {
            (remaining / lower_delta).clamp(0., 1.)
        } else {
            0.
        };
        let river = lerp(river_open, RIVER_STRIP, closed);
        let axis = axis_height(open, closed);
        let open_total = title_open + river_open + axis_height(open, 0.);
        Self {
            title,
            river,
            river_open,
            axis,
            closed,
            compact: title_stage.value(),
            open_total,
            travel,
        }
    }

    pub(super) fn total(self) -> f32 {
        self.title + self.river + self.axis
    }
}

/// Merges `extra` plays into `dst`, deduplicating by `play_id` and keeping
/// chronological `(played_at_ms, play_id)` order.
fn merge_plays_sorted(
    dst: &mut Vec<ritornel_contract::HistoryPlay>,
    extra: Vec<ritornel_contract::HistoryPlay>,
) {
    let mut seen: HashSet<PlayId> = dst.iter().map(|hp| hp.play.play_id).collect();
    for hp in extra {
        if seen.insert(hp.play.play_id) {
            dst.push(hp);
        }
    }
    dst.sort_by_key(|hp| (hp.play.played_at_ms, hp.play.play_id));
}

/// Fetches any remaining plays on the page-boundary calendar date so a paginated
/// subject's listening-day row never displays a partial count.
async fn complete_boundary_day(
    client: &ritornel_client::Client,
    subject: &ritornel_contract::HistorySubject,
    lifetime: bool,
    plays: &mut Vec<ritornel_contract::HistoryPlay>,
) {
    let boundary = if lifetime {
        plays.first()
    } else {
        plays.last()
    };
    let Some(day) = boundary.and_then(|hp| hp.play.local_date.as_deref()) else {
        return;
    };
    let day_str = day.to_owned();
    if let Ok(resp) = client
        .call::<HistoryPlaysCall>(&HistoryPlaysParams {
            from_date: Some(day_str.clone()),
            to_date: Some(day_str),
            subject: Some(subject.clone()),
            limit: Some(250),
            ..Default::default()
        })
        .await
    {
        merge_plays_sorted(plays, resp.plays);
    }
}

/// Active frame state passed to header, hover-readout, and year-jump builders.
#[derive(Clone, Copy)]
pub(super) struct ViewFrame {
    pub width: f32,
    pub gutter: f32,
    pub column: f32,
    pub lit: f32,
    pub open: f32,
    pub pose: Pose,
}

/// Secondary artwork and per-artist yearly series loaded after the initial read.
#[derive(Default)]
pub(super) struct Extras {
    pub artist_art: HashMap<ArtistId, Id>,
    pub artist_years: HashMap<String, Vec<YearPlays>>,
    pub album_tiles: HashMap<ReleaseGroupId, AlbumTile>,
}

/// Primary History snapshot read from the hub.
pub(super) struct Read {
    pub calendar: Option<Arc<CalendarStream>>,
    pub artists: Vec<HeardArtist>,
    pub artists_total: u64,
    pub albums: Vec<HeardAlbum>,
    pub albums_total: u64,
    pub remembered: Vec<Remembered>,
    pub extras: Extras,
}

pub(crate) struct HistoryPage {
    net: Option<Arc<Net>>,
    pub(super) v20: bool,
    pub(super) read: Option<Read>,
    period_read: Option<PeriodRead>,
    songs_read: SongsRead,
    context_read: Option<ContextRead>,
    subject_read: Option<SubjectRead>,
    dir_read: Option<DirectoryRead>,
    dir_field: Entity<Field>,
    problem: Option<Problem>,
    unheld: bool,
    revision: u64,
    enrich_epoch: u64,
    context_epoch: u64,
    freshness: crate::stage::Freshness,
    reading: Option<Task<()>>,
    reading_period: Option<Task<()>>,
    reading_songs: Option<Task<()>>,
    reading_context: Option<Task<()>>,
    reading_context_more: Option<Task<()>>,
    reading_subject: Option<Task<()>>,
    reading_subject_more: Option<Task<()>>,
    reading_dir: Option<Task<()>>,
    enriching: Option<Task<()>>,
    enriching_period: Option<Task<()>>,
    enriching_subject: Option<Task<()>>,
    enriching_dir: Option<Task<()>>,
    reading_jump_days: Option<Task<()>>,
    quiet: Option<Task<()>>,
    period: HistoryPeriod,
    subject: Option<HistorySubjectRef>,
    screen: HistoryScreen,
    column: Spring,
    lit: Spring,
    open: Spring,
    pub(super) hover: Option<RiverHover>,
    pub(super) row_hover_month: Option<usize>,
    pub(super) day_hover: Option<u8>,
    pub(super) session_hover: Option<usize>,
    pub(super) expanded_sessions: Vec<usize>,
    pub(super) expand_all_sessions: bool,
    jump_open: bool,
    jump_mode: JumpMode,
    jump_browse_year: i32,
    jump_browse_month: u8,
    jump_days_cache: HashMap<(i32, u8), HashMap<u8, u64>>,
    jump_days_loading: Option<(i32, u8)>,
    jump_query: String,
    jump_scroll: gpui::ScrollHandle,
    jump_scroll_target: Option<(i32, u8)>,
    scroll_unfold: Option<Spring>,
    river_bounds: Rc<Cell<Bounds<Pixels>>>,
    content_origin_y: Rc<Cell<f32>>,
    pub(super) day_table_y: Rc<Cell<Option<f32>>>,
    pending_top: Option<(f32, u8)>,
    pub(super) thumbs: ImageCache,
    pub(crate) scroll: Entity<ScrollState>,
    link: Entity<Link>,
    _subs: [Subscription; 3],
}

impl HistoryPage {
    /// Creates a dormant page held by [`crate::shell::Shell`] that loads on first display.
    pub(crate) fn new_dormant(link: &Entity<Link>, cx: &mut Context<Self>) -> Self {
        let followed = cx.subscribe(
            link,
            |page: &mut Self, _, event: &LinkEvent, cx| match event {
                LinkEvent::Connected(net) => {
                    page.v20 = supports_v20(Some(net));
                    page.net = Some(Arc::clone(net));
                    page.revision = 0;
                    page.forget_reads(true);
                    page.dir_read = None;
                    page.context_read = None;
                    if let Some(read) = &mut page.read {
                        read.extras = Extras::default();
                    }
                    page.thumbs.reset_session();
                    if page.freshness.heard(false).is_some() {
                        page.load(cx);
                    }
                }
                LinkEvent::Restated(net) => {
                    page.v20 = supports_v20(Some(net));
                    page.net = Some(Arc::clone(net));
                    page.revision = 0;
                    page.forget_reads(true);
                    page.thumbs.reset_retries();
                    if page.freshness.heard(false).is_some() {
                        page.load(cx);
                    }
                }
                LinkEvent::Away => {
                    page.net = None;
                    page.reading = None;
                    page.forget_reads(false);
                    page.thumbs.drain(None, cx);
                    if let Some(problem) = &mut page.problem {
                        problem.retrying = false;
                    }
                    cx.notify();
                }
                LinkEvent::Server(Event::Servers(_)) => {
                    let was = page.v20;
                    page.v20 = supports_v20(page.net.as_ref());
                    if page.v20 != was {
                        if page.v20 {
                            page.load_active_view(cx);
                        }
                        cx.notify();
                    }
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
                                page.load(cx);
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
        let dir_field = cx.new(|cx| Field::new("Find in list", cx));
        let typed = cx.subscribe(&dir_field, |page: &mut Self, _, event: &FieldEvent, cx| {
            if let FieldEvent::Changed(text) = event
                && let HistoryScreen::Directory { query, .. } = &mut page.screen
            {
                let next = text.to_string();
                if *query != next {
                    *query = next;
                    page.scroll.update(cx, |s, _| s.shift(-s.top()));
                    page.on_directory_query_changed(cx);
                    cx.notify();
                }
            }
        });
        let mut freshness = crate::stage::Freshness::default();
        freshness.shown(false);
        let _ = freshness.heard(false);
        let net = link.read(cx).net();
        let v20 = supports_v20(net.as_ref());
        Self {
            net,
            v20,
            read: None,
            period_read: None,
            songs_read: SongsRead::default(),
            context_read: None,
            subject_read: None,
            dir_read: None,
            dir_field,
            problem: None,
            unheld: false,
            revision: 0,
            enrich_epoch: 0,
            context_epoch: 0,
            freshness,
            reading: None,
            reading_period: None,
            reading_songs: None,
            reading_context: None,
            reading_context_more: None,
            reading_subject: None,
            reading_subject_more: None,
            reading_dir: None,
            enriching: None,
            enriching_period: None,
            enriching_subject: None,
            enriching_dir: None,
            reading_jump_days: None,
            quiet: None,
            period: HistoryPeriod::Lifetime,
            subject: None,
            screen: HistoryScreen::Period,
            column: Spring::settled(0.),
            lit: Spring::settled(0.),
            open: Spring::settled(0.),
            hover: None,
            row_hover_month: None,
            day_hover: None,
            session_hover: None,
            expanded_sessions: Vec::new(),
            expand_all_sessions: false,
            jump_open: false,
            jump_mode: JumpMode::Year,
            jump_browse_year: 2026,
            jump_browse_month: 1,
            jump_days_cache: HashMap::new(),
            jump_days_loading: None,
            jump_query: String::new(),
            jump_scroll: gpui::ScrollHandle::new(),
            jump_scroll_target: None,
            scroll_unfold: None,
            river_bounds: Rc::new(Cell::new(Bounds::default())),
            content_origin_y: Rc::new(Cell::new(0.)),
            day_table_y: Rc::new(Cell::new(None)),
            pending_top: None,
            thumbs: ImageCache::prune_over(MAX_THUMBS),
            scroll,
            link: link.clone(),
            _subs: [followed, scrolled, typed],
        }
    }

    pub(crate) fn seen(&mut self, seen: bool, cx: &mut Context<Self>) {
        if !seen {
            self.jump_open = false;
            self.jump_query.clear();
            self.hover = None;
            self.row_hover_month = None;
            self.day_hover = None;
            self.session_hover = None;
        }
        if self.freshness.shown(seen).is_some() {
            self.load(cx);
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.read.is_some() || self.problem.is_some() || self.unheld || self.net.is_none()
    }

    /// Drops in-flight secondary read and enrichment tasks on disconnect or session reset.
    fn forget_reads(&mut self, clear_jump_cache: bool) {
        self.enriching = None;
        self.enriching_period = None;
        self.reading_period = None;
        self.reading_songs = None;
        self.reading_context = None;
        self.reading_context_more = None;
        self.reading_subject = None;
        self.reading_subject_more = None;
        self.enriching_subject = None;
        self.reading_dir = None;
        self.enriching_dir = None;
        self.reading_jump_days = None;
        self.jump_days_loading = None;
        self.quiet = None;
        if clear_jump_cache {
            self.jump_days_cache.clear();
        }
    }

    /// Whether keyboard focus is currently inside a History text field (such as directory search).
    pub(crate) fn in_text_field(&self, window: &Window, cx: &gpui::App) -> bool {
        matches!(self.screen, HistoryScreen::Directory { .. })
            && self.dir_field.read(cx).focused(window)
    }

    /// Whether the active view is still waiting on its asynchronous data before scroll can settle.
    fn active_view_loading(&self) -> bool {
        if !self.v20 {
            return false;
        }
        match (&self.screen, &self.subject) {
            (HistoryScreen::PlayContext { .. }, _) => {
                self.context_read.as_ref().is_some_and(|r| r.loading)
            }
            (HistoryScreen::Directory { .. }, _) => self
                .dir_read
                .as_ref()
                .is_some_and(|r| r.loading || r.loading_more || r.searching_all),
            (HistoryScreen::Period, Some(_)) => {
                self.subject_read.as_ref().is_some_and(|r| r.loading)
            }
            (HistoryScreen::Period, None) => {
                !self.period.is_lifetime()
                    && !matches!(self.period, HistoryPeriod::Year(_))
                    && self.period_read.as_ref().is_some_and(|r| r.loading)
            }
        }
    }

    /// Whether the quick date-jump popover is currently open.
    pub(crate) fn jump_open(&self) -> bool {
        self.jump_open
    }

    /// Captures the live visit (period, subject, screen, scroll position, and Day state).
    pub(crate) fn snapshot_visit(&self, cx: &gpui::App) -> HistoryVisit {
        let dir_loaded = if matches!(self.screen, HistoryScreen::Directory { .. }) {
            self.dir_read
                .as_ref()
                .map_or(0, |r| u32::try_from(r.items.len()).unwrap_or(u32::MAX))
        } else {
            0
        };
        let subject_plays_loaded =
            if matches!(self.screen, HistoryScreen::Period) && self.subject.is_some() {
                self.subject_read
                    .as_ref()
                    .map_or(0, |r| u32::try_from(r.plays.len()).unwrap_or(u32::MAX))
            } else {
                0
            };
        HistoryVisit {
            period: self.period,
            subject: self.subject.clone(),
            screen: self.screen.clone(),
            top: self.scroll.read(cx).top(),
            expanded_sessions: self.expanded_sessions.clone(),
            expand_all_sessions: self.expand_all_sessions,
            dir_loaded,
            subject_plays_loaded,
        }
    }

    /// Restores a visit (from Back/Forward or tab click), animating the river smoothly.
    pub(crate) fn restore(&mut self, visit: HistoryVisit, cx: &mut Context<Self>) {
        self.jump_open = false;
        self.jump_query.clear();
        self.hover = None;
        self.scroll_unfold = None;
        self.row_hover_month = None;
        self.day_hover = None;
        self.session_hover = None;
        self.expanded_sessions = visit.expanded_sessions;
        self.expand_all_sessions = visit.expand_all_sessions;
        self.subject = visit.subject;
        self.screen = visit.screen;
        self.apply_period(visit.period);
        if self.period != visit.period {
            cx.emit(HistoryEvent::SyncPeriod(self.period));
        }
        let top = visit.top.max(0.);
        if top <= 0. {
            self.pending_top = None;
            self.scroll.update(cx, |s, _| s.shift(-s.top()));
        } else {
            self.pending_top = Some((top, 2));
        }
        match self.screen.clone() {
            HistoryScreen::Period => {
                if let Some(subject) = self.subject.clone() {
                    self.load_subject_with_min(
                        subject,
                        self.period,
                        visit.subject_plays_loaded as usize,
                        cx,
                    );
                } else {
                    self.load_active_view(cx);
                }
            }
            HistoryScreen::PlayContext { play_id } => self.load_play_context(play_id, cx),
            HistoryScreen::Directory { kind, query, order } => {
                self.dir_field.update(cx, |field, cx| {
                    field.set_placeholder(kind.placeholder(), cx);
                    field.fill(query, cx);
                });
                self.load_directory(kind, order, false, visit.dir_loaded as usize, cx);
            }
        }
        cx.notify();
    }

    /// Handles keyboard input on History (quick date jump, Escape, scroll keys).
    pub(crate) fn key(&mut self, keys: &Keystroke, cx: &mut Context<Self>) -> bool {
        let mods = &keys.modifiers;
        let bare = !mods.platform && !mods.control;
        if self.jump_open {
            if !bare {
                return false;
            }
            if keys.key == "escape" {
                self.jump_open = false;
                self.jump_query.clear();
                cx.notify();
                return true;
            }
            if keys.key == "backspace" {
                self.jump_query.pop();
                self.jump_scroll_target = self
                    .matched_jump_period()
                    .and_then(HistoryPeriod::year)
                    .map(|y| (y, 2));
                cx.notify();
                return true;
            }
            if keys.key == "enter" {
                if let Some(period) = self.matched_jump_period() {
                    self.choose_period(period, cx);
                }
                return true;
            }
            if !mods.alt
                && let Some(ch) = keys.key_char.as_deref()
                && ch.len() == 1
                && let Some(&b) = ch.as_bytes().first()
            {
                let allowed = if self.v20 {
                    b.is_ascii_alphanumeric()
                        || b == b'-'
                        || b == b'/'
                        || b == b','
                        || (b == b' ' && !self.jump_query.is_empty())
                } else {
                    b.is_ascii_digit()
                };
                if allowed {
                    if !self.v20 && self.jump_query.len() >= 4 {
                        self.jump_query.clear();
                    }
                    if self.jump_query.len() < 24 {
                        self.jump_query.push_str(ch);
                    }
                    let matched = self.matched_jump_period();
                    if !self.v20
                        && self.jump_query.len() == 4
                        && let Some(period) = matched
                    {
                        self.choose_period(period, cx);
                        return true;
                    }
                    self.jump_scroll_target = matched.and_then(HistoryPeriod::year).map(|y| (y, 2));
                    cx.notify();
                    return true;
                }
            }
            return false;
        }
        self.scroll.update(cx, |s, cx| s.scroll_key(keys, cx))
    }

    pub(super) fn toggle_jump(&mut self, cx: &mut Context<Self>) {
        self.jump_open = !self.jump_open;
        self.jump_query.clear();
        if self.jump_open {
            let (mode, year, month) = match self.period {
                HistoryPeriod::Lifetime => (
                    JumpMode::Year,
                    self.calendar().map_or(2026, |c| c.last_year),
                    1,
                ),
                HistoryPeriod::Year(y) => (JumpMode::Year, y, 1),
                HistoryPeriod::Month(y, m) => (JumpMode::Month, y, m),
                HistoryPeriod::Day(y, m, _) => (JumpMode::Day, y, m),
            };
            self.jump_mode = if self.v20 { mode } else { JumpMode::Year };
            self.jump_browse_year = year;
            self.jump_browse_month = month;
            self.jump_scroll_target = self.period.year().map(|y| (y, 2));
            if self.v20 && self.jump_mode == JumpMode::Day {
                self.ensure_jump_days(year, month, cx);
            }
        } else {
            self.jump_scroll_target = None;
        }
        cx.notify();
    }

    fn set_jump_mode(&mut self, mode: JumpMode, cx: &mut Context<Self>) {
        if !self.v20 {
            return;
        }
        self.jump_mode = mode;
        if mode == JumpMode::Year {
            self.jump_scroll_target = Some((self.jump_browse_year, 2));
        } else if mode == JumpMode::Day {
            self.ensure_jump_days(self.jump_browse_year, self.jump_browse_month, cx);
        }
        cx.notify();
    }

    pub(super) fn step_jump_year(&mut self, delta: i32, cx: &mut Context<Self>) {
        let Some(cal) = self.calendar() else { return };
        self.jump_browse_year =
            (self.jump_browse_year + delta).clamp(cal.first_year, cal.last_year);
        cx.notify();
    }

    pub(super) fn step_jump_month(&mut self, delta: i32, cx: &mut Context<Self>) {
        let Some(cal) = self.calendar() else { return };
        let total = self.jump_browse_year * 12 + i32::from(self.jump_browse_month - 1) + delta;
        let min_m = cal.first_year * 12;
        let max_m = cal.last_year * 12 + 11;
        let clamped = total.clamp(min_m, max_m);
        self.jump_browse_year = clamped.div_euclid(12);
        self.jump_browse_month = (clamped.rem_euclid(12) + 1) as u8;
        self.ensure_jump_days(self.jump_browse_year, self.jump_browse_month, cx);
        cx.notify();
    }

    fn ensure_jump_days(&mut self, year: i32, month: u8, cx: &mut Context<Self>) {
        if !self.v20 || self.jump_days_cache.contains_key(&(year, month)) {
            return;
        }
        let Some(net) = &self.net else { return };
        self.jump_days_loading = Some((year, month));
        let client = Arc::clone(&net.client);
        let (from_date, to_date) = HistoryPeriod::Month(year, month).date_range();
        let handle = net.rt().spawn(async move {
            client
                .call::<HistorySpanCall>(&HistorySpanParams {
                    subject: None,
                    from_date,
                    to_date,
                    by: SpanGranularity::Day,
                    when: None,
                })
                .await
                .ok()
        });
        self.reading_jump_days = Some(cx.spawn(async move |this, cx| {
            if let Ok(Some(span)) = handle.await {
                let mut counts = HashMap::new();
                for bucket in &span.buckets {
                    if let Some((_, _, d)) = parse_ymd(&bucket.period) {
                        counts.insert(d, bucket.plays);
                    }
                }
                this.update(cx, |page, cx| {
                    page.jump_days_cache.insert((year, month), counts);
                    if page.jump_days_loading == Some((year, month)) {
                        page.jump_days_loading = None;
                    }
                    cx.notify();
                })
                .ok();
            } else {
                this.update(cx, |page, cx| {
                    if page.jump_days_loading == Some((year, month)) {
                        page.jump_days_loading = None;
                    }
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    /// Closes the quick date-jump popover if open.
    pub(crate) fn close_jump(&mut self, cx: &mut Context<Self>) -> bool {
        if self.jump_open {
            self.jump_open = false;
            self.jump_query.clear();
            cx.notify();
            return true;
        }
        false
    }

    fn matched_jump_period(&self) -> Option<HistoryPeriod> {
        let cal = self.calendar()?;
        let parsed = parse_quick_date(&self.jump_query, cal.first_year, cal.last_year)?;
        if !self.v20 && parsed.needs_v20() {
            return parsed.year().map(HistoryPeriod::Year);
        }
        Some(parsed)
    }

    fn calendar(&self) -> Option<&Arc<CalendarStream>> {
        self.read.as_ref()?.calendar.as_ref()
    }

    fn river_selected_year(&self) -> Option<i32> {
        match self.period {
            HistoryPeriod::Year(y) => Some(y),
            _ => None,
        }
    }

    fn apply_period(&mut self, period: HistoryPeriod) {
        let now = Instant::now();
        let still = crate::platform::reduce_motion();
        let valid = match period {
            HistoryPeriod::Lifetime => HistoryPeriod::Lifetime,
            HistoryPeriod::Year(y) => {
                if self
                    .calendar()
                    .is_none_or(|cal| cal.year_index(y).is_some())
                {
                    HistoryPeriod::Year(y)
                } else {
                    HistoryPeriod::Lifetime
                }
            }
            HistoryPeriod::Month(y, m) => {
                if self
                    .calendar()
                    .is_none_or(|cal| cal.year_index(y).is_some())
                    && (1..=12).contains(&m)
                {
                    HistoryPeriod::Month(y, m)
                } else {
                    HistoryPeriod::Lifetime
                }
            }
            HistoryPeriod::Day(y, m, d) => {
                if self
                    .calendar()
                    .is_none_or(|cal| cal.year_index(y).is_some())
                    && (1..=12).contains(&m)
                    && d >= 1
                    && d <= days_in_month(y, m)
                {
                    HistoryPeriod::Day(y, m, d)
                } else {
                    HistoryPeriod::Lifetime
                }
            }
        };
        self.period = valid;
        match valid {
            HistoryPeriod::Year(y) => {
                if let Some(idx) = self.calendar().and_then(|cal| cal.year_index(y)) {
                    if self.open.value() <= 0.05 {
                        self.column.snap(idx as f32);
                    } else {
                        self.column.aim(idx as f32, still, now);
                    }
                }
                self.lit.aim(1., still, now);
                self.open.aim(1., still, now);
            }
            HistoryPeriod::Lifetime => {
                self.open.aim(0., still, now);
                if let Some(hover) = self.hover {
                    self.column.aim(hover.year_idx as f32, still, now);
                    self.lit.aim(1., still, now);
                } else {
                    self.lit.aim(0., still, now);
                }
            }
            HistoryPeriod::Month(y, _) | HistoryPeriod::Day(y, _, _) => {
                if let Some(idx) = self.calendar().and_then(|cal| cal.year_index(y)) {
                    self.column.snap(idx as f32);
                }
                self.lit.snap(1.);
                self.open.snap(1.);
            }
        }
    }

    pub(super) fn choose_period(&mut self, period: HistoryPeriod, cx: &mut Context<Self>) {
        self.jump_open = false;
        self.jump_query.clear();
        self.hover = None;
        self.row_hover_month = None;
        self.day_hover = None;
        self.session_hover = None;
        if self.period == period && matches!(self.screen, HistoryScreen::Period) {
            cx.notify();
            return;
        }
        let prev = self.snapshot_visit(cx);
        let prev_was_river = self.subject.is_none()
            && matches!(self.screen, HistoryScreen::Period)
            && matches!(
                self.period,
                HistoryPeriod::Lifetime | HistoryPeriod::Year(_)
            );
        let next_is_river = self.subject.is_none()
            && matches!(period, HistoryPeriod::Lifetime | HistoryPeriod::Year(_));
        self.screen = HistoryScreen::Period;
        self.expanded_sessions.clear();
        self.expand_all_sessions = false;
        self.apply_period(period);
        self.pending_top = None;
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        if prev_was_river && next_is_river && prev.top > 1. && !crate::platform::reduce_motion() {
            let mut unfold = Spring::settled(prev.top.min(240.));
            unfold.aim(0., false, Instant::now());
            self.scroll_unfold = Some(unfold);
        } else {
            self.scroll_unfold = None;
        }
        self.load_active_view(cx);
        let target = HistoryVisit::of(self.period, self.subject.clone());
        cx.emit(HistoryEvent::Visit {
            target: Box::new(target),
            prev: Box::new(prev),
        });
        cx.notify();
    }

    /// Opens an Artist, Album, or Song history view keeping the current period.
    pub(super) fn open_subject(&mut self, subject: HistorySubjectRef, cx: &mut Context<Self>) {
        self.jump_open = false;
        self.jump_query.clear();
        self.hover = None;
        self.row_hover_month = None;
        self.day_hover = None;
        self.session_hover = None;
        if self.subject.as_ref() == Some(&subject) && matches!(self.screen, HistoryScreen::Period) {
            cx.notify();
            return;
        }
        let prev = self.snapshot_visit(cx);
        self.subject = Some(subject);
        self.screen = HistoryScreen::Period;
        self.scroll_unfold = None;
        self.pending_top = None;
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        self.load_active_view(cx);
        let target = HistoryVisit::of(self.period, self.subject.clone());
        cx.emit(HistoryEvent::Visit {
            target: Box::new(target),
            prev: Box::new(prev),
        });
        cx.notify();
    }

    /// Drops the active subject while keeping the current period ("All music in <period>").
    pub(super) fn clear_subject(&mut self, cx: &mut Context<Self>) {
        if self.subject.is_none() {
            return;
        }
        self.jump_open = false;
        self.jump_query.clear();
        let prev = self.snapshot_visit(cx);
        self.subject = None;
        self.screen = HistoryScreen::Period;
        self.scroll_unfold = None;
        self.pending_top = None;
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        self.apply_period(self.period);
        self.load_active_view(cx);
        let target = HistoryVisit::of(self.period, None);
        cx.emit(HistoryEvent::Visit {
            target: Box::new(target),
            prev: Box::new(prev),
        });
        cx.notify();
    }

    /// Widens the active subject to Lifetime ("Full artist/album/track history").
    pub(super) fn widen_subject_to_lifetime(&mut self, cx: &mut Context<Self>) {
        if self.period.is_lifetime() {
            return;
        }
        self.choose_period(HistoryPeriod::Lifetime, cx);
    }

    /// Opens a searchable, sortable "All" directory for the current period and optional subject.
    pub(super) fn open_directory(&mut self, kind: DirectoryKind, cx: &mut Context<Self>) {
        self.jump_open = false;
        self.jump_query.clear();
        let prev = self.snapshot_visit(cx);
        let order = HeardOrder::Plays;
        self.screen = HistoryScreen::Directory {
            kind,
            query: String::new(),
            order,
        };
        self.dir_field.update(cx, |field, cx| {
            field.clear_quiet(cx);
            field.set_placeholder(kind.placeholder(), cx);
        });
        self.scroll_unfold = None;
        self.pending_top = None;
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        self.load_directory(kind, order, false, 0, cx);
        let target = HistoryVisit::directory(self.period, self.subject.clone(), kind);
        cx.emit(HistoryEvent::Visit {
            target: Box::new(target),
            prev: Box::new(prev),
        });
        cx.notify();
    }

    /// Returns from a searchable directory back to its originating Period or Subject view.
    pub(super) fn close_directory(&mut self, cx: &mut Context<Self>) {
        let prev = self.snapshot_visit(cx);
        self.screen = HistoryScreen::Period;
        self.scroll_unfold = None;
        self.pending_top = None;
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        self.load_active_view(cx);
        let target = HistoryVisit::of(self.period, self.subject.clone());
        cx.emit(HistoryEvent::Visit {
            target: Box::new(target),
            prev: Box::new(prev),
        });
        cx.notify();
    }

    /// Changes sort order in the active searchable directory and reloads from offset 0.
    pub(super) fn set_directory_order(&mut self, next: HeardOrder, cx: &mut Context<Self>) {
        let HistoryScreen::Directory { kind, order, .. } = &mut self.screen else {
            return;
        };
        if *order == next {
            return;
        }
        *order = next;
        let kind = *kind;
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        self.load_directory(kind, next, false, 0, cx);
        cx.notify();
    }

    /// Clears the directory search input.
    pub(super) fn clear_directory_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dir_field
            .update(cx, |field, cx| field.clear(window, cx));
        if let HistoryScreen::Directory { query, .. } = &mut self.screen {
            query.clear();
        }
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        self.on_directory_query_changed(cx);
        cx.notify();
    }

    /// Fetches the next page of directory items when `loaded < total`.
    pub(super) fn load_directory_more(&mut self, cx: &mut Context<Self>) {
        let HistoryScreen::Directory { kind, order, .. } = self.screen else {
            return;
        };
        self.load_directory(kind, order, true, 0, cx);
    }

    fn on_directory_query_changed(&mut self, cx: &mut Context<Self>) {
        let HistoryScreen::Directory {
            kind,
            ref query,
            order,
        } = self.screen
        else {
            return;
        };
        let has_query = !query.trim().is_empty();
        if has_query {
            if let Some(read) = &self.dir_read
                && !read.loading
                && !read.loading_more
                && !read.searching_all
                && (read.items.len() as u64) < read.total
                && read.items.len() < DIR_SEARCH_CAP
            {
                let target = (read.total as usize).min(DIR_SEARCH_CAP);
                self.load_directory(kind, order, true, target, cx);
            } else {
                self.enrich_directory(cx);
            }
        } else {
            if let Some(read) = &mut self.dir_read
                && read.searching_all
            {
                read.searching_all = false;
                read.loading_more = false;
                self.reading_dir = None;
            }
            self.enrich_directory(cx);
        }
    }

    fn load_directory(
        &mut self,
        kind: DirectoryKind,
        order: HeardOrder,
        append: bool,
        min_count: usize,
        cx: &mut Context<Self>,
    ) {
        self.load_directory_inner(kind, order, append, min_count, false, cx);
    }

    fn load_directory_inner(
        &mut self,
        kind: DirectoryKind,
        order: HeardOrder,
        append: bool,
        min_count: usize,
        preserve: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.v20 {
            self.reading_dir = None;
            self.enriching_dir = None;
            self.dir_read = None;
            return;
        }
        let target_count = min_count.max(if append { 0 } else { 250 });
        let keep_existing = preserve
            && !append
            && self
                .dir_read
                .as_ref()
                .is_some_and(|r| r.items.kind() == kind && !r.loading && !r.failed);
        let offset = if append {
            let Some(read) = &mut self.dir_read else {
                return;
            };
            if read.loading_more {
                return;
            }
            read.loading_more = true;
            read.searching_all = target_count > read.items.len() + 250;
            read.items.len() as u32
        } else if keep_existing {
            0
        } else {
            self.dir_read = Some(DirectoryRead::loading(kind));
            self.enriching_dir = None;
            0
        };
        let Some(net) = &self.net else {
            if !keep_existing && let Some(read) = &mut self.dir_read {
                read.loading = false;
                read.loading_more = false;
                read.searching_all = false;
                read.failed = true;
            }
            cx.notify();
            return;
        };
        let period = self.period;
        let subject = self.subject.clone();
        let (from_date, to_date) = period.date_range();
        let artist = subject.as_ref().and_then(HistorySubjectRef::artist_filter);
        let batch = if keep_existing {
            (target_count as u32).clamp(250, 1000)
        } else if target_count > usize::try_from(offset).unwrap_or(0) + 250 {
            500
        } else {
            250
        };
        let params = HeardListParams {
            order: Some(order),
            limit: Some(batch),
            offset: (offset > 0).then_some(offset),
            from_date,
            to_date,
            artist,
            when: None,
        };
        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            let fetch_page = |p: HeardListParams| {
                let client = Arc::clone(&client);
                async move {
                    match kind {
                        DirectoryKind::Artists => client
                            .call::<HistoryArtists>(&p)
                            .await
                            .ok()
                            .map(|r| (DirectoryItems::Artists(r.artists), r.total)),
                        DirectoryKind::Albums => client
                            .call::<HistoryAlbums>(&p)
                            .await
                            .ok()
                            .map(|r| (DirectoryItems::Albums(r.albums), r.total)),
                        DirectoryKind::Songs => client
                            .call::<HistorySongs>(&p)
                            .await
                            .ok()
                            .map(|r| (DirectoryItems::Songs(r.songs), r.total)),
                    }
                }
            };
            if !keep_existing {
                return fetch_page(params).await;
            }
            // Fetch all pages up to target_count into one buffer before swapping,
            // so a live reload never shrinks a long list and clamps scroll.
            let mut acc = match kind {
                DirectoryKind::Artists => DirectoryItems::Artists(Vec::new()),
                DirectoryKind::Albums => DirectoryItems::Albums(Vec::new()),
                DirectoryKind::Songs => DirectoryItems::Songs(Vec::new()),
            };
            let mut next_off = 0u32;
            let total;
            loop {
                let remaining = target_count.saturating_sub(acc.len());
                let lim = (remaining as u32).clamp(1, 1000);
                let mut page_params = params.clone();
                page_params.limit = Some(lim);
                page_params.offset = (next_off > 0).then_some(next_off);
                let (page_items, page_total) = fetch_page(page_params).await?;
                let got = page_items.len();
                match (&mut acc, page_items) {
                    (DirectoryItems::Artists(dst), DirectoryItems::Artists(src)) => {
                        dst.extend(src);
                    }
                    (DirectoryItems::Albums(dst), DirectoryItems::Albums(src)) => {
                        dst.extend(src);
                    }
                    (DirectoryItems::Songs(dst), DirectoryItems::Songs(src)) => {
                        dst.extend(src);
                    }
                    _ => {}
                }
                next_off = acc.len() as u32;
                if got == 0 || acc.len() >= target_count || (acc.len() as u64) >= page_total {
                    total = page_total;
                    break;
                }
            }
            Some((acc, total))
        });
        self.reading_dir = Some(cx.spawn(async move |this, cx| {
            if let Ok(resp) = handle.await {
                this.update(cx, |page, cx| {
                    let Some(read) = &mut page.dir_read else {
                        return;
                    };
                    read.loading = false;
                    read.loading_more = false;
                    let mut continue_target = 0usize;
                    if let Some((items, total)) = resp {
                        read.failed = false;
                        read.total = total;
                        let added = items.len();
                        if append {
                            match (&mut read.items, items) {
                                (DirectoryItems::Artists(dst), DirectoryItems::Artists(src)) => {
                                    dst.extend(src);
                                }
                                (DirectoryItems::Albums(dst), DirectoryItems::Albums(src)) => {
                                    dst.extend(src);
                                }
                                (DirectoryItems::Songs(dst), DirectoryItems::Songs(src)) => {
                                    dst.extend(src);
                                }
                                _ => {}
                            }
                        } else {
                            read.items = items;
                        }
                        let loaded = read.items.len();
                        let has_query = matches!(
                            &page.screen,
                            HistoryScreen::Directory { query, .. } if !query.trim().is_empty()
                        );
                        let want = if has_query {
                            target_count.max((total as usize).min(DIR_SEARCH_CAP))
                        } else {
                            target_count
                        };
                        if added > 0 && (loaded as u64) < total && loaded < want {
                            continue_target = want;
                        } else {
                            read.searching_all = false;
                        }
                        page.enrich_directory(cx);
                    } else if !keep_existing {
                        read.searching_all = false;
                        read.failed = true;
                    } else {
                        read.searching_all = false;
                    }
                    if continue_target > 0 {
                        page.load_directory(kind, order, true, continue_target, cx);
                    }
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    fn enrich_directory(&mut self, cx: &mut Context<Self>) {
        let (Some(net), Some(read)) = (&self.net, &self.dir_read) else {
            return;
        };
        let needle = match &self.screen {
            HistoryScreen::Directory { query, .. } => query.trim().to_ascii_lowercase(),
            _ => String::new(),
        };
        let (artist_ids, album_rgs): (Vec<ArtistId>, Vec<ReleaseGroupId>) = match &read.items {
            DirectoryItems::Artists(list) => (
                list.iter()
                    .filter(|a| needle.is_empty() || a.name.to_ascii_lowercase().contains(&needle))
                    .filter_map(|a| a.artist_id)
                    .filter(|id| !read.artist_art.contains_key(id))
                    .take(24)
                    .collect(),
                Vec::new(),
            ),
            DirectoryItems::Albums(list) => (
                Vec::new(),
                list.iter()
                    .filter(|a| {
                        needle.is_empty()
                            || a.name.to_ascii_lowercase().contains(&needle)
                            || a.artist_name.to_ascii_lowercase().contains(&needle)
                    })
                    .filter_map(|a| a.release_group_id)
                    .filter(|rg| !read.album_tiles.contains_key(rg))
                    .take(24)
                    .collect(),
            ),
            DirectoryItems::Songs(_) => return,
        };
        if artist_ids.is_empty() && album_rgs.is_empty() {
            return;
        }
        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            let a_futs = artist_ids.into_iter().map(|id| {
                let c = Arc::clone(&client);
                async move {
                    let img = c
                        .call::<ArtistsGet>(&ArtistGetParams { artist_id: id })
                        .await
                        .ok()
                        .and_then(|p| p.artist.image_id.map(Id::from));
                    (id, img)
                }
            });
            let al_futs = album_rgs.into_iter().map(|rg| {
                let c = Arc::clone(&client);
                async move {
                    let tile = c
                        .call::<AlbumsGet>(&AlbumGetParams {
                            album: AlbumRef::ReleaseGroup { id: rg },
                        })
                        .await
                        .ok()
                        .map(|p| p.tile);
                    (rg, tile)
                }
            });
            tokio::join!(
                futures::future::join_all(a_futs),
                futures::future::join_all(al_futs),
            )
        });
        self.enriching_dir = Some(cx.spawn(async move |this, cx| {
            if let Ok((a_res, al_res)) = handle.await {
                this.update(cx, |page, cx| {
                    if let Some(read) = &mut page.dir_read {
                        for (id, img) in a_res {
                            if let Some(img) = img {
                                read.artist_art.insert(id, img);
                            }
                        }
                        for (rg, tile) in al_res {
                            if let Some(tile) = tile {
                                read.album_tiles.insert(rg, tile);
                            }
                        }
                        cx.notify();
                    }
                })
                .ok();
            }
        }));
    }

    /// Sets or clears the "Heard on" album filter on the active Song subject.
    pub(super) fn set_song_album_filter(
        &mut self,
        filter: Option<SongAlbumFilter>,
        cx: &mut Context<Self>,
    ) {
        if let Some(HistorySubjectRef::Song { album_filter, .. }) = &mut self.subject {
            *album_filter = filter.clone();
            if let Some(read) = &mut self.subject_read
                && let HistorySubjectRef::Song {
                    album_filter: rf, ..
                } = &mut read.subject
            {
                *rf = filter;
            }
            cx.notify();
        }
    }

    /// Reloads whichever screen is currently visible without blanking loaded Directory or Context.
    fn load_active_screen(&mut self, cx: &mut Context<Self>) {
        match self.screen.clone() {
            HistoryScreen::Period => self.load_active_view(cx),
            HistoryScreen::PlayContext { play_id } => {
                let already_loaded = self
                    .context_read
                    .as_ref()
                    .is_some_and(|r| r.focal_play_id == play_id && !r.loading && !r.failed);
                if !already_loaded {
                    self.load_play_context(play_id, cx);
                }
            }
            HistoryScreen::Directory { kind, order, .. } => {
                let loaded = self.dir_read.as_ref().map_or(0, |r| r.items.len());
                self.load_directory_inner(kind, order, false, loaded, true, cx);
            }
        }
    }

    /// Loads either the active Subject view or the active Period view.
    fn load_active_view(&mut self, cx: &mut Context<Self>) {
        if let Some(subject) = self.subject.clone() {
            self.load_subject(subject, self.period, cx);
        } else {
            self.reading_subject = None;
            self.reading_subject_more = None;
            self.enriching_subject = None;
            self.subject_read = None;
            self.load_active_period(cx);
        }
    }

    /// Expands all play-time chips for one listening day on a Subject view.
    pub(super) fn expand_subject_day(&mut self, iso: String, cx: &mut Context<Self>) {
        if let Some(read) = &mut self.subject_read {
            read.expanded_days.insert(iso);
            cx.notify();
        }
    }

    /// Scrolls the Month view down to the Day by day section heading.
    pub(super) fn scroll_to_day_table(&mut self, cx: &mut Context<Self>) {
        let max = self.scroll.read(cx).max();
        if max <= 0. {
            return;
        }
        let target = if let Some(day_y) = self.day_table_y.get() {
            let rel = day_y - self.content_origin_y.get();
            (rel - 72.).clamp(0., max)
        } else {
            max
        };
        self.scroll.update(cx, |s, _| s.shift(target - s.top()));
        cx.notify();
    }

    fn load_subject(
        &mut self,
        subject: HistorySubjectRef,
        period: HistoryPeriod,
        cx: &mut Context<Self>,
    ) {
        self.load_subject_with_min(subject, period, 0, cx);
    }

    fn load_subject_with_min(
        &mut self,
        subject: HistorySubjectRef,
        period: HistoryPeriod,
        min_plays: usize,
        cx: &mut Context<Self>,
    ) {
        if !self.v20 {
            self.reading_subject = None;
            self.reading_subject_more = None;
            self.enriching_subject = None;
            self.subject_read = None;
            return;
        }
        let same = self
            .subject_read
            .as_ref()
            .is_some_and(|r| r.subject == subject && r.period == period && !r.loading);
        let initial_artist_ref = match &subject {
            HistorySubjectRef::Album {
                artist_name,
                artist_key,
                ..
            }
            | HistorySubjectRef::Song {
                artist_name,
                artist_key,
                ..
            } => self
                .calendar()
                .and_then(|c| c.artist_ref_by_name(artist_name))
                .filter(|r| {
                    artist_key.is_empty()
                        || matches!(
                            r,
                            HistorySubjectRef::Artist { key: Some(k), .. } if k == artist_key
                        )
                })
                .or_else(|| {
                    (!artist_key.is_empty()).then(|| HistorySubjectRef::Artist {
                        name: artist_name.clone(),
                        artist_id: None,
                        key: Some(artist_key.clone()),
                    })
                }),
            HistorySubjectRef::Artist { .. } => None,
        };
        if !same {
            self.enriching_subject = None;
            let mut loading_read = SubjectRead::loading(subject.clone(), period);
            loading_read.focal_artist_ref = initial_artist_ref.clone();
            self.subject_read = Some(loading_read);
        } else if let Some(read) = &mut self.subject_read {
            read.loading_more_plays = false;
        }
        self.reading_subject_more = None;
        let Some(net) = &self.net else {
            if !same && let Some(read) = &mut self.subject_read {
                read.loading = false;
                read.failed = true;
            }
            cx.notify();
            return;
        };

        let (from_date, to_date) = period.date_range();
        let by = match period {
            HistoryPeriod::Lifetime | HistoryPeriod::Year(_) => SpanGranularity::Month,
            HistoryPeriod::Month(..) | HistoryPeriod::Day(..) => SpanGranularity::Day,
        };
        let wire_subject = subject.to_contract();
        let artist_filter = subject.artist_filter();
        let is_artist = matches!(subject, HistorySubjectRef::Artist { .. });
        let is_song = matches!(subject, HistorySubjectRef::Song { .. });
        let want_plays = matches!(period, HistoryPeriod::Day(..))
            || matches!(
                subject,
                HistorySubjectRef::Album { .. } | HistorySubjectRef::Song { .. }
            );
        let song_match_info = match &subject {
            HistorySubjectRef::Song {
                recording_id,
                artist_key,
                title_key,
                ..
            } => Some((*recording_id, artist_key.clone(), title_key.clone())),
            _ => None,
        };
        // Resolve the hub's exact HeardArtist record (opaque key + optional library artist_id)
        // for Album/Track eyebrows when the calendar didn't already carry an artist_id.
        let need_eyebrow_lookup = matches!(
            &subject,
            HistorySubjectRef::Album { .. } | HistorySubjectRef::Song { .. }
        ) && !matches!(
            initial_artist_ref,
            Some(HistorySubjectRef::Artist {
                artist_id: Some(_),
                ..
            })
        );
        let eyebrow_key = match &subject {
            HistorySubjectRef::Album { artist_key, .. }
            | HistorySubjectRef::Song { artist_key, .. }
                if need_eyebrow_lookup && !artist_key.is_empty() =>
            {
                Some(artist_key.clone())
            }
            _ => None,
        };

        let song_artist_key = song_match_info.as_ref().map(|(_, k, _)| k.clone());
        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            let span_params = HistorySpanParams {
                subject: Some(wire_subject.clone()),
                from_date: from_date.clone(),
                to_date: to_date.clone(),
                by,
                when: None,
            };
            let span_fut = client.call::<HistorySpanCall>(&span_params);
            let albums_fut = async {
                if !is_artist {
                    return None;
                }
                client
                    .call::<HistoryAlbums>(&HeardListParams {
                        order: Some(HeardOrder::Plays),
                        limit: Some(8),
                        from_date: from_date.clone(),
                        to_date: to_date.clone(),
                        artist: artist_filter.clone(),
                        ..Default::default()
                    })
                    .await
                    .ok()
            };
            let songs_fut = async {
                if is_artist {
                    client
                        .call::<HistorySongs>(&HeardListParams {
                            order: Some(HeardOrder::Plays),
                            limit: Some(10),
                            from_date: from_date.clone(),
                            to_date: to_date.clone(),
                            artist: artist_filter.clone(),
                            ..Default::default()
                        })
                        .await
                        .ok()
                } else if is_song
                    && let Some(ref a_key) = song_artist_key
                    && !a_key.is_empty()
                {
                    client
                        .call::<HistorySongs>(&HeardListParams {
                            order: Some(HeardOrder::Plays),
                            limit: Some(100),
                            from_date: from_date.clone(),
                            to_date: to_date.clone(),
                            artist: Some(HistoryArtistParams {
                                artist_id: None,
                                key: Some(a_key.clone()),
                            }),
                            ..Default::default()
                        })
                        .await
                        .ok()
                } else {
                    None
                }
            };
            let plays_fut = async {
                if !want_plays {
                    return None;
                }
                let lifetime = period.is_lifetime();
                let mut page = client
                    .call::<HistoryPlaysCall>(&HistoryPlaysParams {
                        from_date: from_date.clone(),
                        to_date: to_date.clone(),
                        subject: Some(wire_subject.clone()),
                        limit: Some(250),
                        ..Default::default()
                    })
                    .await
                    .ok()?;
                let mut pages = 1usize;
                while min_plays > page.plays.len() && pages < 20 {
                    let cursor = if lifetime { page.older } else { page.newer };
                    let Some(cursor) = cursor else { break };
                    let Ok(extra) = client
                        .call::<HistoryPlaysCall>(&HistoryPlaysParams {
                            from_date: from_date.clone(),
                            to_date: to_date.clone(),
                            subject: Some(wire_subject.clone()),
                            before: lifetime.then_some(cursor),
                            after: (!lifetime).then_some(cursor),
                            limit: Some(250),
                            ..Default::default()
                        })
                        .await
                    else {
                        break;
                    };
                    if lifetime {
                        page.older = extra.older;
                    } else {
                        page.newer = extra.newer;
                    }
                    let before_len = page.plays.len();
                    merge_plays_sorted(&mut page.plays, extra.plays);
                    pages += 1;
                    if page.plays.len() == before_len {
                        break;
                    }
                }
                let has_more = if lifetime {
                    page.older.is_some()
                } else {
                    page.newer.is_some()
                };
                if has_more {
                    complete_boundary_day(&client, &wire_subject, lifetime, &mut page.plays).await;
                }
                Some(page)
            };
            let artist_match_fut = async {
                let target_key = eyebrow_key?;
                let list = client
                    .call::<HistoryArtists>(&HeardListParams {
                        order: Some(HeardOrder::Plays),
                        limit: Some(100),
                        from_date: from_date.clone(),
                        to_date: to_date.clone(),
                        ..Default::default()
                    })
                    .await
                    .ok()?;
                list.artists
                    .iter()
                    .find(|a| a.key == target_key)
                    .map(HistorySubjectRef::from_artist)
            };
            let (span, albums, songs, plays, matched_artist) =
                tokio::join!(span_fut, albums_fut, songs_fut, plays_fut, artist_match_fut,);
            (span.ok(), albums, songs, plays, matched_artist)
        });
        self.reading_subject = Some(cx.spawn(async move |this, cx| {
            if let Ok((span, albums, songs, plays, matched_artist)) = handle.await {
                this.update(cx, |page, cx| {
                    let prev = page
                        .subject_read
                        .take()
                        .filter(|r| r.subject == subject && r.period == period);
                    if span.is_none()
                        && plays.is_none()
                        && prev.as_ref().is_some_and(|old| !old.loading)
                    {
                        page.subject_read = prev;
                        cx.notify();
                        return;
                    }
                    let mut read = SubjectRead::loading(subject.clone(), period);
                    let mut keep_loaded_plays = false;
                    if let Some(old) = prev {
                        read.art = old.art;
                        read.library_album_tile = old.library_album_tile;
                        read.album_tiles = old.album_tiles;
                        read.expanded_days = old.expanded_days;
                        if let Some(p) = &plays
                            && old.plays.len() > p.plays.len()
                        {
                            // Merge the fresh page into the expanded play list so new
                            // plays appear without discarding loaded extra pages.
                            let mut merged = old.plays;
                            merge_plays_sorted(&mut merged, p.plays.clone());
                            read.plays = merged;
                            read.plays_older = old.plays_older;
                            read.plays_newer = old.plays_newer;
                            keep_loaded_plays = true;
                        }
                    }
                    read.focal_artist_ref = matched_artist.or(initial_artist_ref);
                    read.failed = span.is_none() && plays.is_none();
                    read.span = span;
                    if let Some(al) = albums {
                        read.albums = al.albums;
                        read.albums_total = al.total;
                    }
                    if let Some(sg) = songs {
                        if let Some((rec_id, a_key, t_key)) = song_match_info {
                            if let Some(hit) = sg.songs.iter().find(|s| {
                                rec_id.is_some_and(|r| s.recording_id == Some(r))
                                    || (s.artist_key == a_key && s.title_key == t_key)
                            }) {
                                read.song_albums = hit.albums.clone();
                            }
                        } else {
                            read.songs = sg.songs;
                            read.songs_total = sg.total;
                        }
                    }
                    if !keep_loaded_plays && let Some(p) = plays {
                        read.plays = p.plays;
                        read.plays_older = p.older;
                        read.plays_newer = p.newer;
                    }
                    read.loading = false;
                    page.subject_read = Some(read);
                    page.enrich_subject(cx);
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    /// Loads the next page of chronological plays on a Subject view (Album/Song/Day).
    pub(super) fn load_subject_more_plays(&mut self, cx: &mut Context<Self>) {
        let (Some(net), Some(read)) = (&self.net, &mut self.subject_read) else {
            return;
        };
        if read.loading_more_plays {
            return;
        }
        let lifetime = read.period.is_lifetime();
        let cursor = if lifetime {
            read.plays_older
        } else {
            read.plays_newer
        };
        let Some(cursor) = cursor else { return };
        read.loading_more_plays = true;
        let subject = read.subject.clone();
        let period = read.period;
        let (from_date, to_date) = period.date_range();
        let wire_subject = subject.to_contract();
        cx.notify();

        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            let mut extra = client
                .call::<HistoryPlaysCall>(&HistoryPlaysParams {
                    from_date,
                    to_date,
                    subject: Some(wire_subject.clone()),
                    before: lifetime.then_some(cursor),
                    after: (!lifetime).then_some(cursor),
                    limit: Some(250),
                    ..Default::default()
                })
                .await
                .ok()?;
            let has_more = if lifetime {
                extra.older.is_some()
            } else {
                extra.newer.is_some()
            };
            if has_more {
                complete_boundary_day(&client, &wire_subject, lifetime, &mut extra.plays).await;
            }
            Some(extra)
        });
        self.reading_subject_more = Some(cx.spawn(async move |this, cx| {
            if let Ok(resp) = handle.await {
                this.update(cx, |page, cx| {
                    let Some(read) = &mut page.subject_read else {
                        return;
                    };
                    read.loading_more_plays = false;
                    if let Some(extra) = resp {
                        if lifetime {
                            read.plays_older = extra.older;
                        } else {
                            read.plays_newer = extra.newer;
                        }
                        merge_plays_sorted(&mut read.plays, extra.plays);
                    }
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    fn enrich_subject(&mut self, cx: &mut Context<Self>) {
        let (Some(net), Some(read)) = (&self.net, &self.subject_read) else {
            return;
        };
        let subject = read.subject.clone();
        let period = read.period;
        let album_targets: Vec<ReleaseGroupId> = read
            .albums
            .iter()
            .filter_map(|a| a.release_group_id)
            .collect();
        let song_first_rg = read.song_albums.first().and_then(|a| a.release_group_id);
        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            let main_art = match &subject {
                HistorySubjectRef::Artist {
                    artist_id: Some(id),
                    ..
                } => client
                    .call::<ArtistsGet>(&ArtistGetParams { artist_id: *id })
                    .await
                    .ok()
                    .and_then(|p| p.artist.image_id.map(Id::from))
                    .map(|img| (Some(img), None)),
                HistorySubjectRef::Album {
                    release_group_id: Some(rg),
                    ..
                } => client
                    .call::<AlbumsGet>(&AlbumGetParams {
                        album: AlbumRef::ReleaseGroup { id: *rg },
                    })
                    .await
                    .ok()
                    .map(|p| (p.tile.image_id.map(Id::from), Some(p.tile))),
                HistorySubjectRef::Song { .. } => match song_first_rg {
                    Some(rg) => client
                        .call::<AlbumsGet>(&AlbumGetParams {
                            album: AlbumRef::ReleaseGroup { id: rg },
                        })
                        .await
                        .ok()
                        .map(|p| (p.tile.image_id.map(Id::from), None)),
                    None => None,
                },
                _ => None,
            };
            let album_futs = album_targets.into_iter().map(|rg| {
                let c = Arc::clone(&client);
                async move {
                    let tile = c
                        .call::<AlbumsGet>(&AlbumGetParams {
                            album: AlbumRef::ReleaseGroup { id: rg },
                        })
                        .await
                        .ok()
                        .map(|p| p.tile);
                    (rg, tile)
                }
            });
            let tiles_res = futures::future::join_all(album_futs).await;
            let mut tiles = HashMap::new();
            for (rg, tile) in tiles_res {
                if let Some(t) = tile {
                    tiles.insert(rg, t);
                }
            }
            (main_art, tiles)
        });
        let expected_subject = read.subject.clone();
        self.enriching_subject = Some(cx.spawn(async move |this, cx| {
            if let Ok((main_art, tiles)) = handle.await {
                this.update(cx, |page, cx| {
                    if let Some(read) = &mut page.subject_read
                        && read.subject == expected_subject
                        && read.period == period
                    {
                        if let Some((art, lib_tile)) = main_art {
                            read.art = art;
                            read.library_album_tile = lib_tile;
                        }
                        read.album_tiles = tiles;
                        cx.notify();
                    }
                })
                .ok();
            }
        }));
    }

    /// Opens a single play in its surrounding chronological timeline ("Listening in context").
    pub(super) fn open_play_context(&mut self, play_id: PlayId, cx: &mut Context<Self>) {
        self.jump_open = false;
        self.jump_query.clear();
        self.hover = None;
        let prev = self.snapshot_visit(cx);
        self.screen = HistoryScreen::PlayContext { play_id };
        self.scroll_unfold = None;
        self.pending_top = None;
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        self.load_play_context(play_id, cx);
        let target = HistoryVisit::play_context(self.period, self.subject.clone(), play_id);
        cx.emit(HistoryEvent::Visit {
            target: Box::new(target),
            prev: Box::new(prev),
        });
        cx.notify();
    }

    /// Re-focuses another play already visible inside the Listening in context timeline.
    pub(super) fn focus_context_play(&mut self, play_id: PlayId, cx: &mut Context<Self>) {
        self.screen = HistoryScreen::PlayContext { play_id };
        let cal = self.calendar().cloned();
        if let Some(read) = &mut self.context_read {
            read.focal_play_id = play_id;
            read.focal_art = None;
            read.focal_album_tile = None;
            read.focal_artist_ref = None;
            let focal_meta = read.focal_index().and_then(|idx| {
                let hp = read.plays.get(idx)?;
                Some((
                    hp.play.track.artist.clone(),
                    hp.play.track.album.clone(),
                    hp.play.local_date.clone(),
                ))
            });
            if let Some((artist, album, date)) = focal_meta {
                read.focal_artist_ref = artist
                    .as_deref()
                    .and_then(|name| cal.as_ref()?.artist_ref_by_name(name));
                self.lookup_context_art(play_id, artist, album, date, cx);
            }
        }
        cx.notify();
    }

    fn load_play_context(&mut self, play_id: PlayId, cx: &mut Context<Self>) {
        if !self.v20 {
            self.reading_context = None;
            self.reading_context_more = None;
            self.context_read = None;
            return;
        }
        self.context_epoch = self.context_epoch.wrapping_add(1);
        let epoch = self.context_epoch;
        let mut loading_read = ContextRead::loading(play_id);
        loading_read.needs_center = self.pending_top.is_none();
        self.context_read = Some(loading_read);
        self.reading_context_more = None;
        let Some(net) = &self.net else {
            if let Some(r) = &mut self.context_read {
                r.loading = false;
                r.failed = true;
            }
            cx.notify();
            return;
        };
        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            client
                .call::<HistoryPlaysCall>(&HistoryPlaysParams {
                    around_play_id: Some(play_id),
                    limit: Some(40),
                    ..Default::default()
                })
                .await
        });
        self.reading_context = Some(cx.spawn(async move |this, cx| {
            if let Ok(resp) = handle.await {
                this.update(cx, |page, cx| {
                    if page.context_epoch != epoch {
                        return;
                    }
                    let page_data = match resp {
                        Ok(data) => data,
                        Err(err) => {
                            if let Some(r) = &mut page.context_read {
                                r.loading = false;
                                r.failed = !matches!(
                                    err,
                                    ritornel_client::Error::Call(ref rpc)
                                        if rpc.kind() == ritornel_contract::ErrorCode::NotFound
                                );
                            }
                            cx.notify();
                            return;
                        }
                    };
                    let mut read = ContextRead::loading(play_id);
                    read.plays = page_data.plays;
                    read.older = page_data.older;
                    read.newer = page_data.newer;
                    read.loading = false;
                    read.needs_center = page.pending_top.is_none();
                    let meta = read.focal_index().and_then(|idx| {
                        let hp = read.plays.get(idx)?;
                        Some((
                            hp.play.track.artist.clone(),
                            hp.play.track.album.clone(),
                            hp.play.local_date.clone(),
                        ))
                    });
                    if let Some((ref artist, _, _)) = meta {
                        read.focal_artist_ref = artist
                            .as_deref()
                            .and_then(|name| page.calendar()?.artist_ref_by_name(name));
                    }
                    page.context_read = Some(read);
                    if let Some((artist, album, date)) = meta {
                        page.lookup_context_art(play_id, artist, album, date, cx);
                    }
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    fn lookup_context_art(
        &mut self,
        play_id: PlayId,
        artist: Option<String>,
        album: Option<String>,
        local_date: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(net) = &self.net else { return };
        let query = album
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(artist.as_deref().filter(|s| !s.is_empty()));
        let need_artist_ref = self
            .context_read
            .as_ref()
            .is_some_and(|r| r.focal_artist_ref.is_none())
            && artist.as_deref().is_some_and(|s| !s.is_empty());
        if query.is_none() && !need_artist_ref {
            return;
        }
        let q = query.map(str::to_owned);
        let epoch = self.context_epoch;
        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            let search_fut = async {
                let q = q?;
                let res = client
                    .call::<LibrarySearch>(&SearchParams {
                        text: q,
                        limit: Some(5),
                    })
                    .await
                    .ok()?;
                let matched_album = album.as_deref().and_then(|al| {
                    res.albums.iter().find(|tile| {
                        tile.title
                            .as_deref()
                            .is_some_and(|t| t.eq_ignore_ascii_case(al))
                            && artist.as_deref().is_none_or(|ar| {
                                tile.artist_credit
                                    .as_ref()
                                    .is_some_and(|ac| ac.text.eq_ignore_ascii_case(ar))
                            })
                    })
                });
                if let Some(tile) = matched_album {
                    return Some((tile.image_id.map(Id::from), Some(tile.clone())));
                }
                let matched_artist = artist.as_deref().and_then(|ar| {
                    res.artists.iter().find(|a| {
                        a.name
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(ar))
                    })
                });
                matched_artist.map(|a| (a.image_id.map(Id::from), None))
            };
            let artist_ref_fut = async {
                if !need_artist_ref {
                    return None;
                }
                let target_name = artist.as_deref()?;
                let list = client
                    .call::<HistoryArtists>(&HeardListParams {
                        order: Some(HeardOrder::Plays),
                        limit: Some(100),
                        from_date: local_date.clone(),
                        to_date: local_date,
                        ..Default::default()
                    })
                    .await
                    .ok()?;
                list.artists
                    .iter()
                    .find(|a| a.name.eq_ignore_ascii_case(target_name))
                    .map(HistorySubjectRef::from_artist)
            };
            tokio::join!(search_fut, artist_ref_fut)
        });
        cx.spawn(async move |this, cx| {
            if let Ok((art_res, artist_ref)) = handle.await {
                this.update(cx, |page, cx| {
                    if page.context_epoch == epoch
                        && let Some(read) = &mut page.context_read
                        && read.focal_play_id == play_id
                    {
                        if let Some((art, tile)) = art_res {
                            read.focal_art = art;
                            read.focal_album_tile = tile;
                        }
                        if read.focal_artist_ref.is_none() && artist_ref.is_some() {
                            read.focal_artist_ref = artist_ref;
                        }
                        cx.notify();
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    /// Scrolls the Play-in-context timeline back onto the focal play row.
    pub(super) fn center_context_focal(&mut self, cx: &mut Context<Self>) {
        if let Some(read) = &mut self.context_read {
            read.needs_center = true;
            cx.notify();
        }
    }

    /// Loads earlier (`older = true`) or later (`older = false`) plays in Listening in context.
    pub(super) fn load_context_more(&mut self, older: bool, cx: &mut Context<Self>) {
        let (Some(net), Some(read)) = (&self.net, &mut self.context_read) else {
            return;
        };
        let cursor = if older {
            if read.loading_older {
                return;
            }
            let Some(c) = read.older else { return };
            read.loading_older = true;
            c
        } else {
            if read.loading_newer {
                return;
            }
            let Some(c) = read.newer else { return };
            read.loading_newer = true;
            c
        };
        cx.notify();
        let epoch = self.context_epoch;
        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            client
                .call::<HistoryPlaysCall>(&HistoryPlaysParams {
                    before: older.then_some(cursor),
                    after: (!older).then_some(cursor),
                    limit: Some(40),
                    ..Default::default()
                })
                .await
                .ok()
        });
        self.reading_context_more = Some(cx.spawn(async move |this, cx| {
            if let Ok(resp) = handle.await {
                this.update(cx, |page, cx| {
                    if page.context_epoch != epoch {
                        return;
                    }
                    let Some(read) = &mut page.context_read else {
                        return;
                    };
                    if older {
                        read.loading_older = false;
                        if let Some(mut extra) = resp {
                            read.older = extra.older;
                            extra.plays.append(&mut read.plays);
                            read.plays = extra.plays;
                        }
                    } else {
                        read.loading_newer = false;
                        if let Some(extra) = resp {
                            read.newer = extra.newer;
                            read.plays.extend(extra.plays);
                        }
                    }
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    pub(super) fn toggle_session(&mut self, idx: usize, cx: &mut Context<Self>) {
        if self.expand_all_sessions {
            let total = self
                .period_read
                .as_ref()
                .map(|r| route::group_sessions(&r.plays).len())
                .unwrap_or(0);
            self.expanded_sessions = (0..total).filter(|&i| i != idx).collect();
            self.expand_all_sessions = false;
        } else if let Some(pos) = self.expanded_sessions.iter().position(|&i| i == idx) {
            self.expanded_sessions.remove(pos);
        } else {
            self.expanded_sessions.push(idx);
        }
        cx.notify();
    }

    pub(super) fn expand_session(&mut self, idx: usize, cx: &mut Context<Self>) {
        if !self.expand_all_sessions && !self.expanded_sessions.contains(&idx) {
            self.expanded_sessions.push(idx);
        }
        cx.notify();
    }

    pub(super) fn toggle_all_sessions(&mut self, cx: &mut Context<Self>) {
        self.expand_all_sessions = !self.expand_all_sessions;
        self.expanded_sessions.clear();
        cx.notify();
    }

    fn pick_river(&mut self, pick: RiverPick, cx: &mut Context<Self>) {
        let Some(cal) = self.calendar().cloned() else {
            return;
        };
        let Some(year) = cal.year_at(pick.year_idx) else {
            return;
        };
        if self.period == HistoryPeriod::Year(year) {
            if self.v20
                && let Some(m0) = pick.month
            {
                if cal.month_plays(year, m0) > 0 {
                    self.choose_period(HistoryPeriod::Month(year, (m0 + 1) as u8), cx);
                }
                return;
            }
            self.choose_period(HistoryPeriod::Lifetime, cx);
        } else {
            self.choose_period(HistoryPeriod::Year(year), cx);
        }
    }

    fn set_hover(&mut self, hover: Option<RiverHover>, cx: &mut Context<Self>) {
        if self.hover == hover {
            return;
        }
        self.hover = hover;
        let now = Instant::now();
        let still = crate::platform::reduce_motion();
        if self.period.is_lifetime() {
            match hover {
                Some(h) => {
                    self.column.snap(h.year_idx as f32);
                    self.lit.aim(1., still, now);
                }
                None => self.lit.aim(0., still, now),
            }
        }
        cx.notify();
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(net) = &self.net else { return };
        if let Some(problem) = &mut self.problem {
            problem.retrying = true;
            cx.notify();
        }
        let client = Arc::clone(&net.client);
        let read = net.rt().spawn(async move {
            let artists_p = HeardListParams {
                order: Some(HeardOrder::Plays),
                limit: Some(TOP_ARTISTS),
                ..Default::default()
            };
            let albums_p = HeardListParams {
                order: Some(HeardOrder::Plays),
                limit: Some(TOP_ALBUMS),
                ..Default::default()
            };
            let (stream, artists, albums, day) = tokio::join!(
                client.call::<HistoryStreamCall>(&NoParams {}),
                client.call::<HistoryArtists>(&artists_p),
                client.call::<HistoryAlbums>(&albums_p),
                client.call::<HistoryOnThisDay>(&OnThisDayParams { day: None }),
            );
            (stream, artists.ok(), albums.ok(), day.ok())
        });
        self.reading = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            this.update(cx, |page, cx| {
                match answer {
                    Ok((Ok(stream), artists, albums, day)) => {
                        page.revision = stream.library_revision;
                        let calendar = CalendarStream::from_stream(stream).map(Arc::new);
                        let this_year = calendar.as_ref().map(|cal| cal.last_year);
                        let remembered = match (day, this_year) {
                            (Some(day), Some(year)) => thisday::remember(&day, year),
                            _ => Vec::new(),
                        };
                        let (artists_list, artists_total) =
                            artists.map_or_else(|| (Vec::new(), 0), |a| (a.artists, a.total));
                        let (albums_list, albums_total) =
                            albums.map_or_else(|| (Vec::new(), 0), |a| (a.albums, a.total));
                        let prev_period = page.period;
                        let prev_extras =
                            page.read.take().map(|read| read.extras).unwrap_or_default();
                        page.read = Some(Read {
                            calendar,
                            artists: artists_list,
                            artists_total,
                            albums: albums_list,
                            albums_total,
                            remembered,
                            extras: prev_extras,
                        });
                        page.hover = None;
                        page.row_hover_month = None;
                        page.problem = None;
                        page.unheld = false;
                        page.apply_period(prev_period);
                        if page.period != prev_period {
                            cx.emit(HistoryEvent::SyncPeriod(page.period));
                        }
                        page.enrich(cx);
                        page.load_active_screen(cx);
                    }
                    Ok((Err(error), _, _, _)) if no_library(&error) => {
                        page.read = None;
                        page.period_read = None;
                        page.songs_read = SongsRead::default();
                        page.problem = None;
                        page.unheld = true;
                        page.enriching = None;
                        page.reading_period = None;
                        page.reading_songs = None;
                        page.enriching_period = None;
                    }
                    Ok((Err(error), _, _, _)) => page.unreadable(error.to_string()),
                    Err(error) => page.unreadable(error.to_string()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Loads portraits, covers, and per-artist yearly sparklines for the top lifetime rows.
    fn enrich(&mut self, cx: &mut Context<Self>) {
        let (Some(net), Some(read)) = (&self.net, &self.read) else {
            return;
        };
        self.enrich_epoch = self.enrich_epoch.wrapping_add(1);
        let epoch = self.enrich_epoch;
        let artist_targets: Vec<(String, Option<ArtistId>)> = read
            .artists
            .iter()
            .map(|a| (a.key.clone(), a.artist_id))
            .collect();
        let album_targets: Vec<ReleaseGroupId> = read
            .albums
            .iter()
            .filter_map(|a| a.release_group_id)
            .collect();
        if artist_targets.is_empty() && album_targets.is_empty() {
            return;
        }
        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            let mut extras = Extras::default();
            let artist_futs = artist_targets.into_iter().map(|(key, artist_id)| {
                let c = Arc::clone(&client);
                async move {
                    let page = match artist_id {
                        Some(id) => c
                            .call::<ArtistsGet>(&ArtistGetParams { artist_id: id })
                            .await
                            .ok(),
                        None => None,
                    };
                    let params = HistoryArtistParams {
                        artist_id,
                        key: artist_id.is_none().then(|| key.clone()),
                    };
                    let hist = c.call::<HistoryArtist>(&params).await.ok();
                    (key, artist_id, page.and_then(|p| p.artist.image_id), hist)
                }
            });
            let album_futs = album_targets.into_iter().map(|rg_id| {
                let c = Arc::clone(&client);
                async move {
                    let page = c
                        .call::<AlbumsGet>(&AlbumGetParams {
                            album: AlbumRef::ReleaseGroup { id: rg_id },
                        })
                        .await
                        .ok();
                    (rg_id, page.map(|p| p.tile))
                }
            });
            let (artist_res, album_res) = tokio::join!(
                futures::future::join_all(artist_futs),
                futures::future::join_all(album_futs),
            );
            for (key, artist_id, image_id, hist) in artist_res {
                if let (Some(id), Some(img)) = (artist_id, image_id) {
                    extras.artist_art.insert(id, img.into());
                }
                if let Some(hist) = hist
                    && !hist.years.is_empty()
                {
                    extras.artist_years.insert(key, hist.years);
                }
            }
            for (rg_id, tile) in album_res {
                if let Some(tile) = tile {
                    extras.album_tiles.insert(rg_id, tile);
                }
            }
            extras
        });
        self.enriching = Some(cx.spawn(async move |this, cx| {
            if let Ok(extras) = handle.await {
                this.update(cx, |page, cx| {
                    if page.enrich_epoch == epoch
                        && let Some(read) = &mut page.read
                    {
                        read.extras = extras;
                        cx.notify();
                    }
                })
                .ok();
            }
        }));
    }

    /// Loads Contract 20 period data for the active period, keeping `history.songs` independent.
    fn load_active_period(&mut self, cx: &mut Context<Self>) {
        if !self.v20 {
            self.reading_period = None;
            self.reading_songs = None;
            self.enriching_period = None;
            self.period_read = None;
            self.songs_read = SongsRead::default();
            return;
        }
        let period = self.period;
        self.load_songs(period, cx);
        if period.is_lifetime() {
            self.reading_period = None;
            self.enriching_period = None;
            self.period_read = None;
            return;
        }
        let Some(net) = &self.net else { return };
        let same = self
            .period_read
            .as_ref()
            .is_some_and(|r| r.period == period);
        if !same {
            self.period_read = Some(PeriodRead {
                period,
                loading: true,
                ..PeriodRead::default()
            });
        }
        let (from_date, to_date) = period.date_range();
        let by = match period {
            HistoryPeriod::Year(_) => SpanGranularity::Month,
            HistoryPeriod::Month(..) | HistoryPeriod::Day(..) | HistoryPeriod::Lifetime => {
                SpanGranularity::Day
            }
        };
        let is_day = matches!(period, HistoryPeriod::Day(..));
        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            let span_p = HistorySpanParams {
                subject: None,
                from_date: from_date.clone(),
                to_date: to_date.clone(),
                by,
                when: None,
            };
            let artists_p = HeardListParams {
                order: Some(HeardOrder::Plays),
                limit: Some(8),
                from_date: from_date.clone(),
                to_date: to_date.clone(),
                ..Default::default()
            };
            let albums_p = HeardListParams {
                order: Some(HeardOrder::Plays),
                limit: Some(6),
                from_date: from_date.clone(),
                to_date: to_date.clone(),
                ..Default::default()
            };
            let plays_fut = async {
                if !is_day {
                    return Vec::new();
                }
                let mut all = Vec::new();
                let mut after = None;
                for _ in 0..5 {
                    let res = client
                        .call::<HistoryPlaysCall>(&HistoryPlaysParams {
                            from_date: from_date.clone(),
                            to_date: to_date.clone(),
                            after,
                            limit: Some(500),
                            ..Default::default()
                        })
                        .await;
                    let Ok(page) = res else { break };
                    all.extend(page.plays);
                    match page.newer {
                        Some(next) => after = Some(next),
                        None => break,
                    }
                }
                all
            };
            let (span, artists, albums, plays) = tokio::join!(
                client.call::<HistorySpanCall>(&span_p),
                client.call::<HistoryArtists>(&artists_p),
                client.call::<HistoryAlbums>(&albums_p),
                plays_fut,
            );
            (span.ok(), artists.ok(), albums.ok(), plays)
        });
        self.reading_period = Some(cx.spawn(async move |this, cx| {
            if let Ok((span, artists, albums, plays)) = handle.await {
                this.update(cx, |page, cx| {
                    if page.period != period {
                        return;
                    }
                    let (a_list, a_total) =
                        artists.map_or_else(|| (Vec::new(), 0), |a| (a.artists, a.total));
                    let (al_list, al_total) =
                        albums.map_or_else(|| (Vec::new(), 0), |a| (a.albums, a.total));
                    let mut next = PeriodRead::from_span_and_lists(
                        period, span, a_list, a_total, al_list, al_total, plays,
                    );
                    if let HistoryPeriod::Month(y, m) = period {
                        page.jump_days_cache.insert((y, m), next.day_counts.clone());
                    }
                    if let Some(prev) = &page.period_read
                        && prev.period == period
                    {
                        next.artist_art = prev.artist_art.clone();
                        next.artist_series = prev.artist_series.clone();
                        next.album_tiles = prev.album_tiles.clone();
                    }
                    page.period_read = Some(next);
                    page.enrich_period(period, cx);
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    /// Loads `history.songs` independently so slower lifetime rankings never block the page.
    fn load_songs(&mut self, period: HistoryPeriod, cx: &mut Context<Self>) {
        let Some(net) = &self.net else { return };
        if self.songs_read.period != period {
            self.songs_read = SongsRead {
                period,
                data: None,
                loading: true,
            };
        } else {
            self.songs_read.loading = true;
        }
        let (from_date, to_date) = period.date_range();
        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            client
                .call::<HistorySongs>(&HeardListParams {
                    order: Some(HeardOrder::Plays),
                    limit: Some(5),
                    from_date,
                    to_date,
                    ..Default::default()
                })
                .await
                .ok()
        });
        self.reading_songs = Some(cx.spawn(async move |this, cx| {
            if let Ok(songs) = handle.await {
                this.update(cx, |page, cx| {
                    if page.period != period {
                        return;
                    }
                    page.songs_read.loading = false;
                    if let Some(data) = songs {
                        page.songs_read.data = Some(data);
                    }
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    /// Loads portraits, covers, and period sparklines for the active Year/Month/Day read.
    fn enrich_period(&mut self, period: HistoryPeriod, cx: &mut Context<Self>) {
        let (Some(net), Some(read)) = (&self.net, &self.period_read) else {
            return;
        };
        if read.period != period {
            return;
        }
        let artist_targets: Vec<(String, Option<ArtistId>)> = read
            .artists
            .iter()
            .map(|a| (a.key.clone(), a.artist_id))
            .collect();
        let album_targets: Vec<ReleaseGroupId> = read
            .albums
            .iter()
            .filter_map(|a| a.release_group_id)
            .collect();
        if artist_targets.is_empty() && album_targets.is_empty() {
            return;
        }
        let (from_date, to_date) = period.date_range();
        let spark_by = match period {
            HistoryPeriod::Year(_) => Some((SpanGranularity::Month, 12usize)),
            HistoryPeriod::Month(y, m) => {
                Some((SpanGranularity::Day, usize::from(days_in_month(y, m))))
            }
            HistoryPeriod::Day(..) | HistoryPeriod::Lifetime => None,
        };
        let client = Arc::clone(&net.client);
        let handle = net.rt().spawn(async move {
            let artist_futs = artist_targets.into_iter().map(|(key, artist_id)| {
                let c = Arc::clone(&client);
                let from_d = from_date.clone();
                let to_d = to_date.clone();
                async move {
                    let page = match artist_id {
                        Some(id) => c
                            .call::<ArtistsGet>(&ArtistGetParams { artist_id: id })
                            .await
                            .ok(),
                        None => None,
                    };
                    let series = if let Some((by, bins)) = spark_by {
                        let subject = HistorySubject::Artist {
                            artist_id,
                            key: artist_id.is_none().then(|| key.clone()),
                        };
                        c.call::<HistorySpanCall>(&HistorySpanParams {
                            subject: Some(subject),
                            from_date: from_d,
                            to_date: to_d,
                            by,
                            when: None,
                        })
                        .await
                        .ok()
                        .map(|span| span_to_bins(&span, by, bins))
                    } else {
                        None
                    };
                    (key, artist_id, page.and_then(|p| p.artist.image_id), series)
                }
            });
            let album_futs = album_targets.into_iter().map(|rg_id| {
                let c = Arc::clone(&client);
                async move {
                    let page = c
                        .call::<AlbumsGet>(&AlbumGetParams {
                            album: AlbumRef::ReleaseGroup { id: rg_id },
                        })
                        .await
                        .ok();
                    (rg_id, page.map(|p| p.tile))
                }
            });
            let (artist_res, album_res) = tokio::join!(
                futures::future::join_all(artist_futs),
                futures::future::join_all(album_futs),
            );
            let mut art = HashMap::new();
            let mut series_map = HashMap::new();
            for (key, artist_id, image_id, series) in artist_res {
                if let (Some(id), Some(img)) = (artist_id, image_id) {
                    art.insert(id, img.into());
                }
                if let Some(bins) = series {
                    series_map.insert(key, bins);
                }
            }
            let mut tiles = HashMap::new();
            for (rg_id, tile) in album_res {
                if let Some(tile) = tile {
                    tiles.insert(rg_id, tile);
                }
            }
            (art, series_map, tiles)
        });
        self.enriching_period = Some(cx.spawn(async move |this, cx| {
            if let Ok((art, series_map, tiles)) = handle.await {
                this.update(cx, |page, cx| {
                    if let Some(read) = &mut page.period_read
                        && read.period == period
                    {
                        read.artist_art = art;
                        read.artist_series = series_map;
                        read.album_tiles = tiles;
                        cx.notify();
                    }
                })
                .ok();
            }
        }));
    }

    fn unreadable(&mut self, detail: String) {
        if self.read.is_none() {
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
            height: 204.,
            closed: 0.,
            column: self.column.value(),
            open: self.open.value(),
        });
        let year_idx = spread.column_at(x);
        let month = (self.open.value() > 0.85 && year_idx == self.column.value().round() as usize)
            .then(|| spread.step_in_column(year_idx, x))
            .flatten();
        self.set_hover(Some(RiverHover { year_idx, month }), cx);
    }

    /// Dev-tools helper: opens the `n`th year from the end (`0` = latest).
    #[cfg(feature = "dev-tools")]
    pub(crate) fn hold(&mut self, n: usize, cx: &mut Context<Self>) {
        let Some(cal) = self.calendar() else { return };
        let col = cal.years.saturating_sub(1 + n);
        self.pick_river(
            RiverPick {
                year_idx: col,
                month: None,
            },
            cx,
        );
    }

    /// Dev-tools helper for scripted visual inspection of History views and transitions.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn scripted(&mut self, cmd: &str, cx: &mut Context<Self>) {
        let trimmed = cmd.trim();
        if trimmed.eq_ignore_ascii_case("life") || trimmed.eq_ignore_ascii_case("all") {
            self.choose_period(HistoryPeriod::Lifetime, cx);
        } else if trimmed.eq_ignore_ascii_case("jump") {
            self.toggle_jump(cx);
        } else if trimmed.eq_ignore_ascii_case("jump-month") {
            if !self.jump_open {
                self.toggle_jump(cx);
            }
            self.set_jump_mode(JumpMode::Month, cx);
        } else if trimmed.eq_ignore_ascii_case("jump-day") {
            if !self.jump_open {
                self.toggle_jump(cx);
            }
            self.set_jump_mode(JumpMode::Day, cx);
        } else if trimmed.eq_ignore_ascii_case("leave") {
            self.set_hover(None, cx);
        } else if trimmed.eq_ignore_ascii_case("expand-all") {
            self.toggle_all_sessions(cx);
        } else if let Some(rest) = trimmed.strip_prefix("session ")
            && let Ok(idx) = rest.trim().parse::<usize>()
        {
            self.toggle_session(idx, cx);
        } else if let Some(rest) = trimmed.strip_prefix("play ")
            && let Ok(idx) = rest.trim().parse::<usize>()
        {
            let play_id = self
                .subject_read
                .as_ref()
                .and_then(|r| r.plays.get(idx))
                .or_else(|| self.period_read.as_ref().and_then(|r| r.plays.get(idx)))
                .map(|hp| hp.play.play_id);
            if let Some(pid) = play_id {
                self.open_play_context(pid, cx);
            }
        } else if let Some(rest) = trimmed.strip_prefix("subject-artist ")
            && let Ok(idx) = rest.trim().parse::<usize>()
        {
            let subj = self
                .period_read
                .as_ref()
                .and_then(|r| r.artists.get(idx))
                .or_else(|| self.read.as_ref().and_then(|r| r.artists.get(idx)))
                .map(HistorySubjectRef::from_artist);
            if let Some(s) = subj {
                self.open_subject(s, cx);
            }
        } else if let Some(rest) = trimmed.strip_prefix("subject-album ")
            && let Ok(idx) = rest.trim().parse::<usize>()
        {
            let subj = self
                .period_read
                .as_ref()
                .and_then(|r| r.albums.get(idx))
                .or_else(|| self.read.as_ref().and_then(|r| r.albums.get(idx)))
                .map(HistorySubjectRef::from_album);
            if let Some(s) = subj {
                self.open_subject(s, cx);
            }
        } else if let Some(rest) = trimmed.strip_prefix("subject-song ")
            && let Ok(idx) = rest.trim().parse::<usize>()
        {
            let subj = self
                .songs_read
                .data
                .as_ref()
                .and_then(|d| d.songs.get(idx))
                .map(HistorySubjectRef::from_song);
            if let Some(s) = subj {
                self.open_subject(s, cx);
            }
        } else if trimmed.eq_ignore_ascii_case("all-music") {
            self.clear_subject(cx);
        } else if trimmed.eq_ignore_ascii_case("full-subject") {
            self.widen_subject_to_lifetime(cx);
        } else if let Some(rest) = trimmed.strip_prefix("dir ") {
            let kind = match rest.trim().to_ascii_lowercase().as_str() {
                "artists" => Some(DirectoryKind::Artists),
                "albums" => Some(DirectoryKind::Albums),
                "songs" | "tracks" => Some(DirectoryKind::Songs),
                _ => None,
            };
            if let Some(k) = kind {
                self.open_directory(k, cx);
            }
        } else if let Some(rest) = trimmed.strip_prefix("dir-search ") {
            let text = rest.trim().to_owned();
            self.dir_field.update(cx, |f, cx| f.fill(text.clone(), cx));
            if let HistoryScreen::Directory { query, .. } = &mut self.screen {
                *query = text;
                self.on_directory_query_changed(cx);
                cx.notify();
            }
        } else if let Some(rest) = trimmed.strip_prefix("dir-sort ") {
            let ord = match rest.trim().to_ascii_lowercase().as_str() {
                "plays" => Some(HeardOrder::Plays),
                "days" => Some(HeardOrder::Days),
                "first" => Some(HeardOrder::First),
                "last" => Some(HeardOrder::Last),
                _ => None,
            };
            if let Some(o) = ord {
                self.set_directory_order(o, cx);
            }
        } else if let Some(cal) = self.calendar()
            && let Some(period) = parse_quick_date(trimmed, cal.first_year, cal.last_year)
        {
            self.choose_period(period, cx);
        }
    }

    fn render_header(
        &self,
        cal: &Arc<CalendarStream>,
        waters: &Waters,
        view: ViewFrame,
        active_hover_month: Option<usize>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let selected_year = self.river_selected_year();
        let (pose, width, gutter) = (view.pose, view.width, view.gutter);
        let compact = pose.compact;
        let sub_opacity = (1. - ramp(compact, 0.08, 0.65)).clamp(0., 1.);
        let bg = theme::bg();
        let line = theme::line();
        let wash = linear_gradient(
            180.,
            linear_color_stop(waters.wash_top, 0.),
            linear_color_stop(bg, 1.),
        );

        let jump_button = selected_year.is_none().then(|| {
            views::jump_date_button("history-year-jump", self.v20, waters, self.jump_open, cx)
        });

        let title_text = match selected_year {
            Some(year) => year.to_string(),
            None => "History".to_owned(),
        };
        let display_size = if width >= 1100. {
            54.
        } else if width >= 860. {
            46.
        } else {
            36.
        };
        let open_eased = Stage::at(view.open).eased().value();
        let title_size = lerp(display_size, 20., compact);
        let title_h = lerp(display_size + 4., 26., compact);
        let title_track = lerp(-0.036, -0.02, compact);
        let heading = crate::tracked::tracked(
            title_text,
            title_size,
            title_h,
            FontWeight::BOLD,
            theme::ink(),
            title_track,
        );

        let (primary_stat, secondary_stat) = match selected_year {
            Some(year) => {
                let plays = cal.year_plays(year);
                let active_months =
                    (0..12).filter(|&m| cal.month_plays(year, m) > 0).count() as u64;
                let new_plays = cal.new_discovery_plays(year);
                let span_days = self
                    .period_read
                    .as_ref()
                    .filter(|r| r.period == HistoryPeriod::Year(year))
                    .and_then(|r| r.span.as_ref().map(|s| s.days));
                let mut rest = match span_days {
                    Some(days) if days > 0 => plural(days, "listening day"),
                    _ => plural(active_months, "month"),
                };
                if plays > 0 && new_plays > 0 && year != cal.first_year {
                    let pct = ((new_plays as f32 / plays as f32) * 100.).round() as u64;
                    rest.push_str(&format!(" · {pct}% first heard in {year}"));
                }
                (plural(plays, "play"), rest)
            }
            None => (plural(cal.total_plays, "play"), cal.span_label.clone()),
        };

        let back_link = selected_year.map(|_| {
            div()
                .id("history-back-lifetime")
                .debug_selector(|| "history-back-lifetime".into())
                .flex_none()
                .flex()
                .items_center()
                .gap(px(theme::space::XXS))
                .px(px(theme::space::SM))
                .ml(px(-theme::space::SM))
                .h(px(22.))
                .rounded(px(theme::radius::SM))
                .cursor_pointer()
                .hover(theme::hovered)
                .active(theme::pressed)
                .on_click(cx.listener(|page, _, _, cx| {
                    page.choose_period(HistoryPeriod::Lifetime, cx);
                }))
                .child(icon("back", 12., waters.lit))
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(waters.lit)
                        .child("Lifetime"),
                )
        });

        let title_node: AnyElement = if selected_year.is_some() {
            div()
                .id("history-year-title")
                .debug_selector(|| "history-year-title".into())
                .flex()
                .items_center()
                .gap(px(theme::space::SM))
                .px(px(theme::space::SM))
                .ml(px(-theme::space::SM))
                .rounded(px(theme::radius::MD))
                .cursor_pointer()
                .keyboard_disclosure(
                    if self.v20 {
                        "Jump to date"
                    } else {
                        "Jump to year"
                    },
                    self.jump_open,
                    theme::focus_ring(),
                )
                .hover(theme::hovered)
                .active(theme::pressed)
                .on_click(cx.listener(|page, _, _, cx| page.toggle_jump(cx)))
                .child(div().font_family(DISPLAY_FONT).child(heading))
                .child(icon("chevron", 14., theme::dim()))
                .into_any_element()
        } else {
            div()
                .font_family(DISPLAY_FONT)
                .child(heading)
                .into_any_element()
        };

        // Explicit continuous vertical coordinates keep title and controls smooth through fold.
        // In a year view, shift the title clear of the Lifetime link before lifting it beside it.
        let expanded_row_top = lerp(12., 34., open_eased);
        let compact_row_top = (TITLE_COMPACT - 30.) / 2.;
        let (back_shift, lift) = if selected_year.is_some() {
            (
                Stage::at(compact).part(0., 0.45).eased().of(0., 92.),
                Stage::at(compact).part(0.35, 1.).eased().value(),
            )
        } else {
            (0., compact)
        };
        let row_top = lerp(expanded_row_top, compact_row_top, lift);
        let sub_top = row_top + title_h + 2.;
        let back_top = lerp(10., (TITLE_COMPACT - 22.) / 2., compact);

        let title_band = div()
            .relative()
            .w_full()
            .h(px(pose.title))
            .overflow_hidden()
            .when_some(back_link, |band, link| {
                band.child(
                    div()
                        .absolute()
                        .top(px(back_top))
                        .left(px(gutter))
                        .opacity(open_eased.max(compact))
                        .child(link),
                )
            })
            .child(
                div()
                    .absolute()
                    .top(px(row_top))
                    .left(px(gutter + back_shift))
                    .right(px(gutter))
                    .flex()
                    .items_center()
                    .child(title_node)
                    .child(div().flex_1())
                    .children(jump_button),
            )
            .child(
                div()
                    .absolute()
                    .top(px(sub_top))
                    .left(px(gutter))
                    .right(px(gutter))
                    .opacity(sub_opacity)
                    .flex()
                    .items_center()
                    .gap(px(theme::space::MD))
                    .text_size(px(15.))
                    .font_features(crate::bar::tabular())
                    .child(
                        div()
                            .font_weight(theme::text::WEIGHT_MEDIUM)
                            .text_color(theme::ink())
                            .child(primary_stat),
                    )
                    .child(div().text_color(theme::faint()).child("·"))
                    .child(div().text_color(theme::dim()).child(secondary_stat)),
            );

        let river_el = river("history-river", Arc::clone(cal), waters.clone())
            .height(pose.river, pose.closed)
            .chosen(view.column, view.lit)
            .open(view.open, selected_year)
            .hover_state(self.hover.map(|h| h.year_idx), active_hover_month)
            .report_bounds(Rc::clone(&self.river_bounds))
            .on_pick(cx.listener(|page, pick: &RiverPick, _, cx| {
                page.pick_river(*pick, cx);
            }))
            .on_artist(cx.listener(|page, subj: &HistorySubjectRef, _, cx| {
                if page.v20 {
                    page.open_subject(subj.clone(), cx);
                }
            }))
            .on_hover(cx.listener(|page, hover: &Option<RiverHover>, _, cx| {
                page.set_hover(*hover, cx);
            }));

        let readout = (!self.jump_open)
            .then_some(self.hover)
            .flatten()
            .and_then(|h| hover_readout(cal, h, selected_year, waters, view));

        let rule_alpha = ramp(pose.closed, 0.85, 1.);
        div()
            .id("history-header-overlay")
            .absolute()
            .top_0()
            .left_0()
            .w(px(width))
            .h(px(pose.total()))
            .bg(wash)
            .block_mouse_except_scroll()
            .border_b_1()
            .border_color(Rgba {
                a: line.a * rule_alpha,
                ..line
            })
            .flex()
            .flex_col()
            .child(title_band)
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(pose.river + pose.axis))
                    .child(river_el)
                    .children(readout),
            )
    }
}

fn gutter(width: f32) -> f32 {
    if width < 700. {
        theme::space::XXL
    } else {
        ((width - MEASURE) / 2.).round().max(theme::space::PAGE_X)
    }
}

fn rich(
    phrases: &[Phrase],
    italic: Option<std::ops::Range<usize>>,
    pretty: Option<(f32, f32)>,
    window: &Window,
) -> StyledText {
    let mut text = String::new();
    let mut strong = Vec::new();
    for phrase in phrases {
        let start = text.len();
        text.push_str(&phrase.text);
        if phrase.strong {
            strong.push(start..text.len());
        }
    }
    if let Some((size, room)) = pretty {
        text = broken(&text, &strong, italic.as_ref(), size, room, window);
    }
    let mut highlights: Vec<_> = strong
        .into_iter()
        .map(|range| {
            (
                range,
                HighlightStyle {
                    color: Some(theme::ink().into()),
                    font_weight: Some(FontWeight(600.)),
                    ..HighlightStyle::default()
                },
            )
        })
        .collect();
    if let Some(range) = italic {
        highlights.push((
            range,
            HighlightStyle {
                font_style: Some(FontStyle::Italic),
                ..HighlightStyle::default()
            },
        ));
    }
    StyledText::new(text).with_highlights(highlights)
}

fn broken(
    text: &str,
    strong: &[std::ops::Range<usize>],
    italic: Option<&std::ops::Range<usize>>,
    size: f32,
    room: f32,
    window: &Window,
) -> String {
    let base = window.text_style().font();
    let style = |at: usize| {
        (
            strong.iter().any(|range| range.contains(&at)),
            italic.is_some_and(|range| range.contains(&at)),
        )
    };
    let measure = |from: usize, to: usize| -> f32 {
        let mut runs = Vec::new();
        let mut at = from;
        while at < to {
            let (bold, leaning) = style(at);
            let mut end = at + 1;
            while end < to && (!text.is_char_boundary(end) || style(end) == (bold, leaning)) {
                end += 1;
            }
            let mut font = base.clone();
            if bold {
                font.weight = FontWeight(600.);
            }
            if leaning {
                font.style = FontStyle::Italic;
            }
            runs.push(gpui::TextRun {
                len: end - at,
                font,
                color: theme::ink().into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            });
            at = end;
        }
        let word: SharedString = text.get(from..to).unwrap_or_default().to_owned().into();
        f32::from(
            window
                .text_system()
                .shape_line(word, px(size), &runs, None)
                .width,
        )
    };
    let mut starts = vec![0];
    starts.extend(text.match_indices(' ').map(|(at, _)| at + 1));
    let widths: Vec<f32> = starts
        .iter()
        .enumerate()
        .map(|(n, &from)| {
            let to = starts.get(n + 1).map_or(text.len(), |next| next - 1);
            measure(from, to)
        })
        .collect();
    let space_run = gpui::TextRun {
        len: 1,
        font: window.text_style().font(),
        color: theme::ink().into(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let space = f32::from(
        window
            .text_system()
            .shape_line(" ".into(), px(size), &[space_run], None)
            .width,
    );
    let Some(lines) = crate::pretty::breaks(&widths, space, room) else {
        return text.to_owned();
    };
    let mut bytes = text.as_bytes().to_vec();
    for line in lines {
        if let Some(&start) = starts.get(line)
            && let Some(space) = bytes.get_mut(start - 1)
        {
            *space = b'\n';
        }
    }
    String::from_utf8(bytes).unwrap_or_else(|_| text.to_owned())
}

pub(super) fn this_day_block(remembered: &[Remembered], room: f32, window: &Window) -> gpui::Div {
    let quiet = Rgba {
        a: 0.78,
        ..theme::ink()
    };
    let mut day = div().flex().flex_col().child(
        div()
            .pb(px(theme::space::MD))
            .border_b_1()
            .border_color(theme::line())
            .font_family(DISPLAY_FONT)
            .text_size(px(20.))
            .line_height(px(26.))
            .font_weight(theme::text::WEIGHT_SEMIBOLD)
            .text_color(theme::ink())
            .child("On this day"),
    );
    for (at, one) in remembered.iter().enumerate() {
        let plays = thisday::plays_of(one);
        let (said, italic) = match &one.record {
            Some(record) => {
                let start = plays.len() + 1;
                (
                    format!("{plays} {record}."),
                    Some(start..start + record.len()),
                )
            }
            None => (plays, None),
        };
        let said = Phrase {
            text: said,
            strong: false,
        };
        day = day.child(
            div()
                .py(px(theme::space::LG))
                .when(at > 0, |row| row.border_t_1().border_color(theme::line()))
                .child(
                    div()
                        .text_size(px(15.))
                        .line_height(px(21.))
                        .text_color(quiet)
                        .child(rich(
                            &thisday::say_remembered(one),
                            None,
                            Some((15., room)),
                            window,
                        )),
                )
                .child(
                    div()
                        .mt(px(theme::space::XXS))
                        .text_size(px(theme::text::LABEL))
                        .line_height(px(17.))
                        .text_color(theme::faint())
                        .child(rich(std::slice::from_ref(&said), italic, None, window)),
                ),
        );
    }
    day
}

impl Render for HistoryPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (window_width, viewport) = viewport_of(window);
        let width = (window_width - crate::upnext::rail(cx)).max(320.);
        let gutter = gutter(width);
        let content = (width - 2. * gutter).max(200.);
        self.thumbs.clear_protected();

        if let HistoryScreen::PlayContext { .. } = &self.screen
            && let Some(read) = &mut self.context_read
            && !read.loading
            && read.needs_center
        {
            let wide = views::split_columns(content, 0.32).0;
            let y = read.focal_scroll_y(wide, viewport);
            read.needs_center = false;
            if y > 0. {
                self.pending_top = Some((y, 3));
            }
        }

        if let Some((target, tries)) = self.pending_top.take() {
            if self.active_view_loading() {
                self.pending_top = Some((target, tries));
            } else {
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
        }

        let now = Instant::now();
        let still = crate::platform::reduce_motion();
        let mut animating = false;
        let unfold_top = if let Some(mut unfold) = self.scroll_unfold.take() {
            let (next, moving) = unfold.step_to(Feel::SMOOTH, still, now);
            let clamped = next.max(0.);
            if moving && clamped > 0.5 {
                self.scroll_unfold = Some(unfold);
                animating = true;
                clamped
            } else {
                0.
            }
        } else {
            0.
        };

        let frame = self
            .scroll
            .update(cx, |scroll, cx| scroll.frame(viewport, window, cx));
        animating |= frame.animating;
        let fold_top = frame.top.max(unfold_top);

        let (col_val, m_col) = self.column.step_to(Feel::SMOOTH, still, now);
        let (lit_val, m_lit) = self.lit.step_to(Feel::QUICK, still, now);
        let (open_val, m_open) = self.open.step_to(Feel::SMOOTH, still, now);
        animating |= m_col || m_lit || m_open;

        let empty = self.unheld
            || self
                .read
                .as_ref()
                .is_some_and(|read| read.calendar.is_none());

        if let Some(cal) = self.calendar().cloned() {
            let waters = Waters::new(RIVER_HUE, cal.flow.bands().max(1), theme::dark());
            let matched = self.matched_jump_period();
            let scroll_target = self.jump_scroll_target.take().map(|(target, tries)| {
                if tries > 1 {
                    self.jump_scroll_target = Some((target, tries - 1));
                    animating = true;
                }
                target
            });

            let (header, pinned_aside, body, top_inset, spacer_h, anchor_left, anchor_top) =
                match (&self.screen, self.subject.clone()) {
                    (HistoryScreen::PlayContext { .. }, _) => {
                        let header = render_context_header(
                            self.period,
                            self.context_read.as_ref(),
                            &waters,
                            (width, gutter),
                            self.jump_open,
                            cx,
                        );
                        let (aside, body) = if self.v20 {
                            render_play_context(self, &waters, (content, gutter, viewport), cx)
                        } else {
                            (None, render_v20_required(self.period, &waters, gutter, cx))
                        };
                        (
                            header,
                            aside,
                            body,
                            CONTEXT_HEADER_H,
                            CONTEXT_HEADER_H,
                            false,
                            (CONTEXT_HEADER_H - 4.).max(50.),
                        )
                    }
                    (HistoryScreen::Directory { kind, query, order }, subj) => {
                        let query = query.clone();
                        let header = render_directory_header(
                            self.period,
                            subj.as_ref(),
                            &waters,
                            (width, gutter),
                            self.jump_open,
                            cx,
                        );
                        let body = if self.v20 {
                            render_directory(
                                self,
                                (*kind, &query, *order),
                                &waters,
                                (content, gutter),
                                cx,
                            )
                        } else {
                            render_v20_required(self.period, &waters, gutter, cx)
                        };
                        (
                            header,
                            None,
                            body,
                            DIR_BAR_H,
                            DIR_BAR_H,
                            false,
                            (DIR_BAR_H - 4.).max(50.),
                        )
                    }
                    (HistoryScreen::Period, Some(subject)) => {
                        let header = render_subject_header(
                            &subject,
                            self.period,
                            &waters,
                            (width, gutter),
                            self.jump_open,
                            cx,
                        );
                        let body = if self.v20 {
                            render_subject(
                                self,
                                &subject,
                                self.period,
                                &waters,
                                (content, gutter),
                                cx,
                            )
                        } else {
                            render_v20_required(self.period, &waters, gutter, cx)
                        };
                        (
                            header,
                            None,
                            body,
                            SUBJECT_BAR_H,
                            SUBJECT_BAR_H,
                            false,
                            (SUBJECT_BAR_H - 4.).max(50.),
                        )
                    }
                    (HistoryScreen::Period, None) => match self.period {
                        HistoryPeriod::Lifetime | HistoryPeriod::Year(_) => {
                            let selected_year = self.river_selected_year();
                            let pose = Pose::at(fold_top, open_val, river_open_for(viewport));
                            let view = ViewFrame {
                                width,
                                gutter,
                                column: col_val,
                                lit: lit_val,
                                open: open_val,
                                pose,
                            };
                            let active_hover_month = self.row_hover_month.or_else(|| {
                                let hovered = self.hover?;
                                let sel_idx = selected_year.and_then(|y| cal.year_index(y))?;
                                (hovered.year_idx == sel_idx)
                                    .then_some(hovered.month)
                                    .flatten()
                            });
                            let header =
                                self.render_header(&cal, &waters, view, active_hover_month, cx);
                            let body = match selected_year {
                                Some(year) => views::render_year(
                                    self,
                                    active_hover_month,
                                    &cal,
                                    year,
                                    &waters,
                                    (content, gutter),
                                    cx,
                                ),
                                None => views::render_lifetime(
                                    self, &cal, &waters, content, gutter, window, cx,
                                ),
                            };
                            let spacer = (pose.open_total
                                - (unfold_top - frame.top).max(0.).min(pose.travel))
                            .max(pose.total());
                            let a_top = if selected_year.is_some() {
                                (pose.title - 6.).max(50.)
                            } else {
                                (pose.title - 10.).max(50.)
                            };
                            (
                                header,
                                None,
                                body,
                                pose.total(),
                                spacer,
                                selected_year.is_some(),
                                a_top,
                            )
                        }
                        HistoryPeriod::Month(year, month) => {
                            let (header, header_h) = render_period_header(
                                self.period,
                                &cal,
                                self.period_read.as_ref(),
                                &waters,
                                (fold_top, width, gutter),
                                self.jump_open,
                                cx,
                            );
                            let body = if self.v20 {
                                render_month(
                                    self,
                                    (year, month),
                                    &waters,
                                    (content, gutter, viewport),
                                    cx,
                                )
                            } else {
                                render_v20_required(self.period, &waters, gutter, cx)
                            };
                            (
                                header,
                                None,
                                body,
                                header_h,
                                PERIOD_TITLE_OPEN,
                                true,
                                (header_h - 6.).max(50.),
                            )
                        }
                        HistoryPeriod::Day(year, month, day) => {
                            let (header, header_h) = render_period_header(
                                self.period,
                                &cal,
                                self.period_read.as_ref(),
                                &waters,
                                (fold_top, width, gutter),
                                self.jump_open,
                                cx,
                            );
                            let body = if self.v20 {
                                render_day(self, (year, month, day), &waters, content, gutter, cx)
                            } else {
                                render_v20_required(self.period, &waters, gutter, cx)
                            };
                            (
                                header,
                                None,
                                body,
                                header_h,
                                PERIOD_TITLE_OPEN,
                                true,
                                (header_h - 6.).max(50.),
                            )
                        }
                    },
                };

            if let Some(net) = self.net.clone() {
                self.thumbs
                    .fetch_protected(&net, THUMB_PX, cx, |page| &mut page.thumbs);
            }
            let day_counts = self
                .jump_days_cache
                .get(&(self.jump_browse_year, self.jump_browse_month));
            let day_loading =
                self.jump_days_loading == Some((self.jump_browse_year, self.jump_browse_month));
            let popover = self.jump_open.then(|| {
                date_jump_popover(
                    &cal,
                    JumpState {
                        current: self.period,
                        v20: self.v20,
                        mode: self.jump_mode,
                        browse_year: self.jump_browse_year,
                        browse_month: self.jump_browse_month,
                        day_counts,
                        day_loading,
                        query: &self.jump_query,
                        matched,
                        scroll: &self.jump_scroll,
                        scroll_target,
                        anchor_left,
                        anchor_top,
                    },
                    &waters,
                    width,
                    viewport,
                    gutter,
                    cx,
                )
            });
            let overlay = div()
                .relative()
                .w(px(width))
                .h_full()
                .child(header)
                .children(pinned_aside)
                .children(popover);

            if animating {
                window.request_animation_frame();
            }
            let origin_cell = Rc::clone(&self.content_origin_y);
            let origin_marker = gpui::canvas(
                move |bounds, _, _| {
                    origin_cell.set(f32::from(bounds.origin.y));
                },
                |_, (), _, _| {},
            )
            .h(px(0.))
            .w_full();
            return ScrollView::new(
                "history",
                self.scroll.clone(),
                width,
                theme::scrollbar(),
                div()
                    .w(px(width))
                    .flex()
                    .flex_col()
                    .child(origin_marker)
                    .child(div().h(px(spacer_h)).flex_none())
                    .child(body)
                    .child(div().h(px(56.)).flex_none()),
            )
            .wheel_reader(crate::elastic::wheel)
            .aria_label("History")
            .top_inset(top_inset)
            .scrollbar_inset(crate::upnext::scrollbar_inset(cx))
            .overlay(overlay);
        }

        let heading = div()
            .px(px(gutter))
            .mb(px(theme::space::XL))
            .h(px(42.))
            .flex()
            .items_center()
            .child(crate::controls::page_title("History"));
        let mut body = div().w(px(width)).flex().flex_col().child(heading);
        if self.read.is_none()
            && let Some(step) = self.link.read(cx).preparing
        {
            let (title, text) = crate::link::preparing_words(step);
            body = body.child(crate::blank::Blank::new(title, text).render(viewport));
        } else if let Some(problem) = &self.problem {
            body = body.child(
                div()
                    .px(px(gutter))
                    .my(px(theme::space::MD))
                    .child(problem.notice(
                        "Your history could not be read.",
                        cx.listener(|page, _, _, cx| page.load(cx)),
                    )),
            );
        } else if empty {
            body = body.child(
                crate::blank::Blank::new(
                    "Nothing yet.",
                    "As you listen, this becomes a picture of it: the years left to right, \
                     and what they were made of.",
                )
                .render(viewport),
            );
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
                .flex()
                .flex_col()
                .child(div().h(px(20.)).flex_none())
                .child(body)
                .child(div().h(px(48.)).flex_none()),
        )
        .wheel_reader(crate::elastic::wheel)
        .aria_label("History")
        .scrollbar_inset(crate::upnext::scrollbar_inset(cx))
    }
}

/// Maps a `history.span` response into fixed-length sparkline bins (12 months or N days).
fn span_to_bins(
    span: &ritornel_contract::HistorySpan,
    by: SpanGranularity,
    bins: usize,
) -> Vec<u64> {
    let mut out = vec![0u64; bins];
    for bucket in &span.buckets {
        let idx = match by {
            SpanGranularity::Month => bucket
                .period
                .split('-')
                .nth(1)
                .and_then(|m| m.parse::<usize>().ok())
                .and_then(|m| m.checked_sub(1)),
            SpanGranularity::Day => {
                parse_ymd(&bucket.period).and_then(|(_, _, d)| usize::from(d).checked_sub(1))
            }
        };
        if let Some(i) = idx
            && let Some(slot) = out.get_mut(i)
        {
            *slot = bucket.plays;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use ritornel_contract::LibraryEvent;

    use super::*;

    fn shown_page(link: &Entity<Link>, cx: &mut Context<HistoryPage>) -> HistoryPage {
        let mut page = HistoryPage::new_dormant(link, cx);
        page.seen(true, cx);
        page
    }

    #[test]
    fn pose_gives_up_exact_scroll_and_interpolates_continuously() {
        for river_open in [136., 204.] {
            for open in [0., 0.5, 1.] {
                let start = Pose::at(0., open, river_open);
                let mut prev = start;
                let steps = start.travel.ceil() as u32;
                for top in 1..=steps {
                    let top_f = (top as f32).min(start.travel);
                    let now = Pose::at(top_f, open, river_open);
                    assert!(
                        (now.total() - (start.open_total - top_f)).abs() < 0.02,
                        "river_open={river_open} open={open} top={top_f}: {now:?}"
                    );
                    assert!(now.title <= prev.title + 1e-4);
                    assert!(now.river <= prev.river + 1e-4);
                    assert!(now.axis <= prev.axis + 1e-4);
                    prev = now;
                }
                assert!((prev.title - TITLE_COMPACT).abs() < 0.02);
                assert!((prev.river - RIVER_STRIP).abs() < 0.02);
                assert_eq!(
                    Pose::at(start.travel + 200., open, river_open),
                    Pose::at(start.travel, open, river_open)
                );
            }
        }
        // Opening smoothly increases title height with no discontinuous jump.
        let mut prev_title = Pose::at(0., 0., 204.).title;
        for step in 1..=20 {
            let now_title = Pose::at(0., step as f32 / 20., 204.).title;
            assert!(now_title >= prev_title - 1e-4);
            assert!(now_title - prev_title < 3.5);
            prev_title = now_title;
        }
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
        let refused = || {
            let error = RpcError::new(ErrorCode::Internal, "the store is busy");
            ("history.stream".to_owned(), Err(error))
        };
        let empty = serde_json::json!({
            "months": 0, "total": [], "layers": [], "artists": [],
            "daysLeftOut": 0, "libraryRevision": 1,
        });
        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.extend([
                refused(),
                refused(),
                ("history.stream".to_owned(), Ok(empty)),
            ]);
        }
        let (net, asked) = hub(Vec::new(), answers);
        let net = Arc::new(net);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(net)));
        until(cx, "said it could not be read", |cx| {
            page.read_with(cx, |page, _| page.problem.is_some())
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
                        page.problem
                            .as_ref()
                            .is_none_or(|problem| !problem.retrying)
                    })
            });
            if refusals == 2 {
                assert_eq!(page.read_with(cx, |page, _| page.problem.clone()), first);
            }
        }
        page.read_with(cx, |page, _| {
            assert!(page.problem.is_none() && page.read.is_some());
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("notice").is_none());
    }

    #[gpui::test]
    fn the_page_shows_it_is_being_read_again(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, hub, until};

        cx.executor().allow_parking();
        let link = cx.update(crate::link::unlinked);
        let (net, _) = hub(Vec::new(), Answers::default());
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        let retrying = |cx: &mut gpui::TestAppContext| {
            page.read_with(cx, |page, _| {
                page.problem.as_ref().map(|problem| problem.retrying)
            })
        };
        until(cx, "said it could not be read", |cx| {
            retrying(cx) == Some(false)
        });
        let during = page.update(cx, |page, cx| {
            page.load(cx);
            page.problem.as_ref().map(|problem| problem.retrying)
        });
        assert_eq!(during, Some(true));
        until(cx, "failed again", |cx| retrying(cx) == Some(false));
    }

    #[test]
    fn year_jump_query_matches_exact_prefix_and_two_digit_suffix() {
        use super::route::match_year_digits;
        assert_eq!(match_year_digits(2007, 2026, ""), None);
        assert_eq!(match_year_digits(2007, 2026, "2017"), Some(2017));
        assert_eq!(match_year_digits(2007, 2026, "201"), Some(2019));
        assert_eq!(match_year_digits(2007, 2026, "17"), Some(2017));
        assert_eq!(match_year_digits(2007, 2026, "08"), Some(2008));
        assert_eq!(match_year_digits(2007, 2026, "1999"), None);
    }

    #[gpui::test]
    fn disconnect_clears_inflight_reads_and_reconnect_loads_again(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, hub, until};

        cx.executor().allow_parking();
        let empty = serde_json::json!({
            "months": 0, "total": [], "layers": [], "artists": [],
            "daysLeftOut": 0, "libraryRevision": 1,
        });
        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.push_back(("history.stream".to_owned(), Ok(empty.clone())));
        }
        let (first, _) = hub(Vec::new(), answers);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(first))));
        until(cx, "loaded once", |cx| {
            page.read_with(cx, |page, _| page.read.is_some())
        });

        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        page.read_with(cx, |page, _| {
            assert!(page.net.is_none());
            assert!(page.reading.is_none());
            assert!(page.quiet.is_none());
            assert!(page.ready());
        });

        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.push_back(("history.stream".to_owned(), Ok(empty)));
        }
        let (second, asked) = hub(Vec::new(), answers);
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(second))));
        until(cx, "reloaded after reconnect", |_| {
            asked.of("history.stream").len() == 1
        });
    }

    #[gpui::test]
    fn year_jump_popover_picks_a_year_and_unreachable_restore_settles(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::places::tests::{Answers, hub, until};

        cx.executor().allow_parking();
        let total: Vec<u64> = (0..24)
            .map(|i| match i {
                2 => 10,
                15 => 25,
                _ => 0,
            })
            .collect();
        let stream = serde_json::json!({
            "fromMonth": "2016-01",
            "months": 24,
            "total": total,
            "layers": [
                {"year": 2016, "plays": total, "most": vec![Vec::<u32>::new(); 24]}
            ],
            "artists": [],
            "daysLeftOut": 0,
            "libraryRevision": 1,
        });
        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.push_back(("history.stream".to_owned(), Ok(stream)));
        }
        let (net, _) = hub(Vec::new(), answers);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        until(cx, "loaded stream", |cx| {
            page.read_with(cx, |page, _| page.calendar().is_some())
        });
        page.update(cx, |page, cx| {
            page.jump_open = true;
            cx.notify();
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let button = cx.debug_bounds("jump-year-2017");
        assert!(button.is_some(), "2017 button is rendered in year jump");
        cx.simulate_click(button.unwrap_or_default().center(), gpui::Modifiers::none());
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert_eq!(page.period, HistoryPeriod::Year(2017));
            assert!(!page.jump_open);
        });

        // Restoring an unreachable scroll offset settles within two frames and clears pending_top.
        page.update(cx, |page, cx| {
            page.restore(
                HistoryVisit {
                    period: HistoryPeriod::Lifetime,
                    top: 900.,
                    ..HistoryVisit::default()
                },
                cx,
            );
        });
        for _ in 0..3 {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }
        page.read_with(cx, |page, _| {
            assert_eq!(page.period, HistoryPeriod::Lifetime);
            assert!(
                page.pending_top.is_none(),
                "unreachable scroll offset must clamp and stop requesting frames"
            );
        });
    }

    #[gpui::test]
    fn contract_19_hub_shows_quiet_fallback_for_month_without_calling_v20(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::places::tests::{Answers, hub, until};

        cx.executor().allow_parking();
        let total = vec![10u64; 12];
        let stream = serde_json::json!({
            "fromMonth": "2017-01",
            "months": 12,
            "total": total,
            "layers": [{"year": 2017, "plays": total, "most": vec![Vec::<u32>::new(); 12]}],
            "artists": [],
            "daysLeftOut": 0,
            "libraryRevision": 1,
        });
        let answers = Answers::default();
        if let Ok(mut answers) = answers.lock() {
            answers.push_back(("history.stream".to_owned(), Ok(stream)));
        }
        let (net, asked) = hub(Vec::new(), answers);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        until(cx, "loaded stream", |cx| {
            page.read_with(cx, |page, _| page.calendar().is_some())
        });
        // Simulate a Contract 19 server and navigate into a Month period.
        page.update(cx, |page, cx| {
            page.v20 = false;
            page.choose_period(HistoryPeriod::Month(2017, 2), cx);
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(
            asked.of("history.span").is_empty()
                && asked.of("history.songs").is_empty()
                && asked.of("history.plays").is_empty(),
            "must not call contract 20 methods on a contract 19 server"
        );
    }

    #[gpui::test]
    fn restore_preserves_directory_query_order_subject_and_sessions(cx: &mut gpui::TestAppContext) {
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
        let visit = HistoryVisit {
            period: HistoryPeriod::Month(2017, 2),
            subject: Some(HistorySubjectRef::Artist {
                name: "Alder".to_owned(),
                artist_id: None,
                key: Some("alder".to_owned()),
            }),
            screen: HistoryScreen::Directory {
                kind: DirectoryKind::Albums,
                query: "winter".to_owned(),
                order: HeardOrder::Days,
            },
            top: 0.,
            expanded_sessions: vec![0, 2],
            expand_all_sessions: false,
            dir_loaded: 0,
            subject_plays_loaded: 0,
        };
        page.update(cx, |page, cx| page.restore(visit.clone(), cx));
        page.read_with(cx, |page, cx| {
            let snap = page.snapshot_visit(cx);
            assert_eq!(snap, visit);
            assert_eq!(page.dir_field.read(cx).text().as_ref(), "winter");
        });
    }

    #[test]
    fn stacked_series_beyond_five_aggregate_into_other_without_aliasing() {
        let layers = vec![
            ritornel_contract::SpanLayerPlays {
                series: 0,
                plays: 5,
            },
            ritornel_contract::SpanLayerPlays {
                series: 4,
                plays: 2,
            },
            ritornel_contract::SpanLayerPlays {
                series: 5,
                plays: 3,
            },
            ritornel_contract::SpanLayerPlays {
                series: 8,
                plays: 4,
            },
        ];
        let (named, other) = subject::split_stacked_layers(&layers, 16, 5);
        assert_eq!(named, vec![(0, 5), (4, 2)]);
        assert_eq!(other, 9);
    }

    #[test]
    fn context_focal_scroll_adds_summary_height_on_narrow_windows() {
        let mk_play = |id: u8| -> ritornel_contract::HistoryPlay {
            let play_id = PlayId::from(Id::from_bytes([id; 16]));
            ritornel_contract::HistoryPlay {
                play: ritornel_contract::Play {
                    play_id,
                    played_at_ms: Some(1_725_600_000_000 + i64::from(id) * 180_000),
                    local_date: Some("2024-09-06".to_owned()),
                    local_hour: Some(10),
                    zone_name: None,
                    utc_offset_minutes: Some(0),
                    clock_basis: "server_wall".to_owned(),
                    track: ritornel_contract::PlayedTrack {
                        track_id: None,
                        recording_id: None,
                        title: Some(format!("Song {id}")),
                        artist: Some("Alder".to_owned()),
                        album: None,
                    },
                    played_ms: None,
                    duration_ms: None,
                    outcome: ritornel_contract::PlayOutcome::Listened,
                    counts: true,
                    excluded: false,
                    captures: Vec::new(),
                },
                session_start: id == 1,
            }
        };
        let mut read = ContextRead::loading(PlayId::from(Id::from_bytes([2; 16])));
        read.loading = false;
        read.plays = vec![mk_play(1), mk_play(2), mk_play(3)];
        let wide_y = read.focal_scroll_y(true, 700.);
        let narrow_y = read.focal_scroll_y(false, 560.);
        assert!(
            narrow_y > wide_y + 200.,
            "narrow context scroll ({narrow_y}) must exceed wide ({wide_y}) by summary card height"
        );
    }

    #[gpui::test]
    fn restore_holds_pending_top_while_directory_is_loading(cx: &mut gpui::TestAppContext) {
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        page.update(cx, |page, cx| {
            page.v20 = true;
            page.screen = HistoryScreen::Directory {
                kind: DirectoryKind::Artists,
                query: String::new(),
                order: HeardOrder::Plays,
            };
            page.dir_read = Some(DirectoryRead::loading(DirectoryKind::Artists));
            page.pending_top = Some((450., 2));
            cx.notify();
        });
        for _ in 0..3 {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }
        page.read_with(cx, |page, _| {
            assert_eq!(
                page.pending_top,
                Some((450., 2)),
                "pending_top must not expire while directory is still loading"
            );
        });
    }

    #[gpui::test]
    fn live_reload_keeps_subject_data_without_blanking(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, hub, until};

        cx.executor().allow_parking();
        let answers = Answers::default();
        if let Ok(mut a) = answers.lock() {
            a.push_back((
                "history.span".to_owned(),
                Ok(serde_json::json!({
                    "plays": 12,
                    "days": 4,
                    "undated": 0,
                    "buckets": [],
                    "series": [],
                    "libraryRevision": 2
                })),
            ));
        }
        let (net, _asked) = hub(Vec::new(), answers);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
        let subj = HistorySubjectRef::Artist {
            name: "Alder".to_owned(),
            artist_id: None,
            key: Some("alder".to_owned()),
        };
        let period = HistoryPeriod::Month(2024, 11);
        page.update(cx, |page, cx| {
            page.net = Some(Arc::new(net));
            page.v20 = true;
            page.period = period;
            page.subject = Some(subj.clone());
            let mut existing = SubjectRead::loading(subj.clone(), period);
            existing.loading = false;
            existing.loading_more_plays = true;
            existing.albums_total = 4;
            page.subject_read = Some(existing);
            page.load_subject(subj.clone(), period, cx);
        });
        // Immediately after starting the background refresh, the existing
        // subject stays visible and any cancelled play-more spinner clears.
        page.read_with(cx, |page, _| {
            let read = page.subject_read.as_ref();
            assert!(read.is_some_and(|r| {
                !r.loading && !r.failed && !r.loading_more_plays && r.albums_total == 4
            }));
        });
        // Once the refresh lands, the new span replaces the old one cleanly.
        until(cx, "subject refresh settled", |cx| {
            page.read_with(cx, |page, _| {
                page.subject_read
                    .as_ref()
                    .and_then(|r| r.span.as_ref())
                    .is_some_and(|s| s.plays == 12)
            })
        });
    }

    #[gpui::test]
    fn live_reload_keeps_directory_and_context_without_blanking(cx: &mut gpui::TestAppContext) {
        use crate::places::tests::{Answers, hub, until};

        cx.executor().allow_parking();
        let make_artist = |i: usize| {
            serde_json::json!({
                "key": format!("artist-{i}"),
                "name": format!("Artist {i}"),
                "plays": 100,
                "days": 10,
                "years": 1
            })
        };
        let page1: Vec<_> = (0..1000).map(make_artist).collect();
        let page2: Vec<_> = (1000..1200).map(make_artist).collect();
        let answers = Answers::default();
        if let Ok(mut a) = answers.lock() {
            a.push_back((
                "history.artists".to_owned(),
                Ok(serde_json::json!({
                    "artists": page1,
                    "total": 1201,
                    "libraryRevision": 2
                })),
            ));
            a.push_back((
                "history.artists".to_owned(),
                Ok(serde_json::json!({
                    "artists": page2,
                    "total": 1201,
                    "libraryRevision": 2
                })),
            ));
        }
        let (net, _asked) = hub(Vec::new(), answers);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));

        // Directory with 1,200 loaded rows refreshes all pages into one buffer
        // without blanking or shrinking the list mid-reload.
        page.update(cx, |page, cx| {
            page.net = Some(Arc::new(net));
            page.v20 = true;
            page.screen = HistoryScreen::Directory {
                kind: DirectoryKind::Artists,
                query: String::new(),
                order: HeardOrder::Plays,
            };
            let existing: Vec<ritornel_contract::HeardArtist> = (0..1200)
                .filter_map(|i| serde_json::from_value(make_artist(i)).ok())
                .collect();
            assert_eq!(existing.len(), 1200);
            let mut dir = DirectoryRead::loading(DirectoryKind::Artists);
            dir.loading = false;
            dir.total = 1200;
            dir.items = directory::DirectoryItems::Artists(existing);
            page.dir_read = Some(dir);
            page.load_active_screen(cx);
        });
        page.read_with(cx, |page, _| {
            let dir = page.dir_read.as_ref();
            assert!(dir.is_some_and(|r| !r.loading && !r.failed && r.items.len() == 1200));
        });
        until(cx, "directory multi-page live refresh settled", |cx| {
            page.read_with(cx, |page, _| {
                page.dir_read
                    .as_ref()
                    .is_some_and(|r| r.total == 1201 && r.items.len() == 1200)
            })
        });

        // Context: live reload keeps an already-loaded healthy context on screen.
        page.update(cx, |page, cx| {
            let pid = PlayId::from(Id::from_bytes([99; 16]));
            page.screen = HistoryScreen::PlayContext { play_id: pid };
            let mut ctx_read = ContextRead::loading(pid);
            ctx_read.loading = false;
            ctx_read.needs_center = false;
            page.context_read = Some(ctx_read);
            page.load_active_screen(cx);
        });
        page.read_with(cx, |page, _| {
            let ctx_read = page.context_read.as_ref();
            assert!(ctx_read.is_some_and(|r| !r.loading && !r.failed && !r.needs_center));
        });
    }
}
