//! History: listening across time ("History tab and Lean back" in
//! docs/internals/desktop.md).
//!
//! The lifetime river runs across all listening years in one warm Oklab ramp.
//! As the page scrolls, the header compacts and the river folds into a strip;
//! moving the pointer lights a year; picking a year opens that year to its
//! twelve months as one continuous picture.

pub(crate) mod flow;
mod jump;
mod river;
mod views;

use std::cell::Cell;
use std::collections::HashMap;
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
    HistoryStreamCall,
};
use ritornel_contract::{
    AlbumGetParams, AlbumRef, AlbumTile, ArtistGetParams, ArtistId, Event, HeardAlbum, HeardArtist,
    HeardListParams, HeardOrder, HistoryArtistParams, Id, LibraryChange, NoParams, OnThisDayParams,
    Phrase, ReleaseGroupId, YearPlays,
};
use ritornel_ui::{InteractiveExt as _, ScrollState, ScrollView};

use self::flow::{CalendarStream, Feel, RIVER_HUE, Spring, Stage, Waters, lerp, ramp};
use self::jump::{JumpState, hover_readout, year_jump_popover};
use self::river::{MONTHS_OPEN, MONTHS_STRIP, RiverHover, axis_height, river};
use crate::covers::ImageCache;
use crate::icons::icon;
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

/// Unfolded river height scaled to the available viewport so body rows show at minimum height.
fn river_open_for(viewport: f32) -> f32 {
    (viewport * 0.26).clamp(136., 204.)
}

/// One navigable visit inside History, kept on Shell's Back/Forward stack.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct HistoryVisit {
    /// Opened calendar year, or `None` for the lifetime overview.
    pub year: Option<i32>,
    /// Saved vertical scroll position for Back/Forward restoration.
    pub top: f32,
}

/// Outward navigation emitted by [`HistoryPage`] to [`crate::shell::Shell`].
#[derive(Clone, Debug)]
pub(crate) enum HistoryEvent {
    /// Opened a year or returned to Lifetime (`None`), carrying the outgoing scroll offset.
    Visit { year: Option<i32>, prev_top: f32 },
    /// Synchronizes the current Shell visit when a reload invalidates the open year.
    SyncYear(Option<i32>),
    /// Opened an owned artist's page.
    OpenArtist(Id, SharedString),
    /// Opened an owned album's page.
    OpenAlbum(AlbumTile),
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

/// Active frame state passed to header, hover-readout, and year-jump builders.
#[derive(Clone, Copy)]
pub(super) struct ViewFrame {
    pub width: f32,
    pub viewport: f32,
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
    pub(super) read: Option<Read>,
    problem: Option<Problem>,
    unheld: bool,
    revision: u64,
    enrich_epoch: u64,
    freshness: crate::stage::Freshness,
    reading: Option<Task<()>>,
    enriching: Option<Task<()>>,
    quiet: Option<Task<()>>,
    selected_year: Option<i32>,
    column: Spring,
    lit: Spring,
    open: Spring,
    pub(super) hover: Option<RiverHover>,
    pub(super) row_hover_month: Option<usize>,
    jump_open: bool,
    jump_query: String,
    jump_scroll: gpui::ScrollHandle,
    jump_scroll_target: Option<(i32, u8)>,
    scroll_unfold: Option<Spring>,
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
                    page.enriching = None;
                    page.quiet = None;
                    if let Some(read) = &mut page.read {
                        read.extras = Extras::default();
                    }
                    page.thumbs.reset_session();
                    if page.freshness.heard(false).is_some() {
                        page.load(cx);
                    }
                }
                LinkEvent::Restated(net) => {
                    page.net = Some(Arc::clone(net));
                    page.revision = 0;
                    page.enriching = None;
                    page.quiet = None;
                    page.thumbs.reset_retries();
                    if page.freshness.heard(false).is_some() {
                        page.load(cx);
                    }
                }
                LinkEvent::Away => {
                    page.net = None;
                    page.reading = None;
                    page.enriching = None;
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
        let mut freshness = crate::stage::Freshness::default();
        freshness.shown(false);
        let _ = freshness.heard(false);
        Self {
            net: link.read(cx).net(),
            read: None,
            problem: None,
            unheld: false,
            revision: 0,
            enrich_epoch: 0,
            freshness,
            reading: None,
            enriching: None,
            quiet: None,
            selected_year: None,
            column: Spring::settled(0.),
            lit: Spring::settled(0.),
            open: Spring::settled(0.),
            hover: None,
            row_hover_month: None,
            jump_open: false,
            jump_query: String::new(),
            jump_scroll: gpui::ScrollHandle::new(),
            jump_scroll_target: None,
            scroll_unfold: None,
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
            self.jump_open = false;
            self.jump_query.clear();
            self.hover = None;
            self.row_hover_month = None;
        }
        if self.freshness.shown(seen).is_some() {
            self.load(cx);
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.read.is_some() || self.problem.is_some() || self.unheld || self.net.is_none()
    }

    /// Whether the quick year-jump popover is currently open.
    pub(crate) fn jump_open(&self) -> bool {
        self.jump_open
    }

    /// Restores a visit (from Back/Forward or tab click), animating the river smoothly.
    pub(crate) fn restore(&mut self, visit: HistoryVisit, cx: &mut Context<Self>) {
        self.jump_open = false;
        self.jump_query.clear();
        self.hover = None;
        self.scroll_unfold = None;
        self.row_hover_month = None;
        self.apply_year(visit.year);
        if self.selected_year != visit.year {
            cx.emit(HistoryEvent::SyncYear(self.selected_year));
        }
        let top = visit.top.max(0.);
        if top <= 0. {
            self.pending_top = None;
            self.scroll.update(cx, |s, _| s.shift(-s.top()));
        } else {
            self.pending_top = Some((top, 2));
        }
        cx.notify();
    }

    /// Handles keyboard input on History (quick year jump digits, Escape, scroll keys).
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
                self.jump_scroll_target = self.matched_jump_year().map(|y| (y, 2));
                cx.notify();
                return true;
            }
            if keys.key == "enter" {
                if let Some(year) = self.matched_jump_year() {
                    self.choose_year(Some(year), cx);
                }
                return true;
            }
            if !mods.alt
                && let Some(ch) = keys.key_char.as_deref()
                && ch.len() == 1
                && ch.bytes().all(|b| b.is_ascii_digit())
            {
                if self.jump_query.len() < 4 {
                    self.jump_query.push_str(ch);
                } else {
                    self.jump_query.clear();
                    self.jump_query.push_str(ch);
                }
                let matched = self.matched_jump_year();
                if self.jump_query.len() == 4
                    && let Some(year) = matched
                {
                    self.choose_year(Some(year), cx);
                    return true;
                }
                self.jump_scroll_target = matched.map(|y| (y, 2));
                cx.notify();
                return true;
            }
            return false;
        }
        self.scroll.update(cx, |s, cx| s.scroll_key(keys, cx))
    }

    fn toggle_jump(&mut self, cx: &mut Context<Self>) {
        self.jump_open = !self.jump_open;
        self.jump_query.clear();
        self.jump_scroll_target = if self.jump_open {
            self.selected_year.map(|y| (y, 2))
        } else {
            None
        };
        cx.notify();
    }

    /// Closes the quick year-jump popover if open.
    pub(crate) fn close_jump(&mut self, cx: &mut Context<Self>) -> bool {
        if self.jump_open {
            self.jump_open = false;
            self.jump_query.clear();
            cx.notify();
            return true;
        }
        false
    }

    fn matched_jump_year(&self) -> Option<i32> {
        let cal = self.calendar()?;
        match_year_query(cal.first_year, cal.last_year, &self.jump_query)
    }

    fn calendar(&self) -> Option<&Arc<CalendarStream>> {
        self.read.as_ref()?.calendar.as_ref()
    }

    fn apply_year(&mut self, year: Option<i32>) {
        let now = Instant::now();
        let still = crate::platform::reduce_motion();
        let valid = year.filter(|&y| {
            self.calendar()
                .is_none_or(|cal| cal.year_index(y).is_some())
        });
        self.selected_year = valid;
        if let Some(y) = valid {
            if let Some(idx) = self.calendar().and_then(|cal| cal.year_index(y)) {
                if self.open.value() <= 0.05 {
                    self.column.snap(idx as f32);
                } else {
                    self.column.aim(idx as f32, still, now);
                }
            }
            self.lit.aim(1., still, now);
            self.open.aim(1., still, now);
        } else {
            self.open.aim(0., still, now);
            if let Some(hover) = self.hover {
                self.column.aim(hover.year_idx as f32, still, now);
                self.lit.aim(1., still, now);
            } else {
                self.lit.aim(0., still, now);
            }
        }
    }

    pub(super) fn choose_year(&mut self, year: Option<i32>, cx: &mut Context<Self>) {
        self.jump_open = false;
        self.jump_query.clear();
        self.hover = None;
        self.row_hover_month = None;
        if self.selected_year == year {
            cx.notify();
            return;
        }
        let prev_top = self.scroll.read(cx).top();
        self.apply_year(year);
        self.pending_top = None;
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        if prev_top > 1. && !crate::platform::reduce_motion() {
            let mut unfold = Spring::settled(prev_top.min(240.));
            unfold.aim(0., false, Instant::now());
            self.scroll_unfold = Some(unfold);
        } else {
            self.scroll_unfold = None;
        }
        cx.emit(HistoryEvent::Visit {
            year: self.selected_year,
            prev_top,
        });
        cx.notify();
    }

    fn pick_column(&mut self, col: usize, cx: &mut Context<Self>) {
        let Some(year) = self.calendar().and_then(|cal| cal.year_at(col)) else {
            return;
        };
        if self.selected_year == Some(year) {
            self.choose_year(None, cx);
        } else {
            self.choose_year(Some(year), cx);
        }
    }

    fn set_hover(&mut self, hover: Option<RiverHover>, cx: &mut Context<Self>) {
        if self.hover == hover {
            return;
        }
        self.hover = hover;
        let now = Instant::now();
        let still = crate::platform::reduce_motion();
        if self.selected_year.is_none() {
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
                        let prev_selected = page.selected_year;
                        let selected = prev_selected.filter(|&y| {
                            calendar
                                .as_ref()
                                .is_some_and(|cal| cal.year_index(y).is_some())
                        });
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
                        page.apply_year(selected);
                        if selected != prev_selected {
                            cx.emit(HistoryEvent::SyncYear(selected));
                        }
                        page.enrich(cx);
                    }
                    Ok((Err(error), _, _, _)) if no_library(&error) => {
                        page.read = None;
                        page.problem = None;
                        page.unheld = true;
                        page.enriching = None;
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
        self.pick_column(col, cx);
    }

    /// Dev-tools helper for scripted visual inspection of stage-1 transitions.
    #[cfg(feature = "dev-tools")]
    pub(crate) fn scripted(&mut self, cmd: &str, cx: &mut Context<Self>) {
        let trimmed = cmd.trim();
        if trimmed.eq_ignore_ascii_case("life") || trimmed.eq_ignore_ascii_case("all") {
            self.choose_year(None, cx);
        } else if trimmed.eq_ignore_ascii_case("jump") {
            self.toggle_jump(cx);
        } else if trimmed.eq_ignore_ascii_case("leave") {
            self.set_hover(None, cx);
        } else if let Ok(year) = trimmed.parse::<i32>() {
            self.choose_year(Some(year), cx);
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

        let jump_button = self.selected_year.is_none().then(|| {
            div()
                .id("history-year-jump")
                .debug_selector(|| "history-year-jump".into())
                .flex_none()
                .h(px(theme::control::POP_UP))
                .px(px(theme::space::LG))
                .rounded(px(theme::radius::MD))
                .bg(if self.jump_open {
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
                .keyboard_disclosure("Jump to year", self.jump_open, theme::focus_ring())
                .on_click(cx.listener(|page, _, _, cx| page.toggle_jump(cx)))
                .child(icon("calendar", 14., waters.lit))
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(theme::ink())
                        .whitespace_nowrap()
                        .child("Jump to year"),
                )
                .child(icon("chevron", 12., theme::dim()))
        });

        let title_text = match self.selected_year {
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

        let (primary_stat, secondary_stat) = match self.selected_year {
            Some(year) => {
                let plays = cal.year_plays(year);
                let active_months =
                    (0..12).filter(|&m| cal.month_plays(year, m) > 0).count() as u64;
                let new_plays = cal.new_discovery_plays(year);
                let mut rest = plural(active_months, "month");
                if plays > 0 && new_plays > 0 && year != cal.first_year {
                    let pct = ((new_plays as f32 / plays as f32) * 100.).round() as u64;
                    rest.push_str(&format!(" · {pct}% first heard in {year}"));
                }
                (plural(plays, "play"), rest)
            }
            None => (plural(cal.total_plays, "play"), cal.span_label.clone()),
        };

        let back_link = self.selected_year.map(|_| {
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
                .on_click(cx.listener(|page, _, _, cx| page.choose_year(None, cx)))
                .child(icon("back", 12., waters.lit))
                .child(
                    div()
                        .text_size(px(theme::text::CONTROL))
                        .font_weight(theme::text::WEIGHT_MEDIUM)
                        .text_color(waters.lit)
                        .child("Lifetime"),
                )
        });

        let title_node: AnyElement = if self.selected_year.is_some() {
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
                .keyboard_disclosure("Jump to year", self.jump_open, theme::focus_ring())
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
        let (back_shift, lift) = if self.selected_year.is_some() {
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
            .open(view.open, self.selected_year)
            .hover_state(self.hover.map(|h| h.year_idx), active_hover_month)
            .report_bounds(Rc::clone(&self.river_bounds))
            .on_pick(cx.listener(|page, col: &usize, _, cx| {
                page.pick_column(*col, cx);
            }))
            .on_hover(cx.listener(|page, hover: &Option<RiverHover>, _, cx| {
                page.set_hover(*hover, cx);
            }));

        let readout = (!self.jump_open)
            .then_some(self.hover)
            .flatten()
            .and_then(|h| hover_readout(cal, h, self.selected_year, waters, view));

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
            let pose = Pose::at(fold_top, open_val, river_open_for(viewport));
            let view = ViewFrame {
                width,
                viewport,
                gutter,
                column: col_val,
                lit: lit_val,
                open: open_val,
                pose,
            };
            let active_hover_month = self.row_hover_month.or_else(|| {
                let hovered = self.hover?;
                let sel_idx = self.selected_year.and_then(|y| cal.year_index(y))?;
                (hovered.year_idx == sel_idx)
                    .then_some(hovered.month)
                    .flatten()
            });
            let header = self.render_header(&cal, &waters, view, active_hover_month, cx);
            let body = match self.selected_year {
                Some(year) => {
                    views::render_year(active_hover_month, &cal, year, &waters, content, gutter, cx)
                }
                None => views::render_lifetime(self, &cal, &waters, content, gutter, window, cx),
            };
            if let Some(net) = self.net.clone() {
                self.thumbs
                    .fetch_protected(&net, THUMB_PX, cx, |page| &mut page.thumbs);
            }
            let matched = self.matched_jump_year();
            let scroll_target = self.jump_scroll_target.take().map(|(target, tries)| {
                if tries > 1 {
                    self.jump_scroll_target = Some((target, tries - 1));
                    animating = true;
                }
                target
            });
            let popover = self.jump_open.then(|| {
                year_jump_popover(
                    &cal,
                    JumpState {
                        selected_year: self.selected_year,
                        query: &self.jump_query,
                        matched,
                        scroll: &self.jump_scroll,
                        scroll_target,
                    },
                    &waters,
                    view,
                    cx,
                )
            });
            let overlay = div()
                .relative()
                .w(px(width))
                .h_full()
                .child(header)
                .children(popover);

            if animating {
                window.request_animation_frame();
            }
            let spacer_h = (pose.open_total - (unfold_top - frame.top).max(0.).min(pose.travel))
                .max(pose.total());
            return ScrollView::new(
                "history",
                self.scroll.clone(),
                width,
                theme::scrollbar(),
                div()
                    .w(px(width))
                    .flex()
                    .flex_col()
                    .child(div().h(px(spacer_h)).flex_none())
                    .child(body)
                    .child(div().h(px(56.)).flex_none()),
            )
            .wheel_reader(crate::elastic::wheel)
            .aria_label("History")
            .top_inset(pose.total())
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

fn match_year_query(first_year: i32, last_year: i32, query: &str) -> Option<i32> {
    if query.is_empty() {
        return None;
    }
    if let Ok(exact) = query.parse::<i32>()
        && (first_year..=last_year).contains(&exact)
    {
        return Some(exact);
    }
    (first_year..=last_year)
        .rev()
        .find(|y| y.to_string().starts_with(query))
        .or_else(|| {
            (query.len() == 2)
                .then(|| {
                    (first_year..=last_year)
                        .rev()
                        .find(|y| y.to_string().ends_with(query))
                })
                .flatten()
        })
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
        assert_eq!(match_year_query(2007, 2026, ""), None);
        assert_eq!(match_year_query(2007, 2026, "2017"), Some(2017));
        assert_eq!(match_year_query(2007, 2026, "201"), Some(2019));
        assert_eq!(match_year_query(2007, 2026, "17"), Some(2017));
        assert_eq!(match_year_query(2007, 2026, "08"), Some(2008));
        assert_eq!(match_year_query(2007, 2026, "1999"), None);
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
            assert_eq!(page.selected_year, Some(2017));
            assert!(!page.jump_open);
        });

        // Restoring an unreachable scroll offset settles within two frames and clears pending_top.
        page.update(cx, |page, cx| {
            page.restore(
                HistoryVisit {
                    year: None,
                    top: 900.,
                },
                cx,
            );
        });
        for _ in 0..3 {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }
        page.read_with(cx, |page, _| {
            assert_eq!(page.selected_year, None);
            assert!(
                page.pending_top.is_none(),
                "unreachable scroll offset must clamp and stop requesting frames"
            );
        });
    }
}
