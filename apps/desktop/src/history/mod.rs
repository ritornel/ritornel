//! History: listening across time ("History tab and Lean back" in
//! docs/internals/desktop.md).
//!
//! Uses the shared Library header (`library_header.rs`) with History's title,
//! facts and time chip row. Under it sits the all-music river in shades of the
//! app's accent (oldest darkest), followed by the music lists (Artists, Albums,
//! Songs) and the time list one step finer (Years at all time, Months in a year).

mod feed;
mod finder;
pub(crate) mod flow;
mod latest;
mod river;
mod views;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext, Bounds, Context, Entity, EventEmitter, FocusHandle, InteractiveElement,
    IntoElement, Keystroke, ParentElement, Pixels, Render, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, div, px,
};
use ritornel_contract::methods::{
    HistoryAlbums, HistoryArtists, HistorySessionCall, HistorySessionsCall, HistorySongs,
    HistorySpanCall,
};
use ritornel_contract::{
    DominantColor, Event, HeardAlbum, HeardArtist, HeardListParams, HeardOrder, HeardSong,
    HistoryScope, HistorySessionPage, HistorySessions, HistorySessionsParams, HistorySpan,
    HistorySpanParams, HistorySubject, ImageId, LibraryChange, PlayCursor, PlayId, ServerRole,
    SpanGranularity, SpanLayers, SpanSeries, SubjectSummary,
};
use ritornel_ui::{ScrollState, ScrollView};

use self::feed::{
    ApplyOutcome, DayFeed, FEED_PAGE_SESSIONS, FeedDir, FeedItem, FeedSession, FeedTarget,
    GapTarget, PREFETCH_MARGIN, RefreshQuery,
};
pub(crate) use self::feed::{FeedAnchor, FeedAnchorKey};
use self::finder::MusicFinder;
pub(crate) use self::flow::{CalendarDate, Month};
use self::flow::{CalendarStream, Feel, RiverPalette, Spring, year_active_dates};
use self::river::{RiverCache, RiverHover, river, river_cache};
use self::views::{
    DayBucketFacts, DayFeedLayout, MonthStripCtx, NARROW_CHIPS, PINNED_STRIP_HEIGHT, TERMS_TWO_ROWS,
};
use crate::covers::ImageCache;
use crate::library_header::{COLLAPSE, Header, STRIP, TERMS, header_height};
use crate::link::{Link, LinkEvent};
use crate::net::{Net, no_library, not_found};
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
/// Maximum `history.session` pages followed automatically when seeking a landing
/// target (play past the 200-play unscoped cap, or overnight day in trailing gap).
const MAX_SEEK_PAGES: usize = 6;
/// Sessions requested for the All-time Latest plays rail.
const LATEST_SESSIONS: u32 = 8;
/// Maximum subjects cached for the All-time Latest plays rail.
const MAX_LATEST_CACHE: usize = 24;

/// Kind of music currently chosen on History.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WhatKind {
    All,
    Artist,
    Album,
    Song,
}

impl WhatKind {
    pub(super) fn list_kinds(self) -> &'static [ListKind] {
        match self {
            Self::All => &[ListKind::Artists, ListKind::Albums, ListKind::Songs],
            Self::Artist => &[ListKind::Albums, ListKind::Songs],
            Self::Album => &[ListKind::Songs],
            Self::Song => &[],
        }
    }
}

/// Clickable parent breadcrumb inside the History music chip (artist or album).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SubjectCrumb {
    pub subject: HistorySubject,
    pub name: String,
    pub image_id: Option<ImageId>,
    pub dominant_color: Option<DominantColor>,
    /// Parent artist crumb when this crumb is a single-artist album.
    pub artist: Option<Box<SubjectCrumb>>,
}

impl SubjectCrumb {
    fn named(subject: HistorySubject, name: &str) -> Self {
        Self {
            subject,
            name: name.to_owned(),
            image_id: None,
            dominant_color: None,
            artist: None,
        }
    }

    fn artist_of(subject: Option<&HistorySubject>, name: &str) -> Option<Self> {
        Some(Self::named(subject?.clone(), name))
    }

    fn from_chosen(chosen: &ChosenMusic) -> Self {
        Self {
            subject: chosen.subject.clone(),
            name: chosen.name.clone(),
            image_id: chosen.image_id,
            dominant_color: chosen.dominant_color,
            artist: chosen.artist.clone().map(Box::new),
        }
    }

    fn from_song_album(
        album: &ritornel_contract::SongAlbum,
        song_artist: Option<&SubjectCrumb>,
    ) -> Self {
        let artist = album.artist_subject.as_ref().map(|sub| {
            let crumb = song_artist
                .filter(|a| &a.subject == sub)
                .cloned()
                .unwrap_or_else(|| {
                    SubjectCrumb::named(sub.clone(), album.artist_name.as_deref().unwrap_or(""))
                });
            Box::new(crumb)
        });
        Self {
            subject: album.subject.clone(),
            name: album.name.clone(),
            image_id: album.image_id,
            dominant_color: album.dominant_color,
            artist,
        }
    }
}

/// One chosen artist, album, or song on History.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChosenMusic {
    /// Canonical wire reference passed verbatim as `scope.subject`.
    pub subject: HistorySubject,
    pub name: String,
    pub image_id: Option<ImageId>,
    pub dominant_color: Option<DominantColor>,
    /// Parent artist for an album or song, when clickable.
    pub artist: Option<SubjectCrumb>,
    /// Parent album for a song, when known.
    pub album: Option<SubjectCrumb>,
}

impl ChosenMusic {
    pub(super) fn new(
        subject: HistorySubject,
        name: String,
        image_id: Option<ImageId>,
        dominant_color: Option<DominantColor>,
    ) -> Self {
        Self {
            subject,
            name,
            image_id,
            dominant_color,
            artist: None,
            album: None,
        }
    }

    pub(super) fn kind(&self) -> WhatKind {
        match self.subject {
            HistorySubject::Artist { .. } => WhatKind::Artist,
            HistorySubject::Album { .. } => WhatKind::Album,
            HistorySubject::Song { .. } => WhatKind::Song,
        }
    }

    pub(super) fn from_artist(artist: &HeardArtist) -> Option<Self> {
        Some(Self::new(
            artist.subject.clone()?,
            artist.name.clone(),
            artist.image_id,
            artist.dominant_color,
        ))
    }

    pub(super) fn from_album(album: &HeardAlbum) -> Option<Self> {
        let mut chosen = Self::new(
            album.subject.clone()?,
            album.name.clone(),
            album.image_id,
            album.dominant_color,
        );
        chosen.artist = SubjectCrumb::artist_of(album.artist_subject.as_ref(), &album.artist_name);
        Some(chosen)
    }

    pub(super) fn from_song(song: &HeardSong, current_album: Option<&Self>) -> Self {
        let mut chosen = Self::new(
            song.subject.clone(),
            song.title.clone(),
            song.image_id,
            song.dominant_color,
        );
        chosen.artist = SubjectCrumb::artist_of(song.artist_subject.as_ref(), &song.artist_name);
        chosen.album = current_album.map(SubjectCrumb::from_chosen).or_else(|| {
            song.albums
                .first()
                .map(|a| SubjectCrumb::from_song_album(a, chosen.artist.as_ref()))
        });
        chosen
    }

    pub(super) fn from_series(series: &SpanSeries) -> Option<Self> {
        Some(Self::new(
            series.subject.clone()?,
            series.name.clone(),
            series.image_id,
            series.dominant_color,
        ))
    }

    /// Updates name, artwork, colour, and parent crumbs from `HistorySpan.about`
    /// while preserving an explicit album crumb already navigated from.
    pub(super) fn with_about(&self, about: &SubjectSummary) -> Self {
        let artist = about
            .artist_subject
            .as_ref()
            .zip(about.artist_name.as_deref())
            .map(|(sub, name)| match &self.artist {
                Some(prev) if prev.subject == *sub => SubjectCrumb {
                    name: name.to_owned(),
                    ..prev.clone()
                },
                _ => SubjectCrumb::named(sub.clone(), name),
            });
        let about_album = about
            .album_subject
            .as_ref()
            .zip(about.album_name.as_deref());
        let album = match (&self.album, about_album) {
            (Some(prev), Some((sub, name))) if prev.subject == *sub => Some(SubjectCrumb {
                name: name.to_owned(),
                ..prev.clone()
            }),
            (Some(prev), _) => Some(prev.clone()),
            (None, Some((sub, name))) => Some(SubjectCrumb::named(sub.clone(), name)),
            (None, None) => None,
        };
        let image_id = about.image_id.or(self.image_id);
        let same_or_fallback_image = about.image_id.is_none() || about.image_id == self.image_id;
        let dominant_color = if same_or_fallback_image {
            about.dominant_color.or(self.dominant_color)
        } else {
            about.dominant_color
        };
        Self {
            subject: self.subject.clone(),
            name: if about.name.is_empty() {
                self.name.clone()
            } else {
                about.name.clone()
            },
            image_id,
            dominant_color,
            artist,
            album,
        }
    }
}

/// What music a History page is narrowed to: all music, or one artist, album, or song.
/// Equality compares the canonical [`HistorySubject`] so navigation and caching match
/// regardless of how the subject was reached (list row, breadcrumb, legend, or search).
#[derive(Clone, Debug, Default)]
pub(crate) enum HistoryWhat {
    #[default]
    All,
    Subject(Arc<ChosenMusic>),
}

impl HistoryWhat {
    pub(super) fn kind(&self) -> WhatKind {
        match self {
            Self::All => WhatKind::All,
            Self::Subject(chosen) => chosen.kind(),
        }
    }

    pub(super) fn subject(&self) -> Option<&HistorySubject> {
        match self {
            Self::All => None,
            Self::Subject(chosen) => Some(&chosen.subject),
        }
    }

    pub(super) fn chosen(&self) -> Option<&Arc<ChosenMusic>> {
        match self {
            Self::All => None,
            Self::Subject(chosen) => Some(chosen),
        }
    }
}

impl PartialEq for HistoryWhat {
    fn eq(&self, other: &Self) -> bool {
        self.subject() == other.subject()
    }
}

impl Eq for HistoryWhat {}

/// Which time period a History page is narrowed to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum HistoryWhen {
    #[default]
    AllTime,
    Year(i32),
    Month(i32, Month),
    Day(CalendarDate),
}

impl HistoryWhen {
    #[cfg(any(feature = "dev-tools", test))]
    pub(crate) fn month(year: i32, month: u32) -> Option<Self> {
        Month::new(month).map(|m| Self::Month(year, m))
    }

    #[cfg(test)]
    pub(crate) fn day(year: i32, month: u32, day: u32) -> Option<Self> {
        Month::new(month)
            .and_then(|m| CalendarDate::new(year, m, day))
            .map(Self::Day)
    }

    /// Parses a scripted time token (`YYYY`, `YYYY-MM`, or `YYYY-MM-DD`),
    /// refusing out-of-range months or days.
    #[cfg(any(feature = "dev-tools", test))]
    pub(crate) fn parse_scripted(token: &str) -> Option<Self> {
        let mut parts = token.split('-');
        let first = parts.next()?;
        match (parts.next(), parts.next(), parts.next()) {
            (None, None, None) => first.parse::<i32>().ok().map(Self::Year),
            (Some(m), None, None) => {
                let year = first.parse::<i32>().ok()?;
                let month = m.parse::<u32>().ok()?;
                Self::month(year, month)
            }
            (Some(_), Some(_), None) => CalendarDate::parse_ymd(token).map(Self::Day),
            _ => None,
        }
    }

    pub(crate) fn year(self) -> Option<i32> {
        match self {
            Self::AllTime => None,
            Self::Year(y) | Self::Month(y, _) | Self::Day(CalendarDate { year: y, .. }) => Some(y),
        }
    }

    /// Next wider time level (`Day -> Month -> Year -> AllTime`), or `None` at `AllTime`.
    pub(crate) fn wider(self) -> Option<Self> {
        match self {
            Self::AllTime => None,
            Self::Year(_) => Some(Self::AllTime),
            Self::Month(year, _) => Some(Self::Year(year)),
            Self::Day(date) => Some(Self::Month(date.year, date.month)),
        }
    }

    /// Bucket granularity requested from `history.span` for this time level.
    pub(crate) fn span_granularity(self) -> SpanGranularity {
        match self {
            Self::AllTime => SpanGranularity::Year,
            Self::Year(_) | Self::Day(_) => SpanGranularity::Day,
            Self::Month(_, _) => SpanGranularity::DayHour,
        }
    }

    /// Wire scope combining an optional subject with this time period's date bounds.
    /// Returns `None` when viewing all music across all time.
    pub(crate) fn scope(self, subject: Option<&HistorySubject>) -> Option<HistoryScope> {
        let mut scope = match self {
            Self::AllTime => HistoryScope::default(),
            Self::Year(year) => flow::year_scope(year),
            Self::Month(year, month) => flow::month_scope(year, month),
            Self::Day(date) => flow::day_scope(date, None),
        };
        scope.subject = subject.cloned();
        (!scope.is_empty()).then_some(scope)
    }

    /// Prepositional phrase for empty-state messages (`in 2024`,
    /// `in March 2024`, `on March 4, 2024`).
    pub(crate) fn in_period(self) -> Option<String> {
        match self {
            Self::AllTime => None,
            Self::Year(year) => Some(format!("in {year}")),
            Self::Month(year, month) => Some(format!("in {} {year}", month.full_name())),
            Self::Day(date) => Some(format!(
                "on {} {}, {}",
                date.month.full_name(),
                date.day(),
                date.year
            )),
        }
    }

    /// Short navigation trace label for Shell history logs.
    pub(crate) fn trace_label(self) -> String {
        match self {
            Self::AllTime => "History".to_owned(),
            Self::Year(year) => format!("History ({year})"),
            Self::Month(year, month) => format!("History ({year:04}-{:02})", month.number()),
            Self::Day(date) => format!("History ({})", date.format_ymd()),
        }
    }

    /// Section heading and lowercase error noun for the finer time list below this level.
    pub(crate) fn finer_unit(self) -> FinerUnit {
        match self {
            Self::AllTime => FinerUnit {
                heading: "Years",
                noun: "years",
            },
            Self::Year(_) => FinerUnit {
                heading: "Months",
                noun: "months",
            },
            Self::Month(_, _) => FinerUnit {
                heading: "Days",
                noun: "days",
            },
            Self::Day(_) => FinerUnit {
                heading: "Plays",
                noun: "plays",
            },
        }
    }
}

/// Section heading and lowercase error noun for the finer time list below a level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FinerUnit {
    pub heading: &'static str,
    pub noun: &'static str,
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
    /// Exact semantic play/session/day anchor when saved at the Day level.
    pub feed_anchor: Option<FeedAnchor>,
}

impl HistoryVisit {
    pub(crate) fn same_position(&self, other: &Self) -> bool {
        self.what == other.what
            && self.when == other.when
            && self.expanded == other.expanded
            && (self.top - other.top).abs() <= 0.5
            && self.feed_anchor == other.feed_anchor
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
    /// Non-blocking status message shown over the player bar.
    Notice(&'static str),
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

/// Cached calendar-aligned river built from a subject's lifetime monthly span.
struct SubjectCalendar {
    subject: HistorySubject,
    all_bounds: Option<(i32, i32)>,
    span: Arc<HistorySpan>,
    calendar: Arc<CalendarStream>,
}

/// Failure state for a view's span read: either a retryable error or a library
/// subject ID that no longer exists (removed or merged).
#[derive(Clone, Debug)]
pub(super) enum SpanError {
    Problem(Problem),
    NotFound,
}

impl SpanError {
    fn problem(&self) -> Option<&Problem> {
        match self {
            Self::Problem(p) => Some(p),
            Self::NotFound => None,
        }
    }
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
    pub span: Slot<HistorySpan, SpanError>,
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

    fn list_ready(&self, kind: ListKind) -> bool {
        match kind {
            ListKind::Artists => self.artists.is_ready(),
            ListKind::Albums => self.albums.is_ready(),
            ListKind::Songs => self.songs.is_ready(),
        }
    }

    fn is_complete(&self) -> bool {
        self.span.is_ready()
            && self
                .what
                .kind()
                .list_kinds()
                .iter()
                .all(|&kind| self.list_ready(kind))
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
pub(super) enum ProblemSource {
    Stream,
    SubjectStream,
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

enum RpcFailure {
    NoLibrary,
    NotFound,
    Other(String),
}

fn flatten_rpc<T>(
    answer: Result<Result<T, ritornel_client::Error>, tokio::task::JoinError>,
) -> Result<T, RpcFailure> {
    match answer {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) if no_library(&error) => Err(RpcFailure::NoLibrary),
        Ok(Err(error)) if not_found(&error) => Err(RpcFailure::NotFound),
        Ok(Err(error)) => Err(RpcFailure::Other(error.to_string())),
        Err(error) => Err(RpcFailure::Other(error.to_string())),
    }
}

/// Loading, cancellation, and error state for one keyed async read (river stream,
/// subject lifetime span, parent-year daily span, or a day-feed edge cursor).
pub(super) struct RiverFeed<K = ()> {
    epoch: u64,
    reading: Option<(K, Task<()>)>,
    problem: Option<(K, Problem)>,
}

impl<K> Default for RiverFeed<K> {
    fn default() -> Self {
        Self {
            epoch: 0,
            reading: None,
            problem: None,
        }
    }
}

impl<K: PartialEq> RiverFeed<K> {
    pub(super) fn is_reading(&self) -> bool {
        self.reading.is_some()
    }

    pub(super) fn is_reading_key(&self, key: &K) -> bool {
        self.reading.as_ref().is_some_and(|(k, _)| k == key)
    }

    pub(super) fn has_problem(&self) -> bool {
        self.problem.is_some()
    }

    pub(super) fn problem_for(&self, key: &K) -> Option<&Problem> {
        self.problem
            .as_ref()
            .filter(|(k, _)| k == key)
            .map(|(_, p)| p)
    }

    pub(super) fn cancel(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.reading = None;
        if let Some((_, problem)) = &mut self.problem {
            problem.retrying = false;
        }
    }

    pub(super) fn reset(&mut self) {
        self.cancel();
        self.problem = None;
    }

    pub(super) fn begin(&mut self, key: &K) -> (u64, bool) {
        let mut notified = false;
        if let Some((k, problem)) = &mut self.problem
            && k == key
        {
            problem.retrying = true;
            notified = true;
        }
        self.epoch = self.epoch.wrapping_add(1);
        (self.epoch, notified)
    }

    pub(super) fn start(&mut self, key: K, task: Task<()>) {
        self.reading = Some((key, task));
    }

    pub(super) fn finish(&mut self, epoch: u64) -> bool {
        if self.epoch != epoch {
            return false;
        }
        self.reading = None;
        true
    }

    pub(super) fn clear_problem(&mut self, key: &K) {
        if self.problem.as_ref().is_some_and(|(k, _)| k == key) {
            self.problem = None;
        }
    }

    pub(super) fn fail(&mut self, key: K, detail: String, now_ms: i64) -> Problem {
        let problem = Problem::after(self.problem_for(&key), detail, now_ms);
        self.problem = Some((key, problem.clone()));
        problem
    }
}

fn find_cached_span<K: PartialEq, V: Clone>(cache: &[(K, V, u64)], key: &K) -> Option<V> {
    cache
        .iter()
        .rev()
        .find(|(k, _, _)| k == key)
        .map(|(_, value, _)| value.clone())
}

fn find_fresh_cached_span<K: PartialEq, V: Clone>(
    cache: &[(K, V, u64)],
    key: &K,
    generation: u64,
) -> Option<V> {
    cache
        .iter()
        .rev()
        .find(|(k, _, g)| k == key && *g == generation)
        .map(|(_, value, _)| value.clone())
}

fn store_cached_span<K: PartialEq, V>(
    cache: &mut Vec<(K, V, u64)>,
    key: K,
    value: V,
    generation: u64,
    cap: usize,
) {
    cache.retain(|(k, _, _)| k != &key);
    cache.push((key, value, generation));
    if cache.len() > cap {
        cache.remove(0);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct YearKey {
    subject: Option<HistorySubject>,
    year: i32,
}

impl YearKey {
    fn of(what: &HistoryWhat, year: i32) -> Self {
        Self {
            subject: what.subject().cloned(),
            year,
        }
    }
}

fn target_from_anchor(anchor: Option<&FeedAnchor>, date: CalendarDate) -> FeedTarget {
    match anchor {
        Some(
            a @ FeedAnchor {
                key: FeedAnchorKey::Play(play_id) | FeedAnchorKey::Session(play_id),
                ..
            },
        ) => FeedTarget::AroundPlay {
            play_id: *play_id,
            fallback_date: date,
            session_key: a.session_key,
            nearest_if_empty: false,
            anchor_ms: a.play_ms,
        },
        _ => FeedTarget::simple_date(date),
    }
}

/// Picks the nearer server cursor between `older` and `newer` relative to
/// `anchor_ms` (returning `(cursor, is_older)`). Ties and missing timestamps
/// prefer `older` (the most recent earlier listen).
fn pick_nearest_cursor(
    older: Option<PlayCursor>,
    newer: Option<PlayCursor>,
    anchor_ms: Option<i64>,
) -> Option<(PlayCursor, bool)> {
    match (older, newer) {
        (Some(o), Some(n)) => {
            let pick_older = match (anchor_ms, o.played_at_ms, n.played_at_ms) {
                (Some(a), Some(om), Some(nm)) => {
                    (i128::from(a) - i128::from(om)).abs() <= (i128::from(nm) - i128::from(a)).abs()
                }
                _ => true,
            };
            if pick_older {
                Some((o, true))
            } else {
                Some((n, false))
            }
        }
        (Some(o), None) => Some((o, true)),
        (None, Some(n)) => Some((n, false)),
        (None, None) => None,
    }
}

fn day_pinned_height(width: f32) -> f32 {
    let panel_h = if width < NARROW_CHIPS {
        TERMS_TWO_ROWS
    } else {
        TERMS
    };
    STRIP + panel_h + PINNED_STRIP_HEIGHT
}

fn day_bottom_pad(viewport: f32, pinned_h: f32) -> f32 {
    (viewport - pinned_h - 44.).max(72.)
}

pub(crate) struct HistoryPage {
    net: Option<Arc<Net>>,
    hub_too_old: bool,
    warm: Option<Task<()>>,
    /// All-music timeline kept even while viewing a subject so `all_year_bounds()`
    /// anchors the subject's river to the full listening history.
    stream: Option<StreamData>,
    all_river: RiverFeed<()>,
    subject_spans: Vec<(HistorySubject, Arc<HistorySpan>, u64)>,
    subject_calendar: Option<SubjectCalendar>,
    subject_river: RiverFeed<HistorySubject>,
    /// Daily spans keyed by `(what, year)` so Month and Day views always scale the
    /// waveform strip to the parent year's busiest day regardless of route.
    year_spans: Vec<(YearKey, Arc<HistorySpan>, u64)>,
    year_river: RiverFeed<YearKey>,
    view: Option<Arc<ViewSnapshot>>,
    cache: Vec<Arc<ViewSnapshot>>,
    expand_failed: ExpandedLists,
    unheld: bool,
    revision: u64,
    reload_gen: u64,
    pending_reload: Option<ReloadKind>,
    span_epoch: u64,
    view_epoch: u64,
    freshness: crate::stage::Freshness,
    reading_span: Option<((HistoryWhat, HistoryWhen), Task<()>)>,
    reading_lists: ListTasks,
    quiet: Option<Task<()>>,
    pub(super) what: HistoryWhat,
    pub(super) when: HistoryWhen,
    pub(super) sort: HistorySort,
    pub(super) expanded: ExpandedLists,
    widen_on_empty: bool,
    finder: MusicFinder,
    column: Spring,
    open: Spring,
    hover: Option<RiverHover>,
    river_bounds: Rc<Cell<Bounds<Pixels>>>,
    river_cache: RiverCache,
    pending_scroll: Option<PendingScroll>,
    feed: DayFeed,
    pending_feed_anchor: Option<FeedAnchor>,
    latest_cache: Vec<(HistoryWhat, Arc<HistorySessions>, u64)>,
    latest_reads: RiverFeed<HistoryWhat>,
    pub(super) hour12: bool,
    last_viewport: f32,
    last_width: f32,
    pub(super) thumbs: ImageCache,
    pub(crate) scroll: Entity<ScrollState>,
    link: Entity<Link>,
    _subs: [Subscription; 2],
}

/// Whether a pending library-change reload only reported play-history changes
/// (`StatsOnly`, where unchanged expanded sessions may stay in place while
/// changed, joined, split, or removed sessions are replaced whole) or also
/// changed metadata/membership (`Full`, replacing every loaded session so
/// renamed titles/artists refresh across all loaded days).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReloadKind {
    StatsOnly,
    Full,
}

impl ReloadKind {
    fn from_changes(changes: &[LibraryChange]) -> Option<Self> {
        let mut kind = None;
        for change in changes {
            match change {
                LibraryChange::Membership | LibraryChange::Metadata => return Some(Self::Full),
                LibraryChange::Stats => kind = Some(Self::StatsOnly),
                _ => {}
            }
        }
        kind
    }

    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Full, _) | (_, Self::Full) => Self::Full,
            (Self::StatsOnly, Self::StatsOnly) => Self::StatsOnly,
        }
    }
}

struct SeekStep {
    target: FeedTarget,
    session_key: PlayId,
    gap: GapTarget,
    sent_anchor: Option<PlayId>,
    step: usize,
    /// Reader's scroll position before a post-refresh seek; kept on screen if
    /// the seek fails instead of jumping to the top of the day.
    stay_top: Option<f32>,
}

#[derive(Clone, Debug)]
struct RefreshState {
    kind: ReloadKind,
    date: CalendarDate,
    query: RefreshQuery,
    walk_older: Option<PlayCursor>,
    walk_newer: Option<PlayCursor>,
    steps: usize,
    retried: bool,
}

const SEEK_FAILED_NOTICE: &str = "That play could not be reached.";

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
                    page.all_river.cancel();
                    page.subject_river.cancel();
                    page.year_river.cancel();
                    page.latest_reads.cancel();
                    page.feed.cancel_reads();
                    page.span_epoch = page.span_epoch.wrapping_add(1);
                    page.view_epoch = page.view_epoch.wrapping_add(1);
                    page.reading_span = None;
                    page.reading_lists.clear();
                    page.quiet = None;
                    page.finder.on_away();
                    page.thumbs.drain(None, cx);
                    page.set_span_retrying(false);
                    cx.notify();
                }
                LinkEvent::Server(Event::Library(event))
                    if event.library_revision > page.revision =>
                {
                    if let Some(kind) = ReloadKind::from_changes(&event.changed) {
                        page.pending_reload =
                            Some(page.pending_reload.map_or(kind, |prev| prev.merge(kind)));
                        if page.freshness.heard(true).is_some() {
                            page.quiet = Some(cx.spawn(async move |this, cx| {
                                cx.background_executor().timer(SETTLE).await;
                                this.update(cx, |page, cx| {
                                    if page.freshness.heard(true).is_some() {
                                        let kind =
                                            page.pending_reload.take().unwrap_or(ReloadKind::Full);
                                        page.load_all_with(kind, cx);
                                    }
                                })
                                .ok();
                            }));
                        }
                    }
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
            if matches!(page.when, HistoryWhen::Day(_)) {
                page.follow_feed_scroll(cx);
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
            all_river: RiverFeed::default(),
            subject_spans: Vec::new(),
            subject_calendar: None,
            subject_river: RiverFeed::default(),
            year_spans: Vec::new(),
            year_river: RiverFeed::default(),
            view: None,
            cache: Vec::new(),
            expand_failed: ExpandedLists::default(),
            unheld: false,
            revision: 0,
            reload_gen: 0,
            pending_reload: None,
            span_epoch: 0,
            view_epoch: 0,
            freshness,
            reading_span: None,
            reading_lists: ListTasks::default(),
            quiet: None,
            what: HistoryWhat::All,
            when: HistoryWhen::AllTime,
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            widen_on_empty: false,
            finder: MusicFinder::default(),
            column: Spring::settled(0.),
            open: Spring::settled(0.),
            hover: None,
            river_bounds: Rc::new(Cell::new(Bounds::default())),
            river_cache: river_cache(),
            pending_scroll: None,
            feed: DayFeed::default(),
            pending_feed_anchor: None,
            latest_cache: Vec::new(),
            latest_reads: RiverFeed::default(),
            hour12: crate::away::clock().style.hour12,
            last_viewport: 900.,
            last_width: 1200.,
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

    /// Attaches the window's root focus handle so closing the inline finder
    /// returns keyboard shortcuts cleanly to the page.
    pub(crate) fn with_home(mut self, home: FocusHandle) -> Self {
        self.finder = MusicFinder::with_home(home);
        self
    }

    /// Whether the inline music finder currently holds keyboard focus.
    pub(crate) fn typing(&self, window: &Window, cx: &gpui::App) -> bool {
        self.finder.typing(window, cx)
    }

    /// Closes the inline music finder if open (used by Shell's Escape handler).
    pub(crate) fn close_finder(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.finder.is_open() {
            self.finder.close_in(window, cx);
            cx.notify();
            true
        } else {
            false
        }
    }

    fn on_connect(&mut self, net: Arc<Net>, restated: bool, cx: &mut Context<Self>) {
        self.net = Some(Arc::clone(&net));
        self.update_support(cx);
        self.unheld = false;
        self.revision = 0;
        self.cache.clear();
        if restated {
            self.reload_gen = self.reload_gen.wrapping_add(1);
            self.thumbs.reset_retries();
        } else {
            self.subject_spans.clear();
            self.year_spans.clear();
            self.latest_cache.clear();
            self.thumbs.reset_session();
        }
        self.subject_river.cancel();
        self.year_river.cancel();
        self.latest_reads.cancel();
        self.quiet = None;
        self.warm = None;
        self.invalidate_view_reads();
        self.finder.retry_open(Some(net), cx);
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
            && !self.all_river.is_reading()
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
            self.all_river.reset();
            self.year_river.reset();
            self.latest_reads.reset();
            self.feed.reset();
            self.pending_feed_anchor = None;
            if self.when != HistoryWhen::AllTime || self.what != HistoryWhat::All {
                self.what = HistoryWhat::All;
                self.when = HistoryWhen::AllTime;
                self.widen_on_empty = false;
                self.subject_calendar = None;
                self.subject_river.reset();
                self.finder.close_quiet(cx);
                self.open.snap(0.);
                cx.emit(HistoryEvent::Sync(self.visit(cx)));
            }
        }
    }

    pub(crate) fn seen(&mut self, seen: bool, cx: &mut Context<Self>) {
        if !seen {
            self.hover = None;
            self.finder.close_quiet(cx);
            self.scroll.update(cx, |scroll, _| scroll.settle());
        } else {
            self.warm = None;
        }
        let needs_load = self.freshness.shown(seen).is_some();
        if seen {
            if needs_load {
                let kind = self.pending_reload.take().unwrap_or(ReloadKind::Full);
                self.load_all_with(kind, cx);
            } else if !self.hub_too_old {
                if self.all_river.has_problem() && !self.all_river.is_reading() {
                    self.load_stream(cx);
                }
                if let Some(sub) = self.what.subject().cloned()
                    && self.subject_river.problem_for(&sub).is_some()
                    && !self.subject_river.is_reading_key(&sub)
                {
                    self.load_subject_stream(sub, cx);
                }
                if let Some(key) = self.current_year_key()
                    && self.year_river.problem_for(&key).is_some()
                    && !self.year_river.is_reading_key(&key)
                {
                    self.load_year_span(key, cx);
                }
                if self.when == HistoryWhen::AllTime
                    && !self.hub_too_old
                    && self.latest_reads.problem_for(&self.what).is_some()
                    && !self.latest_reads.is_reading_key(&self.what)
                {
                    self.load_latest(self.what.clone(), cx);
                }
                if let HistoryWhen::Day(date) = self.when
                    && !self.hub_too_old
                {
                    if self.feed.initial.has_problem() && !self.feed.initial.is_reading() {
                        self.retry_feed_initial(cx);
                    } else if (!self.feed.settled || self.feed.is_empty())
                        && !self.feed.initial.is_reading()
                    {
                        let anchor = self.pending_feed_anchor.clone();
                        let mark = self.feed.marked_play;
                        let target = self
                            .feed
                            .target
                            .clone()
                            .filter(|_| !self.feed.settled && self.feed.what == self.what)
                            .unwrap_or_else(|| target_from_anchor(anchor.as_ref(), date));
                        self.start_feed(target, anchor, mark, cx);
                    }
                }
            }
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.hub_too_old
            || self.view.is_some()
            || self.stream.is_some()
            || !self.feed.is_empty()
            || self.feed.initial.has_problem()
            || self.all_river.has_problem()
            || self.subject_river.has_problem()
            || self.unheld
            || self.net.is_none()
    }

    fn reading_current_all_time_river(&self) -> bool {
        self.when == HistoryWhen::AllTime
            && match &self.what {
                HistoryWhat::All => self.all_river.is_reading(),
                HistoryWhat::Subject(chosen) => self.subject_river.is_reading_key(&chosen.subject),
            }
    }

    fn reading_current_year_span(&self) -> bool {
        matches!(self.when, HistoryWhen::Year(_))
            && self
                .current_year_key()
                .is_some_and(|key| self.year_river.is_reading_key(&key))
    }

    fn reading_current_span(&self) -> bool {
        self.reading_span.is_some()
            || self.reading_current_all_time_river()
            || self.reading_current_year_span()
    }

    fn reading_any_view(&self) -> bool {
        self.reading_current_span() || self.reading_lists.any_running()
    }

    fn span_problem(&self) -> Option<&Problem> {
        self.view
            .as_deref()
            .filter(|v| v.matches(&self.what, self.when, self.sort))
            .and_then(|v| v.span.failed())
            .and_then(SpanError::problem)
    }

    fn set_span_retrying(&mut self, retrying: bool) {
        if let Some(current) = self.view.as_ref()
            && current.matches(&self.what, self.when, self.sort)
            && let Slot::Failed(SpanError::Problem(problem)) = &current.span
        {
            let mut next = (**current).clone();
            let mut updated = problem.clone();
            updated.retrying = retrying;
            next.span = Slot::Failed(SpanError::Problem(updated));
            self.view = Some(Arc::new(next));
        }
    }

    pub(super) fn has_active_stream_problem(&self) -> bool {
        self.active_stream_problem().is_some()
    }

    fn active_stream_problem(&self) -> Option<(&Problem, ProblemSource)> {
        match &self.what {
            HistoryWhat::All => self
                .all_river
                .problem_for(&())
                .map(|p| (p, ProblemSource::Stream)),
            HistoryWhat::Subject(chosen) => self
                .subject_river
                .problem_for(&chosen.subject)
                .map(|p| (p, ProblemSource::SubjectStream)),
        }
    }

    fn active_problem(&self) -> Option<(&Problem, ProblemSource)> {
        if let Some(found) = self.active_stream_problem() {
            Some(found)
        } else if let Some(p) = self.span_problem() {
            Some((p, ProblemSource::Span))
        } else {
            None
        }
    }

    pub(super) fn retry_problem(&mut self, source: ProblemSource, cx: &mut Context<Self>) {
        match source {
            ProblemSource::Stream => {
                self.load_stream(cx);
                if !self.hub_too_old
                    && self.when != HistoryWhen::AllTime
                    && self.span_problem().is_some()
                {
                    self.retry_span(cx);
                }
                if !self.hub_too_old
                    && matches!(self.when, HistoryWhen::Month(_, _) | HistoryWhen::Day(_))
                    && self.year_span_problem().is_some()
                {
                    self.retry_year_span(cx);
                }
                if !self.hub_too_old
                    && self.when == HistoryWhen::AllTime
                    && self.latest_problem().is_some()
                {
                    self.retry_latest(cx);
                }
            }
            ProblemSource::SubjectStream => {
                if !self.hub_too_old {
                    if let Some(sub) = self.what.subject().cloned() {
                        self.load_subject_stream(sub, cx);
                    }
                    if self.when != HistoryWhen::AllTime && self.span_problem().is_some() {
                        self.retry_span(cx);
                    }
                    if matches!(self.when, HistoryWhen::Month(_, _) | HistoryWhen::Day(_))
                        && self.year_span_problem().is_some()
                    {
                        self.retry_year_span(cx);
                    }
                    if self.when == HistoryWhen::AllTime && self.latest_problem().is_some() {
                        self.retry_latest(cx);
                    }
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
        if self.when == HistoryWhen::AllTime
            && let Some(sub) = self.what.subject().cloned()
        {
            self.load_subject_stream(sub, cx);
            cx.notify();
            return;
        }
        if let HistoryWhen::Year(year) = self.when {
            self.load_year_span(YearKey::of(&self.what, year), cx);
            cx.notify();
            return;
        }
        self.set_span_retrying(true);
        if self.when == HistoryWhen::AllTime {
            self.load_stream(cx);
        } else {
            self.load_span(cx);
            self.sync_year_span(cx);
        }
        cx.notify();
    }

    pub(super) fn retry_year_span(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        if let Some(key) = self.current_year_key() {
            self.load_year_span(key, cx);
            cx.notify();
        }
    }

    /// Snapshots the current History visit state (including live scroll position).
    pub(crate) fn visit(&self, cx: &gpui::App) -> HistoryVisit {
        let feed_anchor = if matches!(self.when, HistoryWhen::Day(_)) {
            self.pending_feed_anchor
                .clone()
                .or_else(|| self.feed.capture_anchor(self.scroll.read(cx).top()))
        } else {
            None
        };
        HistoryVisit {
            what: self.what.clone(),
            when: self.when,
            sort: self.sort,
            expanded: self.expanded,
            top: self
                .pending_scroll
                .map_or_else(|| self.scroll.read(cx).top(), PendingScroll::target),
            feed_anchor,
        }
    }

    /// Clears loaded data when switching to a different library or hub.
    pub(crate) fn reset(&mut self, cx: &mut Context<Self>) {
        self.hub_too_old = false;
        self.warm = None;
        self.stream = None;
        self.all_river.reset();
        self.subject_spans.clear();
        self.subject_calendar = None;
        self.subject_river.reset();
        self.year_spans.clear();
        self.year_river.reset();
        self.view = None;
        self.cache.clear();
        self.expand_failed = ExpandedLists::default();
        self.unheld = false;
        self.revision = 0;
        self.invalidate_view_reads();
        self.quiet = None;
        self.what = HistoryWhat::All;
        self.when = HistoryWhen::AllTime;
        self.sort = HistorySort::MostPlayed;
        self.expanded = ExpandedLists::default();
        self.widen_on_empty = false;
        self.finder.close_quiet(cx);
        self.column.snap(0.);
        self.open.snap(0.);
        self.hover = None;
        self.pending_scroll = None;
        self.feed.reset();
        self.pending_feed_anchor = None;
        self.latest_cache.clear();
        self.latest_reads.reset();
        self.thumbs.reset_session();
        self.scroll.update(cx, |s, _| s.shift(-s.top()));
        cx.notify();
    }

    /// Restores a visit from Back/Forward, tab switch, or parked navigation.
    pub(crate) fn restore(&mut self, visit: &HistoryVisit, cx: &mut Context<Self>) {
        self.hover = None;
        self.widen_on_empty = false;
        self.finder.close_quiet(cx);
        let dropped = self.hub_too_old
            && (visit.when != HistoryWhen::AllTime || visit.what != HistoryWhat::All);
        self.what = if self.hub_too_old {
            HistoryWhat::All
        } else {
            visit.what.clone()
        };
        self.when = if self.hub_too_old {
            HistoryWhen::AllTime
        } else {
            visit.when
        };
        self.sort = visit.sort;
        self.expanded = visit.expanded;
        self.apply_cached_about();
        self.rebuild_subject_calendar();
        self.aim_river(self.when);

        if let HistoryWhen::Day(date) = self.when {
            self.pending_scroll = None;
            self.invalidate_view_reads();
            let restored_live = !self.freshness.is_stale()
                && self.feed.settled
                && !self.feed.is_empty()
                && self.feed.what == self.what
                && if let Some(anchor) = &visit.feed_anchor {
                    self.feed
                        .offset_of(&anchor.key)
                        .map(|y| (y - anchor.offset).max(0.))
                } else if self.feed.empty_day != Some(date) {
                    self.feed.landing_offset_for_date(date)
                } else {
                    None
                }
                .is_some_and(|target_top| {
                    self.feed.marked_play = None;
                    self.pending_feed_anchor = None;
                    let content_h = self.day_content_height();
                    self.scroll
                        .update(cx, |s, _| s.set_top_with_height(target_top, content_h));
                    self.maybe_prefetch_feed(target_top, self.last_viewport, false, cx);
                    true
                });
            if !restored_live {
                let target = target_from_anchor(visit.feed_anchor.as_ref(), date);
                self.start_feed(target, visit.feed_anchor.clone(), None, cx);
            }
        } else {
            self.feed.reset();
            self.pending_feed_anchor = None;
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
        }
        if dropped {
            cx.emit(HistoryEvent::Sync(self.visit(cx)));
        }

        self.resync(cx);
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

    /// Changes *what* music is shown while keeping *when* unchanged. When
    /// `widen_if_empty` is true (choosing from inline search at Year/Month), an
    /// empty period widens one step at a time (`Month` -> `Year` -> `AllTime`)
    /// once each span confirms zero plays. At a Day, stays in the scroll: keeps
    /// the reading position when the anchored play is present for the new music,
    /// and otherwise lands on the nearest session with a match.
    pub(super) fn choose_what(
        &mut self,
        next_what: HistoryWhat,
        widen_if_empty: bool,
        cx: &mut Context<Self>,
    ) {
        self.choose_what_inner(next_what, widen_if_empty, None, cx);
    }

    /// Changes *what* from a clicked play row inside the Day scroll, keeping
    /// that exact play anchored on screen and highlighted.
    pub(super) fn choose_what_at_play(
        &mut self,
        next_what: HistoryWhat,
        play_id: PlayId,
        cx: &mut Context<Self>,
    ) {
        self.choose_what_inner(next_what, false, Some(play_id), cx);
    }

    fn choose_what_inner(
        &mut self,
        next_what: HistoryWhat,
        widen_if_empty: bool,
        clicked_play: Option<PlayId>,
        cx: &mut Context<Self>,
    ) {
        self.hover = None;
        self.finder.close_quiet(cx);
        if self.hub_too_old {
            return;
        }
        if self.what == next_what {
            cx.notify();
            return;
        }
        let prev = self.visit(cx);
        let day_anchor = if let HistoryWhen::Day(date) = self.when {
            let scroll_top = self.scroll.read(cx).top();
            let (anchor, anchor_play, mark) = if let Some(pid) = clicked_play {
                let offset = self
                    .feed
                    .offset_of(&FeedAnchorKey::Play(pid))
                    .map_or(60., |y| y - scroll_top);
                let (session_key, play_ms) = self
                    .feed
                    .pages
                    .iter()
                    .flat_map(|p| p.sessions.iter())
                    .find_map(|s| {
                        s.session
                            .plays
                            .iter()
                            .find(|e| e.play.play.play_id == pid)
                            .map(|e| (Some(s.key), e.play.play.played_at_ms))
                    })
                    .unwrap_or((None, None));
                (
                    Some(FeedAnchor {
                        key: FeedAnchorKey::Play(pid),
                        session_key,
                        play_ms,
                        offset,
                    }),
                    Some(pid),
                    Some(pid),
                )
            } else if let Some((play_anchor, pid)) = self.feed.nearest_play_anchor(scroll_top) {
                (Some(play_anchor), Some(pid), None)
            } else {
                (self.feed.capture_anchor(scroll_top), None, None)
            };
            Some((date, anchor, anchor_play, mark))
        } else {
            None
        };

        self.what = next_what;
        self.apply_cached_about();
        self.widen_on_empty =
            widen_if_empty && matches!(self.when, HistoryWhen::Year(_) | HistoryWhen::Month(_, _));
        self.widen_cached();
        self.expanded = ExpandedLists::default();
        self.pending_scroll = None;
        self.rebuild_subject_calendar();
        self.aim_river(self.when);
        if let Some((date, anchor, anchor_play, mark)) = day_anchor {
            self.invalidate_view_reads();
            let target = match anchor_play {
                Some(play_id) => FeedTarget::AroundPlay {
                    play_id,
                    fallback_date: date,
                    session_key: anchor.as_ref().and_then(|a| a.session_key),
                    nearest_if_empty: true,
                    anchor_ms: anchor.as_ref().and_then(|a| a.play_ms),
                },
                None => FeedTarget::Date {
                    date,
                    nearest_if_empty: true,
                    anchor_ms: date.noon_utc_ms(),
                },
            };
            self.start_feed(target, anchor, mark, cx);
        } else {
            self.feed.reset();
            self.pending_feed_anchor = None;
            self.scroll.update(cx, |s, _| s.shift(-s.top()));
        }
        self.finish_visit(prev, cx);
    }

    fn finish_visit(&mut self, prev: HistoryVisit, cx: &mut Context<Self>) {
        let next = self.visit(cx);
        self.resync(cx);
        cx.emit(HistoryEvent::Visit { next, prev });
        cx.notify();
    }

    /// Opens `date` in the Day scroll anchored on and highlighting `play_id`
    /// (used by Latest plays time/gap entries).
    pub(super) fn open_day_at_play(
        &mut self,
        date: CalendarDate,
        play_id: PlayId,
        session_key: Option<PlayId>,
        play_ms: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        self.hover = None;
        self.widen_on_empty = false;
        self.finder.close_quiet(cx);
        if self.hub_too_old {
            return;
        }
        let prev = self.visit(cx);
        self.when = HistoryWhen::Day(date);
        self.expanded = ExpandedLists::default();
        self.aim_river(self.when);
        self.pending_scroll = None;
        self.invalidate_view_reads();
        let anchor = FeedAnchor {
            key: FeedAnchorKey::Play(play_id),
            session_key,
            play_ms,
            offset: 60.,
        };
        let target = FeedTarget::AroundPlay {
            play_id,
            fallback_date: date,
            session_key,
            nearest_if_empty: false,
            anchor_ms: play_ms,
        };
        self.start_feed(target, Some(anchor), Some(play_id), cx);
        self.finish_visit(prev, cx);
    }

    /// Follows a clickable parent breadcrumb inside the music chip, keeping *when*.
    pub(super) fn choose_crumb(&mut self, crumb: &SubjectCrumb, cx: &mut Context<Self>) {
        let mut music = ChosenMusic::new(
            crumb.subject.clone(),
            crumb.name.clone(),
            crumb.image_id,
            crumb.dominant_color,
        );
        music.artist = crumb.artist.as_deref().cloned();
        self.choose_what(HistoryWhat::Subject(Arc::new(music)), false, cx);
    }

    /// Chooses an album from the artist river legend; `HistorySpan.about`
    /// supplies its verified parent artist crumb and colour on arrival.
    pub(super) fn choose_legend_series(&mut self, series: &SpanSeries, cx: &mut Context<Self>) {
        let Some(music) = ChosenMusic::from_series(series) else {
            return;
        };
        self.choose_what(HistoryWhat::Subject(Arc::new(music)), false, cx);
    }

    fn apply_about(&mut self, subject: &HistorySubject, about: &SubjectSummary) {
        let HistoryWhat::Subject(chosen) = &self.what else {
            return;
        };
        if chosen.subject != *subject {
            return;
        }
        let updated = chosen.with_about(about);
        if updated != **chosen {
            self.what = HistoryWhat::Subject(Arc::new(updated));
        }
    }

    fn apply_cached_about(&mut self) {
        let Some(subject) = self.what.subject().cloned() else {
            return;
        };
        let about = self
            .find_subject_span(&subject)
            .and_then(|s| s.about.clone())
            .or_else(|| {
                self.find_cached(&self.what, self.when, self.sort)
                    .and_then(|v| v.span_ready().and_then(|s| s.about.clone()))
            });
        if let Some(about) = about {
            self.apply_about(&subject, &about);
        }
    }

    pub(super) fn finder_typed(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finder.typed(text, window, cx);
        cx.notify();
    }

    pub(super) fn finder_ask(
        &mut self,
        text: String,
        asked: u64,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finder.ask(self.net.clone(), text, asked, cx);
        cx.notify();
    }

    pub(super) fn finder_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(chosen) = self.finder.enter(self.net.clone(), window, cx) {
            self.choose_what(HistoryWhat::Subject(Arc::new(chosen)), true, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn finder_pick(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(chosen) = self.finder.chosen_at(index) else {
            return;
        };
        self.finder.close_in(window, cx);
        self.choose_what(HistoryWhat::Subject(Arc::new(chosen)), true, cx);
    }

    pub(super) fn choose_when(&mut self, next_when: HistoryWhen, cx: &mut Context<Self>) {
        self.hover = None;
        self.widen_on_empty = false;
        self.finder.close_quiet(cx);
        if self.hub_too_old && next_when != HistoryWhen::AllTime {
            return;
        }
        if self.when == next_when {
            cx.notify();
            return;
        }
        let prev = self.visit(cx);
        let was_day = matches!(self.when, HistoryWhen::Day(_));
        self.when = next_when;
        self.expanded = ExpandedLists::default();
        self.aim_river(next_when);
        self.pending_scroll = None;
        if let HistoryWhen::Day(date) = next_when {
            self.invalidate_view_reads();
            let jumped_in_window = was_day
                && self.feed.what == self.what
                && self.feed.settled
                && self.feed.empty_day != Some(date)
                && self.feed.landing_offset_for_date(date).is_some();
            if jumped_in_window {
                // Cancel any in-flight edge reads from the prior scroll position so
                // stale answers from before the strip click are never merged, and drop
                // any empty-day placeholder left over from an earlier silent-day visit.
                let mut layout_dirty = false;
                if self.feed.is_reading() {
                    self.feed.cancel_reads();
                    layout_dirty = true;
                }
                if self.feed.empty_day.take().is_some() {
                    layout_dirty = true;
                }
                self.feed.landed_empty_day = None;
                self.feed.empty_older = None;
                self.feed.empty_newer = None;
                if layout_dirty {
                    self.rebuild_feed_layout();
                }
                if let Some(target_top) = self.feed.landing_offset_for_date(date) {
                    self.feed.marked_play = None;
                    self.pending_feed_anchor = None;
                    let content_h = self.day_content_height();
                    self.scroll
                        .update(cx, |s, _| s.set_top_with_height(target_top, content_h));
                    self.maybe_prefetch_feed(target_top, self.last_viewport, false, cx);
                } else {
                    self.start_feed(FeedTarget::simple_date(date), None, None, cx);
                }
            } else {
                self.start_feed(FeedTarget::simple_date(date), None, None, cx);
            }
        } else {
            self.feed.reset();
            self.pending_feed_anchor = None;
            self.scroll.update(cx, |s, _| s.shift(-s.top()));
        }
        self.finish_visit(prev, cx);
    }

    fn day_bucket_in_year_span(
        &self,
        what: &HistoryWhat,
        date: CalendarDate,
    ) -> Option<DayBucketFacts> {
        let span = self.find_year_span(what, date.year)?;
        let ymd = date.format_ymd();
        let bucket = span.buckets.iter().find(|b| b.period == ymd);
        Some(DayBucketFacts {
            plays: bucket.map_or(0, |b| b.plays),
            first_played_at_ms: bucket.and_then(|b| b.first_played_at_ms),
            first_utc_offset_minutes: bucket.and_then(|b| b.first_utc_offset_minutes),
            last_played_at_ms: bucket.and_then(|b| b.last_played_at_ms),
            last_utc_offset_minutes: bucket.and_then(|b| b.last_utc_offset_minutes),
        })
    }

    fn cached_span_plays(
        &self,
        what: &HistoryWhat,
        when: HistoryWhen,
        sort: HistorySort,
    ) -> Option<u64> {
        self.find_cached(what, when, sort)
            .and_then(|v| v.span_ready().map(|s| s.plays))
            .or_else(|| match when {
                HistoryWhen::Year(year) => self.find_fresh_year_span(what, year).map(|s| s.plays),
                HistoryWhen::AllTime | HistoryWhen::Month(_, _) | HistoryWhen::Day(_) => None,
            })
    }

    /// Widens `self.when` one step at a time while cached spans confirm zero plays.
    fn widen_cached(&mut self) {
        while self.widen_on_empty {
            let Some(plays) = self.cached_span_plays(&self.what, self.when, self.sort) else {
                break;
            };
            if plays == 0
                && let Some(wider) = self.when.wider()
            {
                self.when = wider;
                if self.when == HistoryWhen::AllTime {
                    self.widen_on_empty = false;
                }
            } else {
                self.widen_on_empty = false;
            }
        }
    }

    pub(super) fn step_target(&self, dir: i32) -> Option<HistoryWhen> {
        match self.when {
            HistoryWhen::AllTime => None,
            HistoryWhen::Year(_) | HistoryWhen::Month(_, _) => {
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
                let d = CalendarDate::parse_ymd(ymd)?;
                match self.when {
                    HistoryWhen::Year(_) => Some(HistoryWhen::Year(d.year)),
                    HistoryWhen::Month(_, _) => Some(HistoryWhen::Month(d.year, d.month)),
                    _ => None,
                }
            }
            HistoryWhen::Day(date) => {
                let year_span = self.find_year_span(&self.what, date.year)?;
                let dates = year_active_dates(date.year, &year_span);
                let in_year = if dir < 0 {
                    dates.iter().copied().rev().find(|&d| d < date)
                } else if dir > 0 {
                    dates.iter().copied().find(|&d| d > date)
                } else {
                    None
                };
                if let Some(next) = in_year {
                    return Some(HistoryWhen::Day(next));
                }
                let ymd = if dir < 0 {
                    year_span.previous_date.as_deref()?
                } else if dir > 0 {
                    year_span.next_date.as_deref()?
                } else {
                    return None;
                };
                CalendarDate::parse_ymd(ymd).map(HistoryWhen::Day)
            }
        }
    }

    pub(super) fn can_step(&self, dir: i32) -> bool {
        self.step_target(dir).is_some()
    }

    pub(super) fn step_when(&mut self, dir: i32, cx: &mut Context<Self>) {
        if let Some(target) = self.step_target(dir) {
            self.choose_when(target, cx);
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
        for &kind in self.what.kind().list_kinds() {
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

    /// Reconciles all active reads (subject river, year span, view, latest rail)
    /// with the current state.
    fn resync(&mut self, cx: &mut Context<Self>) {
        self.sync_subject_stream(cx);
        self.sync_year_span(cx);
        self.sync_view(cx);
        self.sync_latest(false, cx);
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
        if matches!(self.when, HistoryWhen::Day(_)) {
            self.invalidate_view_reads();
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

    fn all_calendar(&self) -> Option<&Arc<CalendarStream>> {
        self.stream.as_ref()?.calendar.as_ref()
    }

    fn all_year_bounds(&self) -> Option<(i32, i32)> {
        self.all_calendar()
            .map(|cal| (cal.first_year, cal.last_year))
    }

    fn calendar(&self) -> Option<&Arc<CalendarStream>> {
        match &self.what {
            HistoryWhat::All => self.all_calendar(),
            HistoryWhat::Subject(chosen) => self
                .subject_calendar
                .as_ref()
                .filter(|c| c.subject == chosen.subject)
                .map(|c| &c.calendar),
        }
    }

    fn find_subject_span(&self, subject: &HistorySubject) -> Option<Arc<HistorySpan>> {
        find_cached_span(&self.subject_spans, subject)
    }

    fn find_fresh_subject_span(&self, subject: &HistorySubject) -> Option<Arc<HistorySpan>> {
        find_fresh_cached_span(&self.subject_spans, subject, self.reload_gen)
    }

    fn store_subject_span(&mut self, subject: HistorySubject, span: Arc<HistorySpan>) {
        store_cached_span(
            &mut self.subject_spans,
            subject,
            span,
            self.reload_gen,
            MAX_CACHED_VIEWS,
        );
    }

    fn rebuild_subject_calendar(&mut self) {
        let Some(chosen) = self.what.chosen() else {
            self.subject_calendar = None;
            return;
        };
        let Some(span) = self.find_subject_span(&chosen.subject) else {
            if self
                .subject_calendar
                .as_ref()
                .is_some_and(|c| c.subject != chosen.subject)
            {
                self.subject_calendar = None;
            }
            return;
        };
        let all_bounds = self.all_year_bounds();
        if let Some(existing) = &self.subject_calendar
            && existing.subject == chosen.subject
            && existing.all_bounds == all_bounds
            && Arc::ptr_eq(&existing.span, &span)
        {
            return;
        }
        let split_series = chosen.kind() == WhatKind::Artist;
        self.subject_calendar = CalendarStream::from_subject_span(&span, all_bounds, split_series)
            .map(|cal| SubjectCalendar {
                subject: chosen.subject.clone(),
                all_bounds,
                span,
                calendar: Arc::new(cal),
            });
    }

    /// Keeps the chosen subject's lifetime monthly span ready for both the
    /// river and All-time span totals, adopting any in-flight read for the
    /// same subject across AllTime <-> Year transitions.
    fn sync_subject_stream(&mut self, cx: &mut Context<Self>) {
        let Some(subject) = self.what.subject().cloned() else {
            self.subject_river.reset();
            return;
        };
        if self.hub_too_old || self.unheld || self.freshness.is_stale() {
            self.subject_river.cancel();
            return;
        }
        if self.find_fresh_subject_span(&subject).is_some() {
            self.subject_river.cancel();
            self.subject_river.clear_problem(&subject);
            self.rebuild_subject_calendar();
            return;
        }
        if self.subject_river.is_reading_key(&subject) {
            return;
        }
        self.load_subject_stream(subject, cx);
    }

    fn load_subject_stream(&mut self, subject: HistorySubject, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        let Some(net) = self.net.clone() else { return };
        let (epoch, notified) = self.subject_river.begin(&subject);
        if self.what.subject() == Some(&subject) && self.when == HistoryWhen::AllTime {
            self.set_span_retrying(true);
        }
        if notified {
            cx.notify();
        }
        let params = HistorySpanParams {
            scope: HistoryWhen::AllTime.scope(Some(&subject)),
            by: SpanGranularity::Month,
            top: None,
            layers: matches!(subject, HistorySubject::Artist { .. }).then_some(SpanLayers::Albums),
        };
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<HistorySpanCall>(&params).await });
        let sub_key = subject.clone();
        let task = cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(read.await);
            let _ = this.update(cx, |page, cx| {
                page.finish_subject_stream(epoch, subject, answer, cx);
            });
        });
        self.subject_river.start(sub_key, task);
    }

    fn finish_subject_stream(
        &mut self,
        epoch: u64,
        subject: HistorySubject,
        answer: Result<HistorySpan, RpcFailure>,
        cx: &mut Context<Self>,
    ) {
        if !self.subject_river.finish(epoch) {
            return;
        }
        match answer {
            Ok(span) => {
                self.revision = self.revision.max(span.library_revision);
                self.store_subject_span(subject.clone(), Arc::new(span.clone()));
                self.subject_river.clear_problem(&subject);
                if self.what.subject() == Some(&subject) {
                    if let Some(about) = &span.about {
                        self.apply_about(&subject, about);
                    }
                    self.rebuild_subject_calendar();
                    self.aim_river(self.when);
                    if self.when == HistoryWhen::AllTime {
                        let req = self.current_scope();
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
                }
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::NotFound) => {
                if self.what.subject() == Some(&subject) {
                    let dead = self.what.clone();
                    self.handle_subject_not_found(&dead);
                }
            }
            Err(RpcFailure::Other(detail)) => {
                if self.what.subject() == Some(&subject) {
                    let now = crate::away::now_ms();
                    let problem = self.subject_river.fail(subject, detail, now);
                    if self.when == HistoryWhen::AllTime {
                        self.pending_scroll = None;
                        let req = self.current_scope();
                        let mut next = self.editable_view(&req);
                        next.span = Slot::Failed(SpanError::Problem(problem));
                        self.view = Some(Arc::new(next));
                    }
                }
            }
        }
        cx.notify();
    }

    fn current_year_key(&self) -> Option<YearKey> {
        self.when.year().map(|year| YearKey::of(&self.what, year))
    }

    fn find_year_span(&self, what: &HistoryWhat, year: i32) -> Option<Arc<HistorySpan>> {
        find_cached_span(&self.year_spans, &YearKey::of(what, year))
    }

    fn find_fresh_year_span(&self, what: &HistoryWhat, year: i32) -> Option<Arc<HistorySpan>> {
        find_fresh_cached_span(&self.year_spans, &YearKey::of(what, year), self.reload_gen)
    }

    fn store_year_span(&mut self, key: YearKey, span: Arc<HistorySpan>) {
        store_cached_span(
            &mut self.year_spans,
            key,
            span,
            self.reload_gen,
            MAX_CACHED_VIEWS,
        );
    }

    fn year_span_problem(&self) -> Option<&Problem> {
        let key = self.current_year_key()?;
        self.year_river.problem_for(&key)
    }

    /// Keeps the parent year's daily span ready while viewing a Month so the
    /// waveform strip scales identically regardless of route. Adopts an in-flight
    /// read across months of the same year and caches by `(what, year)`.
    fn sync_year_span(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.current_year_key() else {
            self.year_river.reset();
            return;
        };
        if self.hub_too_old || self.unheld || self.freshness.is_stale() {
            self.year_river.cancel();
            return;
        }
        if self.find_fresh_year_span(&self.what, key.year).is_some() {
            self.year_river.cancel();
            self.year_river.clear_problem(&key);
            return;
        }
        if self.year_river.is_reading_key(&key) {
            return;
        }
        self.load_year_span(key, cx);
    }

    fn load_year_span(&mut self, key: YearKey, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        let Some(net) = self.net.clone() else { return };
        let (epoch, notified) = self.year_river.begin(&key);
        if matches!(self.when, HistoryWhen::Year(_))
            && self.current_year_key().as_ref() == Some(&key)
        {
            self.set_span_retrying(true);
        }
        if notified {
            cx.notify();
        }
        let params = HistorySpanParams {
            scope: HistoryWhen::Year(key.year).scope(key.subject.as_ref()),
            by: SpanGranularity::Day,
            top: None,
            layers: matches!(key.subject, Some(HistorySubject::Artist { .. }))
                .then_some(SpanLayers::Albums),
        };
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<HistorySpanCall>(&params).await });
        let read_key = key.clone();
        let task = cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(read.await);
            let _ = this.update(cx, |page, cx| {
                page.finish_year_span(epoch, key, answer, cx);
            });
        });
        self.year_river.start(read_key, task);
    }

    fn finish_year_span(
        &mut self,
        epoch: u64,
        key: YearKey,
        answer: Result<HistorySpan, RpcFailure>,
        cx: &mut Context<Self>,
    ) {
        if !self.year_river.finish(epoch) {
            return;
        }
        match answer {
            Ok(span) => {
                self.revision = self.revision.max(span.library_revision);
                self.store_year_span(key.clone(), Arc::new(span.clone()));
                self.year_river.clear_problem(&key);
                if self.current_year_key().as_ref() == Some(&key) {
                    if let (Some(sub), Some(about)) = (self.what.subject().cloned(), &span.about) {
                        self.apply_about(&sub, about);
                    }
                    if matches!(self.when, HistoryWhen::Year(_)) {
                        if self.widen_on_empty
                            && self.what.subject().is_some()
                            && span.plays == 0
                            && let Some(wider) = self.when.wider()
                        {
                            self.when = wider;
                            self.widen_on_empty = false;
                            self.aim_river(self.when);
                            cx.emit(HistoryEvent::Sync(self.visit(cx)));
                            self.resync(cx);
                            cx.notify();
                            return;
                        }
                        self.widen_on_empty = false;
                        let req = self.current_scope();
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
                }
                if matches!(self.when, HistoryWhen::Day(_)) && !self.feed.is_empty() {
                    // Refresh day heading counts in place (no height change).
                    self.rebuild_feed_layout();
                }
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::NotFound) => {
                if self.current_year_key().as_ref() == Some(&key) {
                    let dead = self.what.clone();
                    self.handle_subject_not_found(&dead);
                }
            }
            Err(RpcFailure::Other(detail)) => {
                if self.current_year_key().as_ref() == Some(&key) {
                    let now = crate::away::now_ms();
                    let problem = self.year_river.fail(key, detail, now);
                    if matches!(self.when, HistoryWhen::Year(_)) {
                        self.widen_on_empty = false;
                        self.pending_scroll = None;
                        let req = self.current_scope();
                        let mut next = self.editable_view(&req);
                        next.span = Slot::Failed(SpanError::Problem(problem));
                        self.view = Some(Arc::new(next));
                    }
                }
            }
        }
        cx.notify();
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
            HistoryWhen::Month(year, _) | HistoryWhen::Day(CalendarDate { year, .. }) => {
                if let Some(idx) = self.calendar().and_then(|cal| cal.year_index(year)) {
                    self.column.snap(idx as f32);
                    self.open.snap(1.);
                } else {
                    self.open.snap(0.);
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
        self.load_all_with(ReloadKind::Full, cx);
    }

    fn load_all_with(&mut self, kind: ReloadKind, cx: &mut Context<Self>) {
        self.update_support(cx);
        if self.net.is_none() {
            return;
        }
        // Drop pre-reload cached snapshots and in-flight reads directly on
        // reload; keep `self.view`, `self.subject_spans`, `self.year_spans`,
        // `self.latest_cache`, `self.subject_calendar`, and populated Day pages
        // visible until refreshed parts arrive.
        self.unheld = false;
        self.reload_gen = self.reload_gen.wrapping_add(1);
        self.cache.clear();
        self.subject_river.cancel();
        self.year_river.cancel();
        self.latest_reads.cancel();
        self.invalidate_view_reads();
        self.load_stream(cx);
        self.sync_subject_stream(cx);
        self.sync_year_span(cx);
        self.sync_view_with(true, cx);
        self.sync_latest(true, cx);
        if let HistoryWhen::Day(date) = self.when
            && !self.hub_too_old
        {
            if self.feed.settled && !self.feed.pages.is_empty() && self.feed.what == self.what {
                self.refresh_feed_in_place(kind, date, cx);
            } else {
                let anchor = self
                    .pending_feed_anchor
                    .clone()
                    .or_else(|| self.feed.capture_anchor(self.scroll.read(cx).top()));
                let mark = self.feed.marked_play;
                let target = self
                    .feed
                    .target
                    .clone()
                    .filter(|_| !self.feed.settled && self.feed.what == self.what)
                    .unwrap_or_else(|| target_from_anchor(anchor.as_ref(), date));
                self.start_feed(target, anchor, mark, cx);
            }
        }
    }

    fn load_stream(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        let Some(net) = self.net.clone() else { return };
        let (epoch, notified) = self.all_river.begin(&());
        if self.what == HistoryWhat::All && self.when == HistoryWhen::AllTime {
            self.set_span_retrying(true);
        }
        if notified {
            cx.notify();
        }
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
        let task = cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(read.await);
            this.update(cx, |page, cx| {
                if !page.all_river.finish(epoch) {
                    return;
                }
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
                        page.all_river.clear_problem(&());
                        if empty
                            && page.what == HistoryWhat::All
                            && page.when != HistoryWhen::AllTime
                        {
                            page.when = HistoryWhen::AllTime;
                            page.year_river.reset();
                            cx.emit(HistoryEvent::Sync(page.visit(cx)));
                            page.sync_view(cx);
                        } else if page.what == HistoryWhat::All
                            && page.when == HistoryWhen::AllTime
                            && !page.hub_too_old
                        {
                            let req = page.current_scope();
                            let mut next = page.editable_view(&req);
                            next.span = Slot::Ready(span);
                            let next = Arc::new(next);
                            page.store_cached(Arc::clone(&next));
                            page.view = Some(next);
                            if !page.reading_any_view() {
                                page.promote_pending_scroll(cx);
                            }
                        }
                        page.rebuild_subject_calendar();
                        page.aim_river(page.when);
                    }
                    Err(RpcFailure::NoLibrary) => {
                        page.handle_no_library();
                    }
                    Err(RpcFailure::NotFound | RpcFailure::Other(_)) => {
                        let detail = match answer {
                            Err(RpcFailure::Other(d)) => d,
                            _ => "Not found".to_owned(),
                        };
                        let now = crate::away::now_ms();
                        let problem = page.all_river.fail((), detail, now);
                        if page.what == HistoryWhat::All
                            && page.when == HistoryWhen::AllTime
                            && !page.hub_too_old
                        {
                            page.pending_scroll = None;
                            let req = page.current_scope();
                            let mut next = page.editable_view(&req);
                            next.span = Slot::Failed(SpanError::Problem(problem));
                            page.view = Some(Arc::new(next));
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.all_river.start((), task);
    }

    fn handle_no_library(&mut self) {
        self.stream = None;
        self.all_river.reset();
        self.subject_spans.clear();
        self.subject_calendar = None;
        self.subject_river.reset();
        self.year_spans.clear();
        self.year_river.reset();
        self.feed.reset();
        self.pending_feed_anchor = None;
        self.latest_cache.clear();
        self.latest_reads.reset();
        self.view = None;
        self.cache.clear();
        self.unheld = true;
        self.pending_scroll = None;
        self.invalidate_view_reads();
    }

    fn handle_subject_not_found(&mut self, what: &HistoryWhat) {
        if self.what != *what {
            return;
        }
        self.widen_on_empty = false;
        self.pending_scroll = None;
        self.feed.reset();
        self.pending_feed_anchor = None;
        self.invalidate_view_reads();
        self.subject_river.reset();
        self.year_river.reset();
        self.latest_reads.reset();
        self.latest_cache.retain(|(w, _, _)| w != what);
        if let Some(sub) = what.subject() {
            self.subject_spans.retain(|(s, _, _)| s != sub);
            self.year_spans
                .retain(|(k, _, _)| k.subject.as_ref() != Some(sub));
        }
        self.subject_calendar = None;
        let mut snap = ViewSnapshot::loading(what.clone(), self.when, self.sort);
        snap.span = Slot::Failed(SpanError::NotFound);
        self.view = Some(Arc::new(snap));
    }

    fn load_view(&mut self, refresh_span: bool, cx: &mut Context<Self>) {
        if self.hub_too_old || self.net.is_none() {
            return;
        }
        let all_time = self.when == HistoryWhen::AllTime;
        let subject_all_time = all_time.then(|| self.what.subject().cloned()).flatten();
        let year_key = match self.when {
            HistoryWhen::Year(year) => Some(YearKey::of(&self.what, year)),
            HistoryWhen::AllTime | HistoryWhen::Month(_, _) | HistoryWhen::Day(_) => None,
        };
        let owned_by_river = all_time || year_key.is_some();
        let fresh_river_span = (!refresh_span)
            .then(|| {
                if let Some(sub) = subject_all_time.as_ref() {
                    self.find_fresh_subject_span(sub)
                } else if let Some(key) = year_key.as_ref() {
                    self.find_fresh_year_span(&self.what, key.year)
                } else {
                    None
                }
            })
            .flatten();
        let display_river_span = if let Some(sub) = subject_all_time.as_ref() {
            self.find_subject_span(sub)
        } else if let Some(key) = year_key.as_ref() {
            self.find_year_span(&self.what, key.year)
        } else {
            None
        };
        let span_in_flight =
            !owned_by_river && !refresh_span && self.reading_span_for(&self.what, self.when);
        let same_scope_span = if owned_by_river || refresh_span {
            None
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
            match &mut next.span {
                Slot::Failed(SpanError::Problem(problem)) => problem.retrying = true,
                Slot::Failed(SpanError::NotFound) => next.span = Slot::Loading,
                Slot::Loading | Slot::Ready(_) => {}
            }
            next.artists.clear_failed();
            next.albums.clear_failed();
            next.songs.clear_failed();
            next
        } else {
            ViewSnapshot::loading(self.what.clone(), self.when, self.sort)
        };
        if let Some(span) = &display_river_span {
            next.span = Slot::Ready((**span).clone());
        } else if all_time && subject_all_time.is_none() {
            if !refresh_span {
                if let Some(stream) = &self.stream {
                    next.span = Slot::Ready(stream.span.clone());
                } else if let Some(problem) = self.all_river.problem_for(&()) {
                    next.span = Slot::Failed(SpanError::Problem(problem.clone()));
                }
            }
        } else if let Some(span) = same_scope_span {
            next.span = Slot::Ready(span);
            if !span_in_flight {
                self.invalidate_span_read();
            }
        }
        let need_span = !owned_by_river
            && (refresh_span || (!matches!(next.span, Slot::Ready(_)) && !span_in_flight));
        let next = Arc::new(next);
        self.view = Some(Arc::clone(&next));
        if all_time {
            self.invalidate_span_read();
            if let Some(sub) = subject_all_time {
                if fresh_river_span.is_none() && !self.subject_river.is_reading_key(&sub) {
                    self.load_subject_stream(sub, cx);
                }
            } else if (refresh_span || (!next.span.is_ready() && !self.all_river.has_problem()))
                && !self.all_river.is_reading()
            {
                self.load_stream(cx);
            }
        } else if let Some(key) = year_key {
            self.invalidate_span_read();
            if fresh_river_span.is_none() && !self.year_river.is_reading_key(&key) {
                self.load_year_span(key, cx);
            }
        } else if need_span {
            self.load_span(cx);
        }
        for &kind in self.what.kind().list_kinds() {
            let limit = self.expanded.limit(kind);
            self.load_list(kind, limit, ReadKind::Refresh(limit), cx);
        }
        if !self.reading_any_view() {
            self.store_cached(next);
            self.promote_pending_scroll(cx);
        }
    }

    fn current_scope(&self) -> ReadScope {
        ReadScope {
            epoch: self.view_epoch,
            what: self.what.clone(),
            when: self.when,
            sort: self.sort,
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
        let layers = match what.subject() {
            None if matches!(when, HistoryWhen::AllTime | HistoryWhen::Month(_, _)) => {
                Some(SpanLayers::ArtistFirstPlayedYear)
            }
            Some(HistorySubject::Artist { .. }) => Some(SpanLayers::Albums),
            _ => None,
        };
        let params = HistorySpanParams {
            scope: when.scope(what.subject()),
            by: when.span_granularity(),
            top: None,
            layers,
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
        answer: Result<HistorySpan, RpcFailure>,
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
                if let (Some(sub), Some(about)) = (req.what.subject(), &span.about) {
                    self.apply_about(sub, about);
                }
                if self.widen_on_empty
                    && req.what.subject().is_some()
                    && span.plays == 0
                    && let Some(wider) = req.when.wider()
                {
                    self.when = wider;
                    if self.when == HistoryWhen::AllTime {
                        self.widen_on_empty = false;
                    } else {
                        self.widen_cached();
                    }
                    self.aim_river(self.when);
                    cx.emit(HistoryEvent::Sync(self.visit(cx)));
                    self.resync(cx);
                    cx.notify();
                    return;
                }
                self.widen_on_empty = false;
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
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::NotFound) => self.handle_subject_not_found(&req.what),
            Err(RpcFailure::Other(detail)) => {
                self.widen_on_empty = false;
                self.pending_scroll = None;
                let now = crate::away::now_ms();
                let mut next = self.editable_view(&req);
                let prev = next.span.failed().and_then(SpanError::problem);
                let problem = Problem::after(prev, detail, now);
                next.span = Slot::Failed(SpanError::Problem(problem));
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
        let req = self.current_scope();
        let params = HeardListParams {
            order: Some(req.sort.heard_order()),
            limit: Some(limit),
            offset: None,
            scope: req.when.scope(req.what.subject()),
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
        answer: Result<ListResult, RpcFailure>,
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
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::NotFound) => self.handle_subject_not_found(&req.what),
            Err(RpcFailure::Other(_)) => {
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

    fn day_content_height(&self) -> f32 {
        let pinned_h = day_pinned_height(self.last_width);
        pinned_h + self.feed.total_height + day_bottom_pad(self.last_viewport, pinned_h)
    }

    fn rebuild_feed_layout(&mut self) {
        let narrow = self.last_width < NARROW_CHIPS;
        let hour12 = self.hour12;
        let feed_subject = self.feed.what.subject();
        let day_counts: Vec<(CalendarDate, u64)> = self
            .year_spans
            .iter()
            .filter(|(k, _, _)| k.subject.as_ref() == feed_subject)
            .flat_map(|(_, span, _)| {
                span.buckets
                    .iter()
                    .filter_map(|b| CalendarDate::parse_ymd(&b.period).map(|d| (d, b.plays)))
            })
            .collect();
        self.feed.rebuild_layout(narrow, hour12, |d| {
            day_counts
                .iter()
                .rev()
                .find(|(cd, _)| *cd == d)
                .map(|(_, plays)| *plays)
        });
    }

    fn preserve_feed_anchor(
        &mut self,
        anchor: Option<FeedAnchor>,
        old_top: f32,
        cx: &mut Context<Self>,
    ) -> f32 {
        let new_top = anchor
            .and_then(|a| self.feed.offset_of(&a.key).map(|y| (y - a.offset).max(0.)))
            .unwrap_or(old_top);
        let dy = new_top - old_top;
        let content_h = self.day_content_height();
        self.scroll
            .update(cx, |s, _| s.adjust_content(dy, content_h));
        self.scroll.read(cx).top()
    }

    pub(super) fn latest_for_current(&self) -> Option<Arc<HistorySessions>> {
        find_cached_span(&self.latest_cache, &self.what)
    }

    fn has_fresh_latest(&self) -> bool {
        find_fresh_cached_span(&self.latest_cache, &self.what, self.reload_gen).is_some()
    }

    pub(super) fn latest_problem(&self) -> Option<&Problem> {
        self.latest_reads.problem_for(&self.what)
    }

    pub(super) fn latest_loading(&self) -> bool {
        self.latest_reads.is_reading_key(&self.what)
    }

    fn store_latest(&mut self, what: HistoryWhat, sessions: Arc<HistorySessions>) {
        store_cached_span(
            &mut self.latest_cache,
            what,
            sessions,
            self.reload_gen,
            MAX_LATEST_CACHE,
        );
    }

    fn sync_latest(&mut self, retry_failed: bool, cx: &mut Context<Self>) {
        if self.when != HistoryWhen::AllTime || self.hub_too_old {
            self.latest_reads.cancel();
            return;
        }
        if self.has_fresh_latest() {
            self.latest_reads.cancel();
            self.latest_reads.clear_problem(&self.what);
            return;
        }
        if self.latest_reads.is_reading_key(&self.what)
            || (!retry_failed && self.latest_reads.problem_for(&self.what).is_some())
        {
            return;
        }
        if !self.unheld && !self.freshness.is_stale() && self.net.is_some() {
            self.load_latest(self.what.clone(), cx);
        }
    }

    fn load_latest(&mut self, what: HistoryWhat, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        let Some(net) = self.net.clone() else { return };
        let (epoch, notified) = self.latest_reads.begin(&what);
        if notified {
            cx.notify();
        }
        let params = HistorySessionsParams {
            scope: what.subject().cloned().map(|subject| HistoryScope {
                subject: Some(subject),
                ..HistoryScope::default()
            }),
            around_play_id: None,
            before: None,
            after: None,
            limit: Some(LATEST_SESSIONS),
        };
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<HistorySessionsCall>(&params).await });
        let req_what = what.clone();
        let task = cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(read.await);
            let _ = this.update(cx, |page, cx| {
                page.finish_latest(epoch, req_what, answer, cx);
            });
        });
        self.latest_reads.start(what, task);
    }

    fn finish_latest(
        &mut self,
        epoch: u64,
        what: HistoryWhat,
        answer: Result<HistorySessions, RpcFailure>,
        cx: &mut Context<Self>,
    ) {
        if !self.latest_reads.finish(epoch) {
            return;
        }
        match answer {
            Ok(sessions) => {
                self.revision = self.revision.max(sessions.library_revision);
                self.unheld = false;
                self.latest_reads.clear_problem(&what);
                self.store_latest(what, Arc::new(sessions));
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::NotFound) => {
                self.latest_reads.clear_problem(&what);
                self.store_latest(
                    what,
                    Arc::new(HistorySessions {
                        sessions: Vec::new(),
                        older: None,
                        newer: None,
                        library_revision: self.revision,
                    }),
                );
            }
            Err(RpcFailure::Other(detail)) => {
                let now = crate::away::now_ms();
                self.latest_reads.fail(what, detail, now);
            }
        }
        cx.notify();
    }

    pub(super) fn retry_latest(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old || self.when != HistoryWhen::AllTime {
            return;
        }
        self.load_latest(self.what.clone(), cx);
        cx.notify();
    }

    fn start_feed(
        &mut self,
        target: FeedTarget,
        anchor: Option<FeedAnchor>,
        mark: Option<PlayId>,
        cx: &mut Context<Self>,
    ) {
        self.pending_scroll = None;
        self.pending_feed_anchor = anchor;
        self.feed.reset();
        self.scroll
            .update(cx, |s, _| s.set_top_with_height(0., self.last_viewport));
        self.feed.what = self.what.clone();
        self.feed.marked_play = mark;
        self.feed.target = Some(target.clone());
        if !self.hub_too_old && !self.unheld && !self.freshness.is_stale() && self.net.is_some() {
            self.load_feed_initial(target, cx);
        }
    }

    fn load_feed_initial(&mut self, target: FeedTarget, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        let Some(net) = self.net.clone() else { return };
        let feed_epoch = self.feed.epoch;
        let (read_epoch, notified) = self.feed.initial.begin(&());
        if notified {
            cx.notify();
        }
        let subject = self.what.subject().cloned();
        let subject_scope = subject.clone().map(|s| HistoryScope {
            subject: Some(s),
            ..HistoryScope::default()
        });
        let params = match &target {
            FeedTarget::Date { date, .. } => HistorySessionsParams {
                scope: Some(flow::day_scope(*date, subject)),
                around_play_id: None,
                before: None,
                after: None,
                limit: Some(FEED_PAGE_SESSIONS),
            },
            FeedTarget::AroundPlay { play_id, .. } => HistorySessionsParams {
                scope: subject_scope,
                around_play_id: Some(*play_id),
                before: None,
                after: None,
                limit: Some(FEED_PAGE_SESSIONS),
            },
            FeedTarget::Nearest { cursor, older, .. } => HistorySessionsParams {
                scope: subject_scope,
                around_play_id: None,
                before: (*older).then_some(*cursor),
                after: (!*older).then_some(*cursor),
                limit: Some(FEED_PAGE_SESSIONS),
            },
        };
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<HistorySessionsCall>(&params).await });
        let task = cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(read.await);
            let _ = this.update(cx, |page, cx| {
                page.finish_feed_initial(feed_epoch, read_epoch, target, answer, cx);
            });
        });
        self.feed.initial.start((), task);
    }

    fn finish_feed_initial(
        &mut self,
        feed_epoch: u64,
        read_epoch: u64,
        target: FeedTarget,
        answer: Result<HistorySessions, RpcFailure>,
        cx: &mut Context<Self>,
    ) {
        if self.feed.epoch != feed_epoch || !self.feed.initial.finish(read_epoch) {
            return;
        }
        if !matches!(self.when, HistoryWhen::Day(_)) {
            return;
        }
        match answer {
            Ok(resp) => {
                self.revision = self.revision.max(resp.library_revision);
                self.unheld = false;
                self.feed.initial.clear_problem(&());
                let sessions: Vec<FeedSession> = resp
                    .sessions
                    .into_iter()
                    .filter_map(FeedSession::from_wire)
                    .collect();
                if sessions.is_empty()
                    && let FeedTarget::Date {
                        date,
                        nearest_if_empty: true,
                        anchor_ms,
                    } = target
                    && let Some((cursor, older)) =
                        pick_nearest_cursor(resp.older, resp.newer, anchor_ms)
                {
                    self.pending_feed_anchor = None;
                    self.feed.marked_play = None;
                    let nearest = FeedTarget::Nearest {
                        cursor,
                        older,
                        fallback_date: date,
                    };
                    self.feed.target = Some(nearest.clone());
                    self.load_feed_initial(nearest, cx);
                    return;
                }
                let scoped = self.feed.what != HistoryWhat::All;
                let nearest_date = if let FeedTarget::Nearest { older, .. } = target {
                    let picked = if older {
                        sessions.last()
                    } else {
                        sessions.first()
                    };
                    picked.and_then(|s| s.filed_date_for(scoped))
                } else {
                    None
                };
                self.feed
                    .set_initial_page(target.clone(), sessions, resp.older, resp.newer);
                self.rebuild_feed_layout();
                let needs_seek = match &target {
                    FeedTarget::AroundPlay { play_id, .. } => self
                        .feed
                        .offset_of(&FeedAnchorKey::Play(*play_id))
                        .is_none(),
                    FeedTarget::Date { date, .. } => {
                        !self.feed.pages.is_empty()
                            && self.feed.landing_offset_for_date(*date).is_none()
                    }
                    FeedTarget::Nearest { .. } => false,
                };
                if needs_seek {
                    if let Some((session_key, gap)) = self.feed.seek_gap_for(&target) {
                        self.seek_in_session_gap(target, session_key, gap, 0, None, cx);
                        return;
                    }
                    if matches!(target, FeedTarget::AroundPlay { .. }) {
                        cx.emit(HistoryEvent::Notice(SEEK_FAILED_NOTICE));
                    }
                }
                self.settle_feed_initial(target, nearest_date, None, cx);
            }
            Err(RpcFailure::NotFound) => {
                if let FeedTarget::AroundPlay {
                    fallback_date,
                    nearest_if_empty,
                    anchor_ms,
                    ..
                } = target
                {
                    self.pending_feed_anchor = None;
                    self.feed.marked_play = None;
                    let fallback = FeedTarget::Date {
                        date: fallback_date,
                        nearest_if_empty,
                        anchor_ms: anchor_ms.or_else(|| fallback_date.noon_utc_ms()),
                    };
                    self.feed.target = Some(fallback.clone());
                    self.load_feed_initial(fallback, cx);
                    return;
                }
                self.pending_feed_anchor = None;
                if self.what.subject().is_some() {
                    let dead = self.what.clone();
                    self.handle_subject_not_found(&dead);
                } else {
                    let now = crate::away::now_ms();
                    self.feed.initial.fail((), "Not found".to_owned(), now);
                    if !self.feed.is_empty() {
                        self.feed.settled = true;
                    }
                }
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::Other(detail)) => {
                self.pending_feed_anchor = None;
                let now = crate::away::now_ms();
                self.feed.initial.fail((), detail, now);
                if !self.feed.is_empty() {
                    self.feed.settled = true;
                }
            }
        }
        cx.notify();
    }

    fn seek_in_session_gap(
        &mut self,
        target: FeedTarget,
        session_key: PlayId,
        gap: GapTarget,
        step: usize,
        stay_top: Option<f32>,
        cx: &mut Context<Self>,
    ) {
        if step >= MAX_SEEK_PAGES || self.hub_too_old {
            if matches!(target, FeedTarget::AroundPlay { .. }) {
                cx.emit(HistoryEvent::Notice(SEEK_FAILED_NOTICE));
            }
            self.settle_feed_initial(target, None, stay_top, cx);
            cx.notify();
            return;
        }
        let Some(net) = self.net.clone() else {
            self.settle_feed_initial(target, None, stay_top, cx);
            cx.notify();
            return;
        };
        let subject = self.what.subject().cloned();
        let Some((params, sent_anchor)) = self
            .feed
            .session(session_key)
            .and_then(|fs| fs.expand_params(gap, subject, self.feed.expand_limit))
        else {
            if matches!(target, FeedTarget::AroundPlay { .. }) {
                cx.emit(HistoryEvent::Notice(SEEK_FAILED_NOTICE));
            }
            self.settle_feed_initial(target, None, stay_top, cx);
            cx.notify();
            return;
        };
        if let Some(fs) = self.feed.session_mut(session_key) {
            fs.mark_opened(gap);
        }
        let feed_epoch = self.feed.epoch;
        let (read_epoch, _) = self.feed.initial.begin(&());
        let seek = SeekStep {
            target,
            session_key,
            gap,
            sent_anchor,
            step,
            stay_top,
        };
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<HistorySessionCall>(&params).await });
        let task = cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(read.await);
            let _ = this.update(cx, |page, cx| {
                page.finish_seek_in_session_gap(feed_epoch, read_epoch, seek, answer, cx);
            });
        });
        self.feed.initial.start((), task);
    }

    fn finish_seek_in_session_gap(
        &mut self,
        feed_epoch: u64,
        read_epoch: u64,
        seek: SeekStep,
        answer: Result<HistorySessionPage, RpcFailure>,
        cx: &mut Context<Self>,
    ) {
        if self.feed.epoch != feed_epoch || !self.feed.initial.finish(read_epoch) {
            return;
        }
        if !matches!(self.when, HistoryWhen::Day(_)) {
            return;
        }
        match answer {
            Ok(page) => {
                self.revision = self.revision.max(page.library_revision);
                let applied = self
                    .feed
                    .session_mut(seek.session_key)
                    .map(|fs| fs.apply_page(seek.gap, seek.sent_anchor, page));
                self.rebuild_feed_layout();
                let found = match &seek.target {
                    FeedTarget::AroundPlay { play_id, .. } => self
                        .feed
                        .offset_of(&FeedAnchorKey::Play(*play_id))
                        .is_some(),
                    FeedTarget::Date { date, .. } => {
                        self.feed.landing_offset_for_date(*date).is_some()
                    }
                    FeedTarget::Nearest { .. } => true,
                };
                if !found
                    && applied == Some(ApplyOutcome::Applied)
                    && seek.step + 1 < MAX_SEEK_PAGES
                    && let Some((next_key, next_gap)) = self.feed.seek_gap_for(&seek.target)
                {
                    self.seek_in_session_gap(
                        seek.target,
                        next_key,
                        next_gap,
                        seek.step + 1,
                        seek.stay_top,
                        cx,
                    );
                    return;
                }
                if !found && matches!(seek.target, FeedTarget::AroundPlay { .. }) {
                    cx.emit(HistoryEvent::Notice(SEEK_FAILED_NOTICE));
                }
                self.settle_feed_initial(seek.target, None, seek.stay_top, cx);
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(_) => {
                if matches!(seek.target, FeedTarget::AroundPlay { .. }) {
                    cx.emit(HistoryEvent::Notice(SEEK_FAILED_NOTICE));
                }
                self.settle_feed_initial(seek.target, None, seek.stay_top, cx);
            }
        }
        cx.notify();
    }

    fn settle_feed_initial(
        &mut self,
        target: FeedTarget,
        nearest_date: Option<CalendarDate>,
        stay_top: Option<f32>,
        cx: &mut Context<Self>,
    ) {
        let anchor = self.pending_feed_anchor.take();
        let fallback_session = match &target {
            FeedTarget::AroundPlay { session_key, .. } => *session_key,
            FeedTarget::Date { .. } | FeedTarget::Nearest { .. } => None,
        };
        let viewport = self.last_viewport;
        let land_date = nearest_date.unwrap_or_else(|| target.date());
        let compute_top = |feed: &DayFeed| {
            anchor
                .as_ref()
                .and_then(|a| feed.offset_of(&a.key).map(|y| (y - a.offset).max(0.)))
                .or_else(|| {
                    stay_top.filter(|_| !feed.is_empty()).map(|top| {
                        let max_top = (feed.total_height - viewport).max(0.);
                        top.clamp(0., max_top)
                    })
                })
                .or_else(|| {
                    fallback_session.and_then(|sk| feed.offset_of(&FeedAnchorKey::Session(sk)))
                })
                .or_else(|| {
                    if let FeedTarget::Nearest { older: true, .. } = target {
                        feed.pages
                            .back()
                            .and_then(|p| p.sessions.last())
                            .and_then(|s| feed.offset_of(&FeedAnchorKey::Session(s.key)))
                    } else {
                        None
                    }
                })
                .or_else(|| feed.landing_offset_for_date(land_date))
                .unwrap_or(0.)
        };
        let mut target_top = compute_top(&self.feed);
        if self.feed.trim_distant(target_top, self.last_viewport) {
            self.rebuild_feed_layout();
            target_top = compute_top(&self.feed);
        }
        let content_h = self.day_content_height();
        self.scroll
            .update(cx, |s, _| s.set_top_with_height(target_top, content_h));
        self.feed.settled = true;
        let sync_date = nearest_date.or_else(|| {
            matches!(target, FeedTarget::AroundPlay { .. })
                .then(|| self.feed.reading_state(target_top).0)
                .flatten()
        });
        if let Some(date) = sync_date
            && self.when != HistoryWhen::Day(date)
        {
            let prev_year = self.when.year();
            self.when = HistoryWhen::Day(date);
            if prev_year != Some(date.year) {
                self.aim_river(self.when);
                self.sync_year_span(cx);
            }
            cx.emit(HistoryEvent::Sync(self.visit(cx)));
        }
        self.maybe_prefetch_feed(target_top, self.last_viewport, false, cx);
    }

    fn refresh_feed_in_place(
        &mut self,
        kind: ReloadKind,
        date: CalendarDate,
        cx: &mut Context<Self>,
    ) {
        if self.hub_too_old || self.net.is_none() {
            return;
        }
        // Cancel any in-flight edge reads so older/newer pages from before the
        // refresh can never race or interleave with refreshed pages.
        self.feed.older_read.cancel();
        self.feed.newer_read.cancel();
        let query = if self.feed.newer_cursor().is_none() {
            RefreshQuery::Newest
        } else {
            let live_anchor = self.feed.capture_anchor(self.scroll.read(cx).top());
            match live_anchor.as_ref().map(|a| &a.key) {
                Some(FeedAnchorKey::Play(pid) | FeedAnchorKey::Session(pid)) => {
                    RefreshQuery::AroundPlay(*pid)
                }
                _ => RefreshQuery::Date(date),
            }
        };
        let state = RefreshState {
            kind,
            date,
            query,
            walk_older: None,
            walk_newer: None,
            steps: 0,
            retried: false,
        };
        self.send_feed_refresh(state, cx);
    }

    fn send_feed_refresh(&mut self, state: RefreshState, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        let Some(net) = self.net.clone() else { return };
        let feed_epoch = self.feed.epoch;
        let (read_epoch, _) = self.feed.refresh_read.begin(&());
        let subject = self.what.subject().cloned();
        let mut params = HistorySessionsParams {
            scope: subject.clone().map(|s| HistoryScope {
                subject: Some(s),
                ..HistoryScope::default()
            }),
            around_play_id: None,
            before: None,
            after: None,
            limit: Some(FEED_PAGE_SESSIONS),
        };
        match state.query {
            RefreshQuery::Newest => {}
            RefreshQuery::AroundPlay(pid) => params.around_play_id = Some(pid),
            RefreshQuery::Date(date) => params.scope = Some(flow::day_scope(date, subject)),
            RefreshQuery::Before(c) => params.before = Some(c),
            RefreshQuery::After(c) => params.after = Some(c),
        }
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<HistorySessionsCall>(&params).await });
        let task = cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(read.await);
            let _ = this.update(cx, |page, cx| {
                page.finish_feed_refresh(feed_epoch, read_epoch, state, answer, cx);
            });
        });
        self.feed.refresh_read.start((), task);
    }

    fn finish_feed_refresh(
        &mut self,
        feed_epoch: u64,
        read_epoch: u64,
        mut state: RefreshState,
        answer: Result<HistorySessions, RpcFailure>,
        cx: &mut Context<Self>,
    ) {
        if self.feed.epoch != feed_epoch || !self.feed.refresh_read.finish(read_epoch) {
            return;
        }
        if !matches!(self.when, HistoryWhen::Day(_)) {
            return;
        }
        match answer {
            Ok(resp) => {
                self.revision = self.revision.max(resp.library_revision);
                self.unheld = false;
                self.feed.refresh_read.clear_problem(&());
                // Capture the live anchor on arrival so scrolling while the
                // reload was in flight is never undone.
                let old_top = self.scroll.read(cx).top();
                let anchor = self.feed.capture_anchor(old_top);
                let sessions: Vec<FeedSession> = resp
                    .sessions
                    .into_iter()
                    .filter_map(FeedSession::from_wire)
                    .collect();
                let metadata_changed = state.kind == ReloadKind::Full;
                let outcome = self.feed.apply_refresh_page(
                    state.query,
                    sessions,
                    resp.older,
                    resp.newer,
                    metadata_changed,
                    state.date,
                );
                if outcome.disjoint {
                    let target = target_from_anchor(anchor.as_ref(), state.date);
                    let mark = self.feed.marked_play;
                    self.start_feed(target, anchor, mark, cx);
                    cx.notify();
                    return;
                }
                self.rebuild_feed_layout();
                let current_top = self.preserve_feed_anchor(anchor.clone(), old_top, cx);

                state.steps += 1;
                state.retried = false;
                let max_steps = self.feed.max_pages.saturating_add(2);
                match state.query {
                    RefreshQuery::Newest | RefreshQuery::AroundPlay(_) | RefreshQuery::Date(_) => {
                        state.walk_older = outcome.has_before.then_some(resp.older).flatten();
                        state.walk_newer = outcome.has_after.then_some(resp.newer).flatten();
                    }
                    RefreshQuery::Before(_) => {
                        state.walk_older = outcome.has_before.then_some(resp.older).flatten();
                    }
                    RefreshQuery::After(_) => {
                        state.walk_newer = outcome.has_after.then_some(resp.newer).flatten();
                    }
                }

                if state.steps < max_steps {
                    if let Some(older) = state.walk_older.take() {
                        state.query = RefreshQuery::Before(older);
                        self.send_feed_refresh(state, cx);
                        cx.notify();
                        return;
                    }
                    if let Some(newer) = state.walk_newer.take() {
                        state.query = RefreshQuery::After(newer);
                        self.send_feed_refresh(state, cx);
                        cx.notify();
                        return;
                    }
                } else {
                    if let Some(older) = state.walk_older.take() {
                        self.feed.drop_beyond_cursor(FeedDir::Older, older);
                        self.rebuild_feed_layout();
                    }
                    if let Some(newer) = state.walk_newer.take() {
                        self.feed.drop_beyond_cursor(FeedDir::Newer, newer);
                        self.rebuild_feed_layout();
                    }
                }

                if self.feed.trim_distant(current_top, self.last_viewport) {
                    self.rebuild_feed_layout();
                }
                let final_top = self.preserve_feed_anchor(anchor.clone(), current_top, cx);

                // If the reading play was in a replaced session and is now hidden
                // inside an unexpanded gap, seek back to it in place.
                if let Some(ref a) = anchor
                    && let FeedAnchorKey::Play(play_id) = a.key
                    && self.feed.offset_of(&FeedAnchorKey::Play(play_id)).is_none()
                {
                    let seek_target = FeedTarget::AroundPlay {
                        play_id,
                        fallback_date: state.date,
                        session_key: a.session_key,
                        nearest_if_empty: false,
                        anchor_ms: a.play_ms,
                    };
                    if let Some((session_key, gap)) = self.feed.seek_gap_for(&seek_target) {
                        self.pending_feed_anchor = Some(a.clone());
                        self.feed.target = Some(seek_target.clone());
                        self.feed.settled = false;
                        self.seek_in_session_gap(
                            seek_target,
                            session_key,
                            gap,
                            0,
                            Some(final_top),
                            cx,
                        );
                        cx.notify();
                        return;
                    }
                }
                self.maybe_prefetch_feed(final_top, self.last_viewport, false, cx);
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::NotFound) => {
                if matches!(state.query, RefreshQuery::AroundPlay(_)) {
                    state.query = RefreshQuery::Date(state.date);
                    state.retried = false;
                    self.send_feed_refresh(state, cx);
                } else if self.what.subject().is_some() {
                    let dead = self.what.clone();
                    self.handle_subject_not_found(&dead);
                }
            }
            Err(RpcFailure::Other(_)) => {
                if !state.retried {
                    state.retried = true;
                    self.send_feed_refresh(state, cx);
                }
                // After one retry, leave the populated feed intact and show
                // nothing alarming.
            }
        }
        cx.notify();
    }

    pub(super) fn retry_feed_initial(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        let HistoryWhen::Day(date) = self.when else {
            return;
        };
        let target = self
            .feed
            .target
            .clone()
            .unwrap_or_else(|| target_from_anchor(self.pending_feed_anchor.as_ref(), date));
        self.load_feed_initial(target, cx);
        cx.notify();
    }

    fn load_feed_edge(&mut self, dir: FeedDir, cx: &mut Context<Self>) {
        if self.hub_too_old || self.unheld || self.freshness.is_stale() {
            return;
        }
        let Some(net) = self.net.clone() else { return };
        let cursor = match dir {
            FeedDir::Older => self.feed.older_cursor(),
            FeedDir::Newer => self.feed.newer_cursor(),
        };
        let Some(cursor) = cursor else { return };
        let already = match dir {
            FeedDir::Older => self.feed.older_read.is_reading_key(&cursor),
            FeedDir::Newer => self.feed.newer_read.is_reading_key(&cursor),
        };
        if already {
            return;
        }
        let old_top = self.scroll.read(cx).top();
        let anchor = self.feed.capture_anchor(old_top);
        let feed_epoch = self.feed.epoch;
        let (read_epoch, _) = match dir {
            FeedDir::Older => self.feed.older_read.begin(&cursor),
            FeedDir::Newer => self.feed.newer_read.begin(&cursor),
        };
        let params = HistorySessionsParams {
            scope: self.what.subject().cloned().map(|subject| HistoryScope {
                subject: Some(subject),
                ..HistoryScope::default()
            }),
            around_play_id: None,
            before: (dir == FeedDir::Older).then_some(cursor),
            after: (dir == FeedDir::Newer).then_some(cursor),
            limit: Some(FEED_PAGE_SESSIONS),
        };
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<HistorySessionsCall>(&params).await });
        let task = cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(read.await);
            let _ = this.update(cx, |page, cx| {
                page.finish_feed_edge(feed_epoch, read_epoch, dir, cursor, answer, cx);
            });
        });
        match dir {
            FeedDir::Older => self.feed.older_read.start(cursor, task),
            FeedDir::Newer => self.feed.newer_read.start(cursor, task),
        }
        self.rebuild_feed_layout();
        self.preserve_feed_anchor(anchor, old_top, cx);
    }

    fn finish_feed_edge(
        &mut self,
        feed_epoch: u64,
        read_epoch: u64,
        dir: FeedDir,
        cursor: PlayCursor,
        answer: Result<HistorySessions, RpcFailure>,
        cx: &mut Context<Self>,
    ) {
        if self.feed.epoch != feed_epoch {
            return;
        }
        let matched = match dir {
            FeedDir::Older => self.feed.older_read.finish(read_epoch),
            FeedDir::Newer => self.feed.newer_read.finish(read_epoch),
        };
        if !matched || !matches!(self.when, HistoryWhen::Day(_)) {
            return;
        }
        let old_top = self.scroll.read(cx).top();
        let anchor = self.feed.capture_anchor(old_top);
        match answer {
            Ok(resp) => {
                self.revision = self.revision.max(resp.library_revision);
                match dir {
                    FeedDir::Older => self.feed.older_read.clear_problem(&cursor),
                    FeedDir::Newer => self.feed.newer_read.clear_problem(&cursor),
                }
                let sessions: Vec<FeedSession> = resp
                    .sessions
                    .into_iter()
                    .filter_map(FeedSession::from_wire)
                    .collect();
                self.feed
                    .insert_edge_page(dir, sessions, resp.older, resp.newer);
                self.rebuild_feed_layout();
                let mid_top = anchor
                    .as_ref()
                    .and_then(|a| self.feed.offset_of(&a.key).map(|y| (y - a.offset).max(0.)))
                    .unwrap_or(old_top);
                if self.feed.trim_distant(mid_top, self.last_viewport) {
                    self.rebuild_feed_layout();
                }
                let final_top = self.preserve_feed_anchor(anchor, old_top, cx);
                self.maybe_prefetch_feed(final_top, self.last_viewport, false, cx);
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::Other(detail)) => {
                let now = crate::away::now_ms();
                match dir {
                    FeedDir::Older => {
                        self.feed.older_read.fail(cursor, detail, now);
                    }
                    FeedDir::Newer => {
                        self.feed.newer_read.fail(cursor, detail, now);
                    }
                }
                self.rebuild_feed_layout();
                self.preserve_feed_anchor(anchor, old_top, cx);
            }
            Err(RpcFailure::NotFound) => {
                let now = crate::away::now_ms();
                match dir {
                    FeedDir::Older => {
                        self.feed
                            .older_read
                            .fail(cursor, "Not found".to_owned(), now);
                    }
                    FeedDir::Newer => {
                        self.feed
                            .newer_read
                            .fail(cursor, "Not found".to_owned(), now);
                    }
                }
                self.rebuild_feed_layout();
                self.preserve_feed_anchor(anchor, old_top, cx);
            }
        }
        cx.notify();
    }

    fn retry_feed_edge(&mut self, dir: FeedDir, cx: &mut Context<Self>) {
        if self.hub_too_old {
            return;
        }
        self.load_feed_edge(dir, cx);
        cx.notify();
    }

    fn maybe_prefetch_feed(
        &mut self,
        scroll_top: f32,
        viewport: f32,
        allow_session_prefetch: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.feed.settled || self.hub_too_old || self.unheld || self.freshness.is_stale() {
            return;
        }
        if scroll_top < PREFETCH_MARGIN
            && let Some(cursor) = self.feed.older_cursor()
            && !self.feed.older_read.is_reading_key(&cursor)
            && self.feed.older_read.problem_for(&cursor).is_none()
        {
            self.load_feed_edge(FeedDir::Older, cx);
        }
        let scroll_top = self.scroll.read(cx).top();
        let remaining = self.feed.total_height - (scroll_top + viewport);
        if remaining < PREFETCH_MARGIN
            && let Some(cursor) = self.feed.newer_cursor()
            && !self.feed.newer_read.is_reading_key(&cursor)
            && self.feed.newer_read.problem_for(&cursor).is_none()
        {
            self.load_feed_edge(FeedDir::Newer, cx);
        }
        if allow_session_prefetch {
            let scroll_top = self.scroll.read(cx).top();
            let lo = (scroll_top - PREFETCH_MARGIN).max(0.);
            let hi = scroll_top + viewport + PREFETCH_MARGIN;
            let to_expand: Vec<(PlayId, GapTarget)> = self
                .feed
                .items
                .iter()
                .enumerate()
                .filter_map(|(idx, item)| {
                    let FeedItem::MoreRow {
                        session_key,
                        target,
                        loading: false,
                        error: None,
                        ..
                    } = *item
                    else {
                        return None;
                    };
                    let top = self.feed.offsets.get(idx).copied().unwrap_or(0.);
                    let bottom = self.feed.offsets.get(idx + 1).copied().unwrap_or(top);
                    let target = match target {
                        GapTarget::Middle { left, right, .. } => {
                            let row_mid = 0.5 * (top + bottom);
                            let view_mid = scroll_top + 0.5 * viewport;
                            let side = if row_mid < view_mid {
                                feed::MiddleSide::BeforeRight
                            } else {
                                feed::MiddleSide::AfterLeft
                            };
                            GapTarget::Middle { left, right, side }
                        }
                        other => other,
                    };
                    (bottom >= lo
                        && top <= hi
                        && self
                            .feed
                            .session(session_key)
                            .is_some_and(|fs| fs.is_opened(target)))
                    .then_some((session_key, target))
                })
                .collect();
            for (key, target) in to_expand {
                self.expand_session(key, target, cx);
            }
        }
    }

    fn follow_feed_scroll(&mut self, cx: &mut Context<Self>) {
        let HistoryWhen::Day(current_date) = self.when else {
            return;
        };
        if !self.feed.settled {
            return;
        }
        let scroll_top = self.scroll.read(cx).top();
        let (reading_date, _) = self.feed.reading_state(scroll_top);
        if let Some(date) = reading_date
            && date != current_date
        {
            self.feed.marked_play = None;
            self.when = HistoryWhen::Day(date);
            if date.year != current_date.year {
                self.aim_river(self.when);
                self.sync_year_span(cx);
            }
            cx.emit(HistoryEvent::Sync(self.visit(cx)));
        }
        self.maybe_prefetch_feed(scroll_top, self.last_viewport, true, cx);
    }

    fn expand_session(&mut self, session_key: PlayId, target: GapTarget, cx: &mut Context<Self>) {
        if self.hub_too_old || self.unheld || self.freshness.is_stale() {
            return;
        }
        let Some(net) = self.net.clone() else { return };
        if self.feed.is_expanding(session_key, target) {
            return;
        }
        let subject = self.what.subject().cloned();
        let Some((params, sent_anchor)) = self.feed.session(session_key).and_then(|fs| {
            if !fs.has_more(target) {
                return None;
            }
            fs.expand_params(target, subject, self.feed.expand_limit)
        }) else {
            return;
        };
        let old_top = self.scroll.read(cx).top();
        let anchor = self.feed.capture_anchor(old_top);
        if let Some(fs) = self.feed.session_mut(session_key) {
            fs.mark_opened(target);
            fs.set_expand_retrying(target, true);
        }
        let feed_epoch = self.feed.epoch;
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<HistorySessionCall>(&params).await });
        let task = cx.spawn(async move |this, cx| {
            let answer = flatten_rpc(read.await);
            let _ = this.update(cx, |page, cx| {
                page.finish_expand_session(
                    feed_epoch,
                    session_key,
                    target,
                    sent_anchor,
                    answer,
                    cx,
                );
            });
        });
        self.feed
            .expand_tasks
            .retain(|(k, _)| *k != (session_key, target));
        self.feed.expand_tasks.push(((session_key, target), task));
        self.rebuild_feed_layout();
        self.preserve_feed_anchor(anchor, old_top, cx);
        cx.notify();
    }

    fn finish_expand_session(
        &mut self,
        feed_epoch: u64,
        session_key: PlayId,
        target: GapTarget,
        sent_anchor: Option<PlayId>,
        answer: Result<HistorySessionPage, RpcFailure>,
        cx: &mut Context<Self>,
    ) {
        self.feed
            .expand_tasks
            .retain(|(k, _)| *k != (session_key, target));
        if self.feed.epoch != feed_epoch || !matches!(self.when, HistoryWhen::Day(_)) {
            return;
        }
        let old_top = self.scroll.read(cx).top();
        let anchor = self.feed.capture_anchor(old_top);
        match answer {
            Ok(page) => {
                self.revision = self.revision.max(page.library_revision);
                if let Some(fs) = self.feed.session_mut(session_key) {
                    match fs.apply_page(target, sent_anchor, page) {
                        ApplyOutcome::Applied => {}
                        ApplyOutcome::Stale => {
                            self.rebuild_feed_layout();
                            self.preserve_feed_anchor(anchor, old_top, cx);
                            cx.notify();
                            return;
                        }
                        ApplyOutcome::NoProgress => {
                            let now = crate::away::now_ms();
                            fs.record_expand_error(
                                target,
                                "Could not load more plays.".to_owned(),
                                now,
                            );
                        }
                    }
                }
                self.rebuild_feed_layout();
                let mid_top = anchor
                    .as_ref()
                    .and_then(|a| self.feed.offset_of(&a.key).map(|y| (y - a.offset).max(0.)))
                    .unwrap_or(old_top);
                if self.feed.trim_distant(mid_top, self.last_viewport) {
                    self.rebuild_feed_layout();
                }
                self.preserve_feed_anchor(anchor, old_top, cx);
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(err @ (RpcFailure::Other(_) | RpcFailure::NotFound)) => {
                let detail = match err {
                    RpcFailure::Other(d) => d,
                    _ => "Not found".to_owned(),
                };
                let now = crate::away::now_ms();
                if let Some(fs) = self.feed.session_mut(session_key) {
                    fs.record_expand_error(target, detail, now);
                }
                self.rebuild_feed_layout();
                self.preserve_feed_anchor(anchor, old_top, cx);
            }
        }
        cx.notify();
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
    pub(crate) fn scripted(&mut self, cmd: &str, window: &mut Window, cx: &mut Context<Self>) {
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        match parts.as_slice() {
            ["all"] | ["life"] | ["clear", "time"] => self.choose_when(HistoryWhen::AllTime, cx),
            ["clear", "music"] => self.choose_what(HistoryWhat::All, false, cx),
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
            ["pick", kind, idx] => {
                let Ok(i) = idx.parse::<usize>() else { return };
                let Some(view) = self.view.clone() else {
                    return;
                };
                let chosen = match *kind {
                    "artist" => view
                        .artists
                        .ready()
                        .and_then(|s| s.items.get(i))
                        .and_then(ChosenMusic::from_artist),
                    "album" => view
                        .albums
                        .ready()
                        .and_then(|s| s.items.get(i))
                        .and_then(ChosenMusic::from_album),
                    "song" => {
                        let cur_al = self
                            .what
                            .chosen()
                            .filter(|c| c.kind() == WhatKind::Album)
                            .cloned();
                        view.songs
                            .ready()
                            .and_then(|s| s.items.get(i))
                            .map(|s| ChosenMusic::from_song(s, cur_al.as_deref()))
                    }
                    _ => None,
                };
                if let Some(music) = chosen {
                    self.choose_what(HistoryWhat::Subject(Arc::new(music)), false, cx);
                }
            }
            ["legend", idx] => {
                let Ok(i) = idx.parse::<usize>() else { return };
                let series = self
                    .calendar()
                    .and_then(|cal| cal.layers.get(i))
                    .and_then(|l| l.series.clone());
                if let Some(s) = series {
                    self.choose_legend_series(&s, cx);
                }
            }
            ["crumb", "year"] => {
                if let Some(year) = self.when.year() {
                    self.choose_when(HistoryWhen::Year(year), cx);
                }
            }
            ["crumb", "month"] => {
                if let HistoryWhen::Day(date) = self.when {
                    self.choose_when(HistoryWhen::Month(date.year, date.month), cx);
                }
            }
            ["open-more"] => {
                let target = self.feed.items.iter().find_map(|item| match *item {
                    feed::FeedItem::MoreRow {
                        session_key,
                        target,
                        loading: false,
                        ..
                    } => Some((session_key, target)),
                    _ => None,
                });
                if let Some((key, target)) = target {
                    self.expand_session(key, target, cx);
                }
            }
            ["open-more", dir @ ("before" | "middle" | "after")] => {
                let found = self.feed.items.iter().find_map(|item| match *item {
                    feed::FeedItem::MoreRow {
                        session_key,
                        target,
                        loading: false,
                        ..
                    } => {
                        let ok = matches!(
                            (*dir, target),
                            ("before", GapTarget::Before)
                                | ("middle", GapTarget::Middle { .. })
                                | ("after", GapTarget::After)
                        );
                        ok.then_some((session_key, target))
                    }
                    _ => None,
                });
                if let Some((key, target)) = found {
                    self.expand_session(key, target, cx);
                }
            }
            ["latest-open"] => {
                if let Some(latest) = self.latest_for_current()
                    && let Some((date, pid, session_key, play_ms)) =
                        latest.sessions.iter().rev().find_map(|ses| {
                            let sk = ses
                                .session_start_play_id
                                .or_else(|| ses.plays.first().map(|p| p.play.play.play_id));
                            ses.plays.iter().rev().find_map(|entry| {
                                if self.what != HistoryWhat::All && entry.matched == Some(false) {
                                    return None;
                                }
                                let d = entry
                                    .play
                                    .play
                                    .local_date
                                    .as_deref()
                                    .and_then(CalendarDate::parse_ymd)?;
                                Some((d, entry.play.play.play_id, sk, entry.play.play.played_at_ms))
                            })
                        })
                {
                    self.open_day_at_play(date, pid, session_key, play_ms, cx);
                }
            }
            ["crumb", "artist"] => {
                if let Some(crumb) = self.what.chosen().and_then(|c| c.artist.clone()) {
                    self.choose_crumb(&crumb, cx);
                }
            }
            ["crumb", "album"] => {
                if let Some(crumb) = self.what.chosen().and_then(|c| c.album.clone()) {
                    self.choose_crumb(&crumb, cx);
                }
            }
            ["search", "close"] => {
                self.finder.close_in(window, cx);
                cx.notify();
            }
            ["search", "pick", idx] => {
                if let Ok(i) = idx.parse::<usize>() {
                    self.finder_pick(i, window, cx);
                }
            }
            ["search", rest @ ..] if !rest.is_empty() => {
                let query = rest.join(" ");
                self.finder
                    .script_search(self.net.clone(), query, window, cx);
                cx.notify();
            }
            [when] => {
                if let Some(parsed) = HistoryWhen::parse_scripted(when) {
                    self.choose_when(parsed, cx);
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
        self.last_viewport = viewport;
        self.last_width = width;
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
        let mut day_scroll_top = frame.top;
        let mut reading_head = None;
        if matches!(self.when, HistoryWhen::Day(_)) {
            if !self.feed.is_empty() && (width < NARROW_CHIPS) != self.feed.narrow_layout {
                let anchor = self.feed.capture_anchor(day_scroll_top);
                self.rebuild_feed_layout();
                day_scroll_top = self.preserve_feed_anchor(anchor, day_scroll_top, cx);
            }
            if self.feed.settled {
                reading_head = self.feed.reading_state(day_scroll_top).1;
            }
        }
        animating |= frame.animating;
        let (col_val, m_col) = self.column.step_to(Feel::SMOOTH, still, now);
        let (open_val, m_open) = self.open.step_to(Feel::SMOOTH, still, now);
        animating |= m_col || m_open;

        let cal = self.calendar().cloned();
        let all_cal = self.all_calendar().cloned();
        let view = self.view.clone();
        let is_subject = self.what != HistoryWhat::All;
        let is_day = matches!(self.when, HistoryWhen::Day(_));
        let day_gone = is_day
            && view.as_deref().is_some_and(|v| {
                v.what == self.what
                    && v.when == self.when
                    && matches!(v.span, Slot::Failed(SpanError::NotFound))
            });
        let has_data = cal.is_some()
            || all_cal.is_some()
            || !self.feed.is_empty()
            || view.as_deref().is_some_and(ViewSnapshot::has_data);
        let confirmed_empty = self.unheld
            || (!is_subject
                && !is_day
                && self.stream.is_some()
                && all_cal.is_none()
                && (self.hub_too_old
                    || view
                        .as_deref()
                        .and_then(ViewSnapshot::span_ready)
                        .is_some_and(|s| s.plays == 0)));

        let matching_span = view
            .as_deref()
            .filter(|v| v.what == self.what && v.when == self.when)
            .and_then(ViewSnapshot::span_ready);

        let palette = match &self.what {
            HistoryWhat::All => {
                let band_count = cal
                    .as_ref()
                    .map(|c| c.flow.bands())
                    .or_else(|| matching_span.map(flow::cohort_count))
                    .unwrap_or(1)
                    .max(1);
                RiverPalette::from_accent(theme::acc(), theme::bg(), band_count, theme::dark())
            }
            HistoryWhat::Subject(chosen) => {
                let layers = cal.as_ref().map_or(&[][..], |c| c.layers.as_slice());
                RiverPalette::for_subject(
                    chosen.dominant_color,
                    layers,
                    theme::acc(),
                    theme::bg(),
                    theme::dark(),
                )
            }
        };
        let facts = if self.hub_too_old || day_gone {
            None
        } else if let HistoryWhen::Day(date) = self.when {
            let bucket = self.day_bucket_in_year_span(&self.what, date);
            views::render_day_facts(&self.what, date, bucket, self.hour12, width).or_else(|| {
                self.year_river
                    .is_reading()
                    .then(|| views::render_pending_facts(width))
            })
        } else if let Some(span) = matching_span {
            (has_data || is_subject || self.when != HistoryWhen::AllTime)
                .then(|| views::render_facts(&self.what, self.when, span, cal.as_ref(), width))
        } else if self.reading_current_span()
            && (has_data || is_subject || self.when != HistoryWhen::AllTime)
        {
            Some(views::render_pending_facts(width))
        } else {
            None
        };
        let show_panel =
            !self.hub_too_old && (has_data || is_subject || self.when != HistoryWhen::AllTime);
        let finder_open = self.finder.is_open();
        let panel = if show_panel {
            let narrow = width < NARROW_CHIPS;
            let finder_chip = self.finder.render_chip(is_subject, narrow, window, cx);
            let step_enabled = (self.can_step(-1), self.can_step(1));
            let chips = views::render_chips_panel(
                &self.what,
                self.when,
                step_enabled,
                (finder_chip, finder_open),
                &mut self.thumbs,
                (width, gutter),
                cx,
            );
            if let HistoryWhen::Day(date) = self.when
                && !day_gone
            {
                let pinned_strip = if let Some(year_span) =
                    self.find_year_span(&self.what, date.year)
                {
                    let river_layers = cal.as_ref().map_or(&[][..], |c| c.layers.as_slice());
                    let cohort_years = cal.as_ref().map_or(&[][..], |c| c.cohort_years.as_slice());
                    views::render_month_strip(
                        MonthStripCtx {
                            year: date.year,
                            month: date.month,
                            selected_day: Some(date.day()),
                            head_at: reading_head,
                            pinned: true,
                            span: &year_span,
                            year_span: &year_span,
                            river_layers,
                            cohort_years,
                            palette: &palette,
                            width,
                            content,
                            gutter,
                        },
                        cx,
                    )
                } else if let Some((problem, source)) = self.active_stream_problem() {
                    views::render_month_strip_failed(problem, Some(source), gutter, true, cx)
                } else if let Some(problem) = self.year_span_problem() {
                    views::render_month_strip_failed(problem, None, gutter, true, cx)
                } else {
                    views::render_month_strip_placeholder(gutter, true)
                };
                Some(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .child(chips)
                        .child(pinned_strip)
                        .into_any_element(),
                )
            } else {
                Some(chips)
            }
        } else {
            None
        };
        let finder_popover = if show_panel {
            self.finder
                .render_popover(&mut self.thumbs, gutter, window, cx)
        } else {
            None
        };
        let panel_h = if !show_panel {
            0.
        } else if width < NARROW_CHIPS {
            TERMS_TWO_ROWS
        } else {
            TERMS
        };
        let pinned_h = if is_day && show_panel && !day_gone {
            STRIP + panel_h + PINNED_STRIP_HEIGHT
        } else {
            STRIP + panel_h
        };
        let open_header_h = STRIP + COLLAPSE + panel_h;
        let current_header_h = if is_day {
            pinned_h
        } else {
            header_height(frame.top) + panel_h
        };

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
        .render_plain(rail, if is_day { COLLAPSE } else { frame.top });
        let overlay: AnyElement = if let Some(pop) = finder_popover {
            div()
                .absolute()
                .inset_0()
                .child(header)
                .child(pop)
                .into_any_element()
        } else {
            header
        };

        let mut body = div().w(px(width)).flex().flex_col();

        if is_day && !self.hub_too_old {
            if day_gone {
                body = body.child(
                    div()
                        .pt(px(pinned_h))
                        .child(views::render_subject_gone(&self.what, gutter, cx)),
                );
            } else {
                body = body.child(views::render_day_feed(
                    &self.feed,
                    &mut self.thumbs,
                    DayFeedLayout {
                        width,
                        gutter,
                        pinned_h,
                        scroll_top: day_scroll_top,
                        viewport,
                        hour12: self.hour12,
                    },
                    cx,
                ));
            }
        } else if !has_data
            && !is_subject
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
            && !is_subject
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
        } else if !has_data
            && !is_subject
            && (self.all_river.is_reading() || self.reading_any_view())
        {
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
            if let HistoryWhen::Month(year, month) = self.when {
                let gone = view.as_deref().is_some_and(|v| {
                    v.what == self.what
                        && v.when == self.when
                        && matches!(v.span, Slot::Failed(SpanError::NotFound))
                });
                if !self.hub_too_old && !gone {
                    if let (Some(span), Some(year_span)) =
                        (matching_span, self.find_year_span(&self.what, year))
                    {
                        let river_layers = cal.as_ref().map_or(&[][..], |c| c.layers.as_slice());
                        let cohort_years =
                            cal.as_ref().map_or(&[][..], |c| c.cohort_years.as_slice());
                        body = body.child(views::render_month_strip(
                            MonthStripCtx {
                                year,
                                month,
                                selected_day: None,
                                head_at: None,
                                pinned: false,
                                span,
                                year_span: &year_span,
                                river_layers,
                                cohort_years,
                                palette: &palette,
                                width,
                                content,
                                gutter,
                            },
                            cx,
                        ));
                    } else if let Some(problem) = self.year_span_problem()
                        && !self.has_active_stream_problem()
                    {
                        body = body.child(views::render_month_strip_failed(
                            problem, None, gutter, false, cx,
                        ));
                    } else if self.span_problem().is_none() && !self.has_active_stream_problem() {
                        body = body.child(views::render_month_strip_placeholder(gutter, false));
                    }
                }
            } else if let Some(cal_arc) = &cal {
                let mut river_el = river("history-river", Arc::clone(cal_arc), palette.clone())
                    .open(col_val, open_val, self.when.year())
                    .hover(self.hover)
                    .cache(Rc::clone(&self.river_cache))
                    .report_bounds(Rc::clone(&self.river_bounds))
                    .on_hover(cx.listener(|page, hover: &Option<RiverHover>, _, cx| {
                        page.set_hover(*hover, cx);
                    }));
                if !self.hub_too_old {
                    river_el = river_el.on_pick(cx.listener(|page, when: &HistoryWhen, _, cx| {
                        page.choose_when(*when, cx);
                    }));
                }
                let legend = views::render_river_legend(&self.what, cal_arc, &palette, cx);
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
                        .children(legend),
                );
            } else if is_subject
                && !self.hub_too_old
                && self
                    .what
                    .subject()
                    .is_some_and(|s| self.subject_river.is_reading_key(s))
            {
                body = body.child(
                    div()
                        .debug_selector(|| "history-river-placeholder".into())
                        .px(px(gutter))
                        .pt(px(16.))
                        .child(
                            div()
                                .w_full()
                                .h(px(river::RIVER_HEIGHT))
                                .rounded(px(theme::radius::MD))
                                .bg(theme::fill()),
                        ),
                );
            }
            if let Some((problem, source)) = self.active_stream_problem() {
                body = body.child(
                    div()
                        .debug_selector(|| "history-stream-notice".into())
                        .px(px(gutter))
                        .pt(px(16.))
                        .child(problem.notice(
                            "Your history could not be read.",
                            cx.listener(move |page, _, _, cx| {
                                page.retry_problem(source, cx);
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
        }

        if let Some(net) = self.net.clone() {
            self.thumbs
                .fetch_protected(&net, THUMB_PX, cx, |page| &mut page.thumbs);
        }

        if animating {
            window.request_animation_frame();
        }

        let scroll_content = if is_day && !self.hub_too_old {
            body
        } else {
            div()
                .w(px(width))
                .flex()
                .flex_col()
                .child(div().h(px(open_header_h)).flex_none())
                .child(body)
                .child(div().h(px(72.)).flex_none())
        };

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
            scroll_content,
        )
        .wrap_content(move |content| {
            div()
                .debug_selector(|| "history-scrolled".into())
                .absolute()
                .top(px(mask))
                .left_0()
                .right_0()
                .bottom_0()
                .overflow_hidden()
                .child(div().mt(px(-mask)).child(content))
                .into_any_element()
        })
        .wheel_reader(crate::elastic::wheel)
        .aria_label("History")
        .top_inset(current_header_h)
        .scrollbar_inset(crate::upnext::scrollbar_inset(cx))
        .overlay(overlay)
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
        HeardArtists, HelloParams, HistorySessionPlay, HistorySubject, Id, LibraryEvent, Limits,
        MIN_CONTRACT_VERSION, Permission, PublicDescriptor, Response, RpcError,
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
            !p.all_river.is_reading()
                && !p.subject_river.is_reading()
                && !p.year_river.is_reading()
                && !p.latest_reads.is_reading()
                && !p.feed.is_reading()
                && !p.reading_any_view()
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
        if method == "history.sessions"
            && let Some(tag) = planned.strip_prefix("history.sessions:")
        {
            let shape = if params.get("before").is_some() {
                "before"
            } else if params.get("after").is_some() {
                "after"
            } else if params.get("aroundPlayId").is_some() {
                "around"
            } else if params
                .get("scope")
                .and_then(|s| s.get("fromDate"))
                .is_some()
            {
                "date"
            } else if params.get("limit").and_then(Value::as_u64)
                == Some(u64::from(LATEST_SESSIONS))
            {
                "latest"
            } else {
                "refresh"
            };
            return tag == shape;
        }
        if method == "history.session"
            && let Some(tag) = planned.strip_prefix("history.session:")
        {
            let shape = if params.get("beforePlayId").is_some() {
                "before"
            } else if params.get("afterPlayId").is_some() {
                "after"
            } else {
                "open"
            };
            return tag == shape;
        }
        if method == "history.span"
            && let Some(tag) = planned.strip_prefix("history.span:")
        {
            let by = params.get("by").and_then(Value::as_str);
            let has_subject = params
                .get("scope")
                .and_then(|s| s.get("subject"))
                .is_some_and(|s| !s.is_null());
            let span_shape = match (
                params
                    .get("scope")
                    .and_then(|s| s.get("fromDate"))
                    .and_then(Value::as_str),
                params
                    .get("scope")
                    .and_then(|s| s.get("toDate"))
                    .and_then(Value::as_str),
            ) {
                (Some(from), Some(to)) if from.ends_with("-01-01") && to.ends_with("-12-31") => {
                    Some("year")
                }
                (Some(_), Some(_)) => Some("month"),
                _ => None,
            };
            return match tag {
                "all-month" => by == Some("month") && !has_subject,
                "sub-month" => by == Some("month") && has_subject,
                other => by.is_some_and(|b| {
                    other == b
                        || span_shape.is_some_and(|shape| {
                            other.strip_prefix(b).and_then(|s| s.strip_prefix(':')) == Some(shape)
                        })
                }),
            };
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
                let is_latest = reply_matches("history.sessions:latest", &req.method, &params);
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
                        None if is_latest => Ok(serde_json::json!({
                            "sessions": [],
                            "older": null,
                            "newer": null,
                            "libraryRevision": 0
                        })),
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
        let first = page.read_with(cx, |page, _| page.all_river.problem_for(&()).cloned());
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
                    page.read_with(cx, |page, _| page.all_river.problem_for(&()).cloned()),
                    first
                );
            }
        }
        page.read_with(cx, |page, _| {
            assert!(
                !page.all_river.has_problem()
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
            assert!(!page.all_river.is_reading());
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
            feed_anchor: None,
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
            feed_anchor: None,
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
            feed_anchor: None,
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
            feed_anchor: None,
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
            feed_anchor: None,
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
        assert_eq!(warm_calls, 5);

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
            feed_anchor: None,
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
        assert!(page.read_with(cx, |p, _| p.all_river.has_problem()));

        // Trigger full retry (`load_all`), let lists land while all-music span is still gated.
        page.update(cx, |p, cx| p.load_all(cx));
        wait_for(cx, "retry lists landed first", |cx| {
            page.read_with(cx, |p, _| !p.reading_lists.any_running())
        });
        // Stream hasn't answered yet -> stream problem must still be present (retrying).
        assert!(page.read_with(cx, |p, _| p.all_river.has_problem()));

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
                    page.read_with(cx, |p, _| !p.all_river.is_reading())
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
                    p.all_river.has_problem(),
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
                !p.reading_lists.any_running() && p.all_river.is_reading()
            })
        });

        // Switch away to Library before stream answers, then let stream fail while hidden.
        page.update(cx, |p, cx| p.seen(false, cx));
        let _ = rel_first_stream.send(());
        wait_for(cx, "hidden stream failure recorded", |cx| {
            page.read_with(cx, |p, _| !p.all_river.is_reading())
        });
        assert!(
            page.read_with(cx, |p, _| p.all_river.has_problem()),
            "failure while hidden must be recorded in its real slot"
        );

        // Return to History -> auto-retries stream once; when that also fails, notice is shown.
        page.update(cx, |p, cx| p.seen(true, cx));
        assert!(
            page.read_with(cx, |p, _| p.all_river.is_reading()),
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
        assert!(page.read_with(cx, |p, _| p.stream.is_some() && !p.all_river.has_problem()));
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
            page.read_with(cx, |p, _| p.all_river.is_reading() && p.reading_any_view())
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
                    p.all_river.has_problem() && p.span_problem().is_some()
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
        assert_eq!(calls_after_open, 5);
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
        assert!(page.read_with(cx, |p, _| p.stream.is_none() && p.all_river.has_problem()));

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
                p.all_river.has_problem()
                    && !p.all_river.is_reading()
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
            assert!(p.stream.is_some() && !p.all_river.has_problem());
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
                p.all_river.is_reading()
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
                    p.all_river.is_reading()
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

        // Clicking a history-only artist carrying picture/portrait/colour narrows to its
        // key-based HistorySubject (never a library id) and keeps chip height unchanged.
        cx.simulate_click(artist_pic_bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        page.read_with(cx, |p, _| {
            assert_eq!(
                p.what.subject(),
                Some(&HistorySubject::Artist {
                    artist_id: None,
                    key: Some("artist-0".into()),
                })
            );
        });
        cx.refresh().unwrap();
        let chip_with_pic = cx.debug_bounds("history-music-chip").unwrap();

        // Back to All music, then click the library-bound artist without a picture:
        page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
        cx.refresh().unwrap();
        let artist_none_bounds = cx.debug_bounds("hist-artist-1").unwrap();
        cx.simulate_click(artist_none_bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        page.read_with(cx, |p, _| {
            assert_eq!(
                p.what.subject(),
                Some(&HistorySubject::artist_id(lib_artist.into()))
            );
        });
        cx.refresh().unwrap();
        let chip_without_pic = cx.debug_bounds("history-music-chip").unwrap();
        assert_eq!(chip_with_pic.size.height, chip_without_pic.size.height);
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
            assert!(!p.has_active_stream_problem());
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

    fn artist_what(name: &str, id: Option<u8>) -> HistoryWhat {
        let subject = match id {
            Some(b) => HistorySubject::artist_id(Id::from_bytes([b; 16]).into()),
            None => HistorySubject::Artist {
                artist_id: None,
                key: Some(name.to_lowercase()),
            },
        };
        HistoryWhat::Subject(Arc::new(ChosenMusic {
            subject,
            name: name.to_owned(),
            image_id: None,
            dominant_color: None,
            artist: None,
            album: None,
        }))
    }

    fn album_what(name: &str, id: u8) -> HistoryWhat {
        HistoryWhat::Subject(Arc::new(ChosenMusic {
            subject: HistorySubject::Album {
                album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
                    id: Id::from_bytes([id; 16]).into(),
                }),
                artist_key: None,
                key: None,
            },
            name: name.to_owned(),
            image_id: None,
            dominant_color: None,
            artist: None,
            album: None,
        }))
    }

    fn song_what(name: &str, id: u8) -> HistoryWhat {
        HistoryWhat::Subject(Arc::new(ChosenMusic {
            subject: HistorySubject::Song {
                recording_id: Some(Id::from_bytes([id; 16]).into()),
                artist_key: None,
                title_key: None,
            },
            name: name.to_owned(),
            image_id: None,
            dominant_color: None,
            artist: None,
            album: None,
        }))
    }

    fn month_span_json(plays: u64, days: u64, period: &str, rev: u64) -> Value {
        let buckets = if plays > 0 {
            serde_json::json!([{
                "period": period, "plays": plays, "days": days, "layers": []
            }])
        } else {
            serde_json::json!([])
        };
        span_json(plays, days, rev, buckets)
    }

    #[gpui::test]
    fn choosing_artist_album_and_song_loads_only_required_reads_and_keeps_when(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let artist = artist_what("Alder", Some(0x11));
        let album = album_what("Cairn", 0x22);
        let song = song_what("Harbor", 0x33);
        let replies = vec![
            // Initial All music + All time:
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(3, 3, 1)),
            reply("history.albums", rich_albums_json(3, 3, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Narrow to 2018:
            reply("history.span", span_json(25, 8, 1, serde_json::json!([]))),
            reply("history.artists", rich_artists_json(2, 2, 1)),
            reply("history.albums", rich_albums_json(2, 2, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Artist in 2018 -> subject lifetime span (Month) + year span (Day) + albums + songs:
            reply("history.span:month", month_span_json(40, 12, "2018-03", 1)),
            reply(
                "history.span:day",
                span_json(15, 5, 1, serde_json::json!([])),
            ),
            reply("history.albums", rich_albums_json(2, 2, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Album in 2018 -> subject lifetime span (Month) + year span (Day) + songs ONLY:
            reply("history.span:month", month_span_json(20, 6, "2018-03", 1)),
            reply(
                "history.span:day",
                span_json(10, 4, 1, serde_json::json!([])),
            ),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Song in 2018 -> subject lifetime span (Month) + year span (Day) ONLY (no lists):
            reply("history.span:month", month_span_json(8, 3, "2018-03", 1)),
            reply(
                "history.span:day",
                span_json(4, 2, 1, serde_json::json!([])),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        wait_for(cx, "2018 loaded", |cx| is_idle(&page, cx));
        let before_subjects = asked.lock().unwrap().len();

        page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
        wait_for(cx, "artist in 2018 loaded", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.what, artist);
            assert_eq!(p.when, HistoryWhen::Year(2018));
            assert!(
                p.find_cached(&artist, HistoryWhen::Year(2018), p.sort)
                    .is_some()
            );
        });

        page.update(cx, |p, cx| p.choose_what(album.clone(), false, cx));
        wait_for(cx, "album in 2018 loaded", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.what, album);
            assert_eq!(p.when, HistoryWhen::Year(2018));
            assert!(
                p.find_cached(&album, HistoryWhen::Year(2018), p.sort)
                    .is_some()
            );
        });

        page.update(cx, |p, cx| p.choose_what(song.clone(), false, cx));
        wait_for(cx, "song in 2018 loaded", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.what, song);
            assert_eq!(p.when, HistoryWhen::Year(2018));
            assert!(
                p.find_cached(&song, HistoryWhen::Year(2018), p.sort)
                    .is_some()
            );
        });

        let calls = asked.lock().unwrap();
        let sub_calls: Vec<&str> = calls[before_subjects..]
            .iter()
            .map(|(m, _)| m.as_str())
            .collect();
        assert!(
            !sub_calls.contains(&"history.artists"),
            "subject views must never call history.artists: {sub_calls:?}"
        );
        assert_eq!(
            sub_calls.iter().filter(|&&m| m == "history.albums").count(),
            1,
            "only Artist calls history.albums"
        );
        assert_eq!(
            sub_calls.iter().filter(|&&m| m == "history.songs").count(),
            2,
            "Artist and Album call history.songs, Song does not"
        );
        for (_, params) in calls[before_subjects..]
            .iter()
            .filter(|(m, _)| m == "history.span")
        {
            let kind = params["scope"]["subject"]["type"].as_str();
            let expected = if kind == Some("artist") {
                Some("albums")
            } else {
                None
            };
            assert_eq!(
                params.get("layers").and_then(Value::as_str),
                expected,
                "explicit SpanLayers must match subject kind: {params}"
            );
        }
    }

    #[gpui::test]
    fn changing_what_while_reads_in_flight_drops_stale_answers(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let artist_a = artist_what("Artist A", Some(0x11));
        let artist_b = artist_what("Artist B", Some(0x22));
        let (rel_a_span, gate_a_span) = oneshot::channel();
        let (rel_a_albums, gate_a_albums) = oneshot::channel();
        let (rel_a_songs, gate_a_songs) = oneshot::channel();
        let replies = vec![
            // Initial All music + All time:
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(3, 3, 1)),
            reply("history.albums", rich_albums_json(3, 3, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Artist A at All time (gated in flight):
            GatedReply {
                method: "history.span",
                outcome: Ok(month_span_json(99, 20, "2018-01", 1)),
                gate: Some(gate_a_span),
            },
            GatedReply {
                method: "history.albums",
                outcome: Ok(rich_albums_json(2, 2, 1)),
                gate: Some(gate_a_albums),
            },
            GatedReply {
                method: "history.songs",
                outcome: Ok(serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 })),
                gate: Some(gate_a_songs),
            },
            // Artist B at All time (completes cleanly):
            reply("history.span", month_span_json(12, 4, "2016-05", 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial load", |cx| is_idle(&page, cx));
        let before_a = asked.lock().unwrap().len();

        page.update(cx, |p, cx| p.choose_what(artist_a.clone(), false, cx));
        wait_for(cx, "Artist A reads received by hub", |_| {
            asked.lock().unwrap().len() >= before_a + 3
        });

        // Switch to Artist B while Artist A's span/albums/songs are still pending:
        page.update(cx, |p, cx| p.choose_what(artist_b.clone(), false, cx));
        wait_for(cx, "Artist B settled", |cx| is_idle(&page, cx));

        // Release Artist A's late answers after Artist B has landed:
        let _ = rel_a_span.send(());
        let _ = rel_a_albums.send(());
        let _ = rel_a_songs.send(());
        cx.run_until_parked();

        page.read_with(cx, |p, _| {
            assert_eq!(p.what, artist_b);
            let view = p.view.as_ref().unwrap();
            assert_eq!(view.what, artist_b);
            assert_eq!(view.span_ready().unwrap().plays, 12);
            assert!(
                p.find_cached(&artist_a, HistoryWhen::AllTime, p.sort)
                    .is_none(),
                "stale Artist A answers must never enter the cache"
            );
            assert!(
                p.find_cached(&artist_b, HistoryWhen::AllTime, p.sort)
                    .is_some()
            );
        });
    }

    #[gpui::test]
    fn switching_year_for_same_subject_adopts_subject_stream_and_all_time_reuses_span(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let song = song_what("Harbor", 0x33);
        let (rel_life, gate_life) = oneshot::channel();
        let replies = vec![
            // All music + All time:
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Year 2016 all music:
            reply("history.span", span_json(10, 4, 1, serde_json::json!([]))),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Song in 2016: lifetime span (Month, gated) + 2016 span (Day):
            GatedReply {
                method: "history.span:month",
                outcome: Ok(month_span_json(18, 7, "2016-03", 1)),
                gate: Some(gate_life),
            },
            reply(
                "history.span:day",
                span_json(7, 3, 1, serde_json::json!([])),
            ),
            // Switch Song to 2018 while lifetime span is still in flight -> only 2018 Day span:
            reply(
                "history.span:day",
                span_json(11, 4, 1, serde_json::json!([])),
            ),
            // Barrier song read to flush the mock hub channel after AllTime reuse:
            reply("history.span:month", month_span_json(2, 1, "2018-01", 1)),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "2016", |cx| is_idle(&page, cx));
        let before = asked.lock().unwrap().len();

        page.update(cx, |p, cx| p.choose_what(song.clone(), false, cx));
        wait_for(cx, "song 2016 day span done, lifetime gated at hub", |cx| {
            asked.lock().unwrap().len() >= before + 2
                && page.read_with(cx, |p, _| {
                    p.subject_river.is_reading() && !p.reading_any_view()
                })
        });

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        let _ = rel_life.send(());
        wait_for(cx, "song 2018 + adopted lifetime settled", |cx| {
            is_idle(&page, cx)
        });

        // Clear time to AllTime for the same Song -> reuses stored lifetime span with zero
        // `history.span` RPCs (only All-time Latest plays reads `history.sessions`).
        let before_all_time = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 18);
            assert!(is_idle_state(p));
        });

        // Synchronize through the mock hub with a real follow-up read so any
        // unexpected span RPC spawned by the AllTime transition would be recorded first.
        let other = song_what("Other", 0x44);
        page.update(cx, |p, cx| p.choose_what(other, false, cx));
        wait_for(cx, "barrier read processed by hub", |cx| {
            asked.lock().unwrap().len() > before_all_time && is_idle(&page, cx)
        });

        let calls = asked.lock().unwrap();
        let song_sub_json = serde_json::to_value(song.subject().unwrap()).unwrap();
        let song_month_spans = calls[before..]
            .iter()
            .filter(|(m, p)| {
                m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == song_sub_json
            })
            .count();
        assert_eq!(
            song_month_spans, 1,
            "lifetime month span must be adopted across year switches and reused at AllTime"
        );
        assert!(
            calls[before_all_time..]
                .iter()
                .all(|(m, p)| !(m == "history.span" && p["scope"]["subject"] == song_sub_json)),
            "AllTime for a song whose lifetime span is loaded must issue zero span RPCs for it"
        );
    }

    fn is_idle_state(p: &HistoryPage) -> bool {
        !p.all_river.is_reading() && !p.subject_river.is_reading() && !p.reading_any_view()
    }

    #[gpui::test]
    fn finder_maps_canonical_ids_and_widens_empty_year_to_all_time(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let artist_id = Id::from_bytes([0x51; 16]);
        let album_id = Id::from_bytes([0x52; 16]);
        let artist_sub = HistorySubject::artist_id(artist_id.into());
        let album_sub = HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
                id: album_id.into(),
            }),
            artist_key: None,
            key: None,
        };
        let search_json = serde_json::to_value(ritornel_contract::HistorySearchResults {
            artists: vec![HeardArtist {
                key: "alder".into(),
                name: "Alder".into(),
                artist_id: Some(artist_id.into()),
                subject: Some(artist_sub.clone()),
                image_id: None,
                portrait: Some(false),
                dominant_color: None,
                heard: Heard {
                    plays: 30,
                    days: Some(10),
                    ..Default::default()
                },
            }],
            albums: vec![HeardAlbum {
                artist_key: "alder".into(),
                key: "cairn".into(),
                name: "Cairn".into(),
                artist_name: "Alder".into(),
                release_group_id: Some(album_id.into()),
                subject: Some(album_sub.clone()),
                artist_subject: Some(artist_sub.clone()),
                image_id: None,
                dominant_color: None,
                heard: Heard {
                    plays: 20,
                    days: Some(8),
                    ..Default::default()
                },
            }],
            songs: Vec::new(),
            totals: ritornel_contract::HistorySearchTotals {
                artists: 1,
                albums: 1,
                songs: 0,
            },
            library_revision: 1,
        })
        .unwrap();
        let (rel_empty_day, gate_empty_day) = oneshot::channel();
        let replies = vec![
            // All music + All time:
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Narrow to 2018:
            reply("history.span", span_json(25, 8, 1, serde_json::json!([]))),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // history.search("Alder"):
            reply("history.search", search_json),
            // Choosing searched Artist while in 2018: lifetime span + 2018 span (0 plays!) + lists:
            reply("history.span:month", month_span_json(30, 10, "2016-03", 1)),
            GatedReply {
                method: "history.span:day",
                outcome: Ok(span_json(0, 0, 1, serde_json::json!([]))),
                gate: Some(gate_empty_day),
            },
            reply("history.albums", rich_albums_json(0, 0, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Widened to AllTime automatically (reuses lifetime span; loads lists):
            reply("history.albums", rich_albums_json(2, 2, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        let events: Arc<Mutex<Vec<HistoryEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sub = Arc::clone(&events);
        cx.update(|cx| {
            cx.subscribe(&page, move |_, ev: &HistoryEvent, _| {
                events_sub.lock().unwrap().push(ev.clone());
            })
            .detach();
        });

        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        wait_for(cx, "2018", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| {
            let net = p.net.clone();
            p.finder.test_set_query(net, "Alder".to_owned(), cx);
        });
        wait_for(cx, "finder results", |cx| {
            page.read_with(cx, |p, _| !p.finder.test_rows().is_empty())
        });

        // Finder queries history.search across All time (no scope) with limit 8:
        {
            let calls = asked.lock().unwrap();
            let search_call = calls
                .iter()
                .rev()
                .find(|(m, _)| m == "history.search")
                .unwrap();
            assert_eq!(search_call.1["query"], "Alder");
            assert_eq!(search_call.1["limit"], 8);
            assert!(
                search_call.1.get("scope").is_none() || search_call.1["scope"].is_null(),
                "finder must search all time so narrowing to a year can still find other years"
            );
        }

        let (chosen_artist, chosen_album) = page.read_with(cx, |p, _| {
            let rows = p.finder.test_rows();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].plays, Some(30));
            assert_eq!(rows[1].plays, Some(20));
            (rows[0].chosen.clone(), rows[1].chosen.clone())
        });
        assert_eq!(chosen_artist.subject, artist_sub);
        assert_eq!(chosen_album.subject, album_sub);
        assert_eq!(
            chosen_album.artist.as_ref().unwrap().subject,
            artist_sub,
            "finder carries server-verified artistSubject from history.search"
        );

        events.lock().unwrap().clear();
        let chosen_artist_sub = chosen_artist.subject.clone();
        page.update(cx, |p, cx| {
            p.choose_what(HistoryWhat::Subject(Arc::new(chosen_artist)), true, cx);
        });
        wait_for(cx, "lifetime span stored before empty year settles", |cx| {
            page.read_with(cx, |p, _| p.find_subject_span(&chosen_artist_sub).is_some())
        });
        let _ = rel_empty_day.send(());
        wait_for(cx, "widened to AllTime", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.when == HistoryWhen::AllTime)
        });
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, HistoryEvent::Sync(v) if v.when == HistoryWhen::AllTime)),
            "widening an empty searched year must emit HistoryEvent::Sync"
        );
    }

    #[gpui::test]
    fn gone_library_subject_cancels_siblings_and_recovers_to_all_music(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let gone_artist = artist_what("Vanished", Some(0x99));
        let (rel_albums, gate_albums) = oneshot::channel();
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Gone artist: span returns NotFound while albums is still gated:
            err_reply("history.span", ErrorCode::NotFound, "artist removed"),
            GatedReply {
                method: "history.albums",
                outcome: Ok(rich_albums_json(1, 1, 1)),
                gate: Some(gate_albums),
            },
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_what(gone_artist.clone(), false, cx));
        wait_for(cx, "gone artist settled", |cx| is_idle(&page, cx));
        let _ = rel_albums.send(());
        cx.run_until_parked();

        page.read_with(cx, |p, _| {
            assert_eq!(p.what, gone_artist);
            let v = p.view.as_ref().unwrap();
            assert!(matches!(v.span, Slot::Failed(SpanError::NotFound)));
            assert!(
                p.find_cached(&gone_artist, HistoryWhen::AllTime, p.sort)
                    .is_none()
            );
        });

        // Choosing All music recovers cleanly from cache:
        page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.what, HistoryWhat::All);
            assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 35);
        });
    }

    #[gpui::test]
    fn contract_19_drops_what_and_when_and_dormant_warm_stays_all_music(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let artist = artist_what("Alder", Some(0x11));
        let old_replies = Vec::new();
        let old_desc = descriptor_with_contract(ServerRole::Hub, 19, None);
        let (old_net, _) = gated_hub(old_replies, Some(old_desc));
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        let events: Arc<Mutex<Vec<HistoryEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sub = Arc::clone(&events);
        cx.update(|cx| {
            cx.subscribe(&page, move |_, ev: &HistoryEvent, _| {
                events_sub.lock().unwrap().push(ev.clone());
            })
            .detach();
        });

        page.update(cx, |p, cx| {
            p.what = artist.clone();
            p.when = HistoryWhen::Year(2018);
            cx.notify();
        });
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(old_net))));
        wait_for(cx, "old hub stream loaded", |cx| is_idle(&page, cx));

        page.read_with(cx, |p, _| {
            assert!(p.hub_too_old);
            assert_eq!(p.what, HistoryWhat::All);
            assert_eq!(p.when, HistoryWhen::AllTime);
        });
        assert!(events.lock().unwrap().iter().any(|e| matches!(
            e,
            HistoryEvent::Sync(v) if v.what == HistoryWhat::All && v.when == HistoryWhen::AllTime
        )));

        // Dormant warm never runs when a subject is selected (even on reconnect
        // with no stream loaded), and does run when `what` is All music:
        let (fresh_net, asked) = gated_hub(vec![], None);
        let link2 = cx.update(crate::link::unlinked);
        let dormant = gpui::AppContext::new(cx, |cx| {
            let mut p = HistoryPage::new_dormant(&link2, cx);
            p.what = artist.clone();
            p
        });
        link2.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(fresh_net)));
        });
        cx.background_executor.advance_clock(WARM_DELAY);
        cx.run_until_parked();
        dormant.read_with(cx, |p, _| {
            assert!(
                p.warm.is_none() && !p.all_river.is_reading() && !p.reading_any_view(),
                "dormant warm must not start while a subject is chosen"
            );
        });
        assert!(
            asked.lock().unwrap().is_empty(),
            "dormant warm must stay All music + All time only"
        );
        // Control: switching the same hidden page back to All music and reconnecting warms:
        let (all_net, _) = gated_hub(
            vec![
                reply("history.span:all-month", two_year_gap_span_json(1)),
                reply("history.artists", rich_artists_json(1, 1, 1)),
                reply("history.albums", rich_albums_json(1, 1, 1)),
                reply(
                    "history.songs",
                    serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
                ),
            ],
            None,
        );
        dormant.update(cx, |p, _| p.what = HistoryWhat::All);
        link2.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(all_net)));
        });
        cx.background_executor.advance_clock(WARM_DELAY);
        wait_for(cx, "dormant warm runs for All music on reconnect", |cx| {
            dormant.read_with(cx, |p, _| p.stream.is_some()) && is_idle(&dormant, cx)
        });

        // HistoryVisit::is_start and same_position include `what`:
        let start = HistoryVisit::default();
        assert!(start.is_start());
        let with_artist = HistoryVisit {
            what: artist.clone(),
            ..HistoryVisit::default()
        };
        assert!(!with_artist.is_start());
        assert!(!start.same_position(&with_artist));
        let _ = dormant;

        // Older hub with ONLY a chosen subject (at AllTime) must also drop `what` to All:
        let old_replies2 = Vec::new();
        let old_desc2 = descriptor_with_contract(ServerRole::Hub, 19, None);
        let (old_net2, _) = gated_hub(old_replies2, Some(old_desc2));
        let link3 = cx.update(crate::link::unlinked);
        let page3 = gpui::AppContext::new(cx, |cx| shown_page(&link3, cx));
        let events3: Arc<Mutex<Vec<HistoryEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events3_sub = Arc::clone(&events3);
        cx.update(|cx| {
            cx.subscribe(&page3, move |_, ev: &HistoryEvent, _| {
                events3_sub.lock().unwrap().push(ev.clone());
            })
            .detach();
        });
        page3.update(cx, |p, _| {
            p.what = artist.clone();
            p.when = HistoryWhen::AllTime;
        });
        link3.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(old_net2)))
        });
        wait_for(cx, "old hub subject-only drop", |cx| is_idle(&page3, cx));
        page3.read_with(cx, |p, _| {
            assert_eq!(p.what, HistoryWhat::All);
            assert_eq!(p.when, HistoryWhen::AllTime);
        });
        assert!(events3.lock().unwrap().iter().any(|e| matches!(
            e,
            HistoryEvent::Sync(v) if v.what == HistoryWhat::All && v.when == HistoryWhen::AllTime
        )));
    }

    #[gpui::test]
    fn finder_supports_streamed_only_separate_versions_guest_artists_and_short_queries(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let guest_id = Id::from_bytes([0x61; 16]);
        let rel_id = Id::from_bytes([0x63; 16]);
        let rec_id = Id::from_bytes([0x64; 16]);
        let guest_sub = HistorySubject::artist_id(guest_id.into());
        let streamed_artist_sub = HistorySubject::Artist {
            artist_id: None,
            key: Some("mira-stream".into()),
        };
        let sep_version_sub = HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::Release { id: rel_id.into() }),
            artist_key: None,
            key: None,
        };
        let streamed_album_sub = HistorySubject::Album {
            album: None,
            artist_key: Some("mira-stream".into()),
            key: Some("tide-ep".into()),
        };
        let song_sub = HistorySubject::song_recording(rec_id.into());

        // Separate-version release-group album (AlbumRef::Release), streamed-only
        // artist/album, guest-only artist, and a song on the separate-version album.
        let search_results = ritornel_contract::HistorySearchResults {
            artists: vec![
                HeardArtist {
                    key: "mira-stream".into(),
                    name: "Mira Stream".into(),
                    artist_id: None,
                    subject: Some(streamed_artist_sub.clone()),
                    image_id: None,
                    portrait: None,
                    dominant_color: None,
                    heard: Heard {
                        plays: 42,
                        days: Some(12),
                        ..Default::default()
                    },
                },
                HeardArtist {
                    key: "guest-vocal".into(),
                    name: "Guest Vocal".into(),
                    artist_id: Some(guest_id.into()),
                    subject: Some(guest_sub.clone()),
                    image_id: None,
                    portrait: Some(false),
                    dominant_color: None,
                    heard: Heard {
                        plays: 11,
                        days: Some(4),
                        ..Default::default()
                    },
                },
            ],
            albums: vec![
                HeardAlbum {
                    artist_key: "guest-vocal".into(),
                    key: "cairn-deluxe".into(),
                    name: "Cairn (Deluxe)".into(),
                    artist_name: "Guest Vocal".into(),
                    release_group_id: None,
                    subject: Some(sep_version_sub.clone()),
                    artist_subject: Some(guest_sub.clone()),
                    image_id: None,
                    dominant_color: None,
                    heard: Heard {
                        plays: 25,
                        days: Some(8),
                        ..Default::default()
                    },
                },
                HeardAlbum {
                    artist_key: "mira-stream".into(),
                    key: "tide-ep".into(),
                    name: "Tide EP".into(),
                    artist_name: "Mira Stream".into(),
                    release_group_id: None,
                    subject: Some(streamed_album_sub.clone()),
                    artist_subject: Some(streamed_artist_sub.clone()),
                    image_id: None,
                    dominant_color: None,
                    heard: Heard {
                        plays: 19,
                        days: Some(6),
                        ..Default::default()
                    },
                },
            ],
            songs: vec![HeardSong {
                subject: song_sub.clone(),
                artist_subject: Some(guest_sub.clone()),
                title: "Harbor".into(),
                artist_name: "Guest Vocal".into(),
                image_id: None,
                dominant_color: None,
                albums: vec![ritornel_contract::SongAlbum {
                    subject: sep_version_sub.clone(),
                    artist_subject: Some(guest_sub.clone()),
                    artist_name: Some("Guest Vocal".into()),
                    name: "Cairn (Deluxe)".into(),
                    image_id: None,
                    dominant_color: None,
                    plays: 14,
                }],
                album_count: None,
                heard: Heard {
                    plays: 14,
                    days: Some(5),
                    ..Default::default()
                },
            }],
            totals: ritornel_contract::HistorySearchTotals {
                artists: 2,
                albums: 2,
                songs: 1,
            },
            library_revision: 1,
        };
        let search_json = serde_json::to_value(&search_results).unwrap();

        let heard_sep_album = search_results.albums[0].clone();
        let albums_payload = serde_json::to_value(HeardAlbums {
            albums: vec![heard_sep_album.clone()],
            total: 1,
            library_revision: 1,
        })
        .unwrap();
        let songs_payload = serde_json::to_value(ritornel_contract::HeardSongs {
            songs: search_results.songs.clone(),
            total: 1,
            library_revision: 1,
        })
        .unwrap();
        let one_char_json = serde_json::to_value(ritornel_contract::HistorySearchResults {
            artists: vec![search_results.artists[0].clone()],
            albums: Vec::new(),
            songs: Vec::new(),
            totals: ritornel_contract::HistorySearchTotals {
                artists: 1,
                albums: 0,
                songs: 0,
            },
            library_revision: 1,
        })
        .unwrap();

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", albums_payload.clone()),
            reply("history.songs", songs_payload.clone()),
            // 1-char query ("m"):
            reply("history.search", one_char_json),
            // Full query ("a"):
            reply("history.search", search_json),
            // 1. Pick streamed-only artist verbatim:
            reply("history.span:month", month_span_json(42, 12, "2016-03", 1)),
            reply("history.albums", albums_payload.clone()),
            reply("history.songs", songs_payload.clone()),
            // 2. Pick song from finder -> separate-version album crumb -> guest artist:
            reply("history.span:month", month_span_json(14, 5, "2016-03", 1)),
            reply("history.span:month", month_span_json(25, 8, "2016-03", 1)),
            reply("history.songs", songs_payload.clone()),
            reply("history.span:month", month_span_json(11, 4, "2016-03", 1)),
            reply("history.albums", albums_payload),
            reply("history.songs", songs_payload),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial load", |cx| is_idle(&page, cx));

        // Empty and whitespace-only queries send zero history.search RPCs:
        let before_empty = asked.lock().unwrap().len();
        cx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.finder.open(window, cx);
                p.finder_typed("   ".to_owned(), window, cx);
            });
        });
        cx.background_executor
            .advance_clock(crate::search::SETTLE + Duration::from_millis(50));
        cx.run_until_parked();
        assert_eq!(
            asked.lock().unwrap().len(),
            before_empty,
            "whitespace-only query must not call history.search"
        );
        assert!(page.read_with(cx, |p, _| p.finder.test_rows().is_empty()));

        // 1-char query sends history.search directly:
        page.update(cx, |p, cx| {
            let net = p.net.clone();
            p.finder.test_set_query(net, "m".to_owned(), cx);
        });
        wait_for(cx, "1-char search settled", |cx| {
            page.read_with(cx, |p, _| p.finder.test_rows().len() == 1)
        });
        {
            let calls = asked.lock().unwrap();
            let last = calls
                .iter()
                .rev()
                .find(|(m, _)| m == "history.search")
                .unwrap();
            assert_eq!(last.1["query"], "m");
        }

        // Mixed results: first row of each kind ordered by plays, then tails
        // merged by plays without reordering within a kind, keeping Release
        // album, streamed-only subjects, and guest-only artist verbatim:
        page.update(cx, |p, cx| {
            let net = p.net.clone();
            p.finder.test_set_query(net, "a".to_owned(), cx);
        });
        wait_for(cx, "mixed finder rows settled", |cx| {
            page.read_with(cx, |p, _| p.finder.test_rows().len() == 5)
        });
        let (streamed_artist, sep_album, song_row, streamed_album, guest_artist) =
            page.read_with(cx, |p, _| {
                let rows = p.finder.test_rows();
                assert_eq!(
                    rows.iter().map(|r| r.plays).collect::<Vec<_>>(),
                    vec![Some(42), Some(25), Some(14), Some(19), Some(11)],
                    "rows must place each kind's first row first, then merge tails by plays"
                );
                (
                    rows[0].chosen.clone(),
                    rows[1].chosen.clone(),
                    rows[2].chosen.clone(),
                    rows[3].chosen.clone(),
                    rows[4].chosen.clone(),
                )
            });
        assert_eq!(streamed_artist.subject, streamed_artist_sub);
        assert_eq!(sep_album.subject, sep_version_sub);
        assert_eq!(streamed_album.subject, streamed_album_sub);
        assert_eq!(song_row.subject, song_sub);
        assert_eq!(guest_artist.subject, guest_sub);

        // Pick streamed-only artist verbatim:
        page.update(cx, |p, cx| {
            p.choose_what(HistoryWhat::Subject(Arc::new(streamed_artist)), true, cx);
        });
        wait_for(cx, "streamed artist settled", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p.what.subject().cloned()),
            Some(streamed_artist_sub)
        );

        // Pick song -> follow separate-version Release album crumb -> carries guest artist crumb!
        page.update(cx, |p, cx| {
            p.choose_what(HistoryWhat::Subject(Arc::new(song_row)), true, cx);
        });
        wait_for(cx, "finder song settled", |cx| is_idle(&page, cx));
        let song_album_crumb =
            page.read_with(cx, |p, _| p.what.chosen().unwrap().album.clone().unwrap());
        assert_eq!(song_album_crumb.subject, sep_version_sub);
        assert_eq!(
            song_album_crumb.artist.as_ref().unwrap().subject,
            guest_sub,
            "SongAlbum.artistSubject must attach artist crumb onto song's album crumb"
        );

        page.update(cx, |p, cx| p.choose_crumb(&song_album_crumb, cx));
        // Before any RPC finishes, the album immediately has its guest artist crumb:
        assert_eq!(
            page.read_with(cx, |p, _| p
                .what
                .chosen()
                .unwrap()
                .artist
                .as_ref()
                .unwrap()
                .subject
                .clone()),
            guest_sub
        );
        wait_for(cx, "separate-version album settled", |cx| {
            is_idle(&page, cx)
        });
        let crumb_album_what = page.read_with(cx, |p, _| p.what.clone());
        let album_artist_crumb =
            page.read_with(cx, |p, _| p.what.chosen().unwrap().artist.clone().unwrap());
        page.update(cx, |p, cx| p.choose_crumb(&album_artist_crumb, cx));
        wait_for(cx, "guest artist settled", |cx| is_idle(&page, cx));

        // Clicking same separate-version Release album from artist's list hits cache (0 RPCs):
        let before_revisit = asked.lock().unwrap().len();
        let list_album = ChosenMusic::from_album(&heard_sep_album).unwrap();
        page.update(cx, |p, cx| {
            p.choose_what(HistoryWhat::Subject(Arc::new(list_album)), false, cx);
        });
        assert_eq!(asked.lock().unwrap().len(), before_revisit);
        assert_eq!(page.read_with(cx, |p, _| p.what.clone()), crumb_album_what);
    }

    #[gpui::test]
    fn bidirectional_lifetime_span_adoption_between_all_time_and_year(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let artist_a = artist_what("Alder", Some(0x71));
        let artist_b = artist_what("Birch", Some(0x72));
        let (rel_a_month, gate_a_month) = oneshot::channel();
        let (rel_b_month, gate_b_month) = oneshot::channel();
        let replies = vec![
            // Initial All music + All time:
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Narrow to 2016:
            reply(
                "history.span:day",
                span_json(10, 4, 1, serde_json::json!([])),
            ),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Direction 1 (Year -> AllTime): Artist A in 2016 starts gated lifetime month span:
            GatedReply {
                method: "history.span:month",
                outcome: Ok(month_span_json(44, 15, "2016-03", 1)),
                gate: Some(gate_a_month),
            },
            reply(
                "history.span:day",
                span_json(12, 5, 1, serde_json::json!([])),
            ),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Switch Artist A to AllTime while month span still gated -> ONLY lists (NO 2nd month):
            reply("history.albums", rich_albums_json(2, 2, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Direction 2 (AllTime -> Year): Artist B at AllTime starts gated lifetime month span:
            GatedReply {
                method: "history.span:month",
                outcome: Ok(month_span_json(28, 9, "2018-04", 1)),
                gate: Some(gate_b_month),
            },
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Switch Artist B to 2018 while month span still gated -> ONLY day span + lists:
            reply(
                "history.span:day",
                span_json(9, 3, 1, serde_json::json!([])),
            ),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));

        // Direction 1: Year -> AllTime while month span is in flight:
        let sub_a = serde_json::to_value(artist_a.subject().unwrap()).unwrap();
        let sub_b = serde_json::to_value(artist_b.subject().unwrap()).unwrap();
        let has_month = |sub: &Value| {
            asked.lock().unwrap().iter().any(|(m, p)| {
                m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == *sub
            })
        };
        page.update(cx, |p, cx| p.choose_what(artist_a.clone(), false, cx));
        wait_for(cx, "Artist A 2016 view done, month span gated", |cx| {
            has_month(&sub_a)
                && page.read_with(cx, |p, _| {
                    p.subject_river.is_reading() && !p.reading_any_view()
                })
        });
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));
        wait_for(
            cx,
            "Artist A AllTime lists done, still waiting on month span",
            |cx| {
                page.read_with(cx, |p, _| {
                    !p.reading_lists.any_running() && p.reading_current_all_time_river()
                })
            },
        );
        let _ = rel_a_month.send(());
        wait_for(
            cx,
            "Artist A AllTime settled with adopted month span",
            |cx| is_idle(&page, cx),
        );
        page.read_with(cx, |p, _| {
            assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 44);
            assert!(
                p.find_cached(&artist_a, HistoryWhen::AllTime, p.sort)
                    .is_some()
            );
        });

        // Direction 2: AllTime -> Year while month span is in flight:
        page.update(cx, |p, cx| p.choose_what(artist_b.clone(), false, cx));
        wait_for(cx, "Artist B AllTime lists done, month span gated", |cx| {
            has_month(&sub_b)
                && page.read_with(cx, |p, _| {
                    !p.reading_lists.any_running() && p.subject_river.is_reading()
                })
        });
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        wait_for(
            cx,
            "Artist B 2018 view done, month span still gated",
            |cx| {
                page.read_with(cx, |p, _| {
                    !p.reading_any_view() && p.subject_river.is_reading()
                })
            },
        );
        let _ = rel_b_month.send(());
        wait_for(cx, "Artist B 2018 settled with adopted month span", |cx| {
            is_idle(&page, cx)
        });
        page.read_with(cx, |p, _| {
            assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 9);
            assert_eq!(
                p.find_subject_span(artist_b.subject().unwrap())
                    .unwrap()
                    .plays,
                28
            );
            assert!(p.calendar().is_some());
        });

        let calls = asked.lock().unwrap();
        let count_month = |sub: &Value| {
            calls
                .iter()
                .filter(|(m, p)| {
                    m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == *sub
                })
                .count()
        };
        assert_eq!(
            count_month(&sub_a),
            1,
            "Year -> AllTime must adopt month span"
        );
        assert_eq!(
            count_month(&sub_b),
            1,
            "AllTime -> Year must adopt month span"
        );
    }

    #[gpui::test]
    fn subject_lifetime_span_is_reread_after_library_reload(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let artist = artist_what("Alder", Some(0x73));
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // First load of Artist at AllTime (40 plays):
            reply("history.span:month", month_span_json(40, 12, "2016-03", 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Reload after library change (55 plays):
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply("history.span:month", month_span_json(55, 16, "2018-04", 2)),
            reply("history.albums", rich_albums_json(2, 2, 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
        wait_for(cx, "artist loaded", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 40);
            assert_eq!(
                p.find_subject_span(artist.subject().unwrap())
                    .unwrap()
                    .plays,
                40
            );
        });

        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "artist reloaded after library change", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.revision >= 2)
        });
        page.read_with(cx, |p, _| {
            assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 55);
            assert_eq!(
                p.find_subject_span(artist.subject().unwrap())
                    .unwrap()
                    .plays,
                55
            );
        });
    }

    #[gpui::test]
    fn finder_pick_in_year_with_plays_keeps_year_fresh_and_cached(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let artist = artist_what("Alder", Some(0x74));
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Narrow to 2018:
            reply(
                "history.span:day",
                span_json(25, 8, 1, serde_json::json!([])),
            ),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Fresh finder pick of Artist in 2018 with 12 plays -> MUST keep 2018:
            reply("history.span:month", month_span_json(40, 12, "2018-03", 1)),
            reply(
                "history.span:day",
                span_json(12, 5, 1, serde_json::json!([])),
            ),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        wait_for(cx, "2018", |cx| is_idle(&page, cx));

        // Fresh path:
        page.update(cx, |p, cx| p.choose_what(artist.clone(), true, cx));
        wait_for(cx, "fresh artist in 2018 settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.when, HistoryWhen::Year(2018));
            assert!(!p.widen_on_empty);
            assert!(
                p.find_cached(&artist, HistoryWhen::Year(2018), p.sort)
                    .is_some()
            );
        });

        // Cached path: go back to All in 2018 (cached), then pick Artist again with widen=true:
        page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
        page.update(cx, |p, cx| p.choose_what(artist.clone(), true, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.what, artist);
            assert_eq!(p.when, HistoryWhen::Year(2018));
            assert!(!p.widen_on_empty);
        });
    }

    #[gpui::test]
    fn switching_subjects_within_year_fetches_new_subject_lifetime_river(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let artist_a = artist_what("Artist A", Some(0x75));
        let artist_b = artist_what("Artist B", Some(0x76));
        let (rel_a_month, gate_a_month) = oneshot::channel();
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply(
                "history.span:day",
                span_json(25, 8, 1, serde_json::json!([])),
            ),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Artist A in 2018 (month span gated):
            GatedReply {
                method: "history.span:month",
                outcome: Ok(month_span_json(40, 12, "2016-03", 1)),
                gate: Some(gate_a_month),
            },
            reply(
                "history.span:day",
                span_json(5, 2, 1, serde_json::json!([])),
            ),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Switch to Artist B in 2018 while A's month span is still pending:
            reply("history.span:month", month_span_json(12, 4, "2018-05", 1)),
            reply(
                "history.span:day",
                span_json(12, 4, 1, serde_json::json!([])),
            ),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        wait_for(cx, "2018", |cx| is_idle(&page, cx));

        let sub_a = serde_json::to_value(artist_a.subject().unwrap()).unwrap();
        page.update(cx, |p, cx| p.choose_what(artist_a.clone(), false, cx));
        wait_for(cx, "A day span settled while A month span gated", |cx| {
            asked.lock().unwrap().iter().any(|(m, p)| {
                m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == sub_a
            }) && page.read_with(cx, |p, _| {
                !p.reading_any_view() && p.subject_river.is_reading()
            })
        });

        page.update(cx, |p, cx| p.choose_what(artist_b.clone(), false, cx));
        wait_for(cx, "B settled", |cx| is_idle(&page, cx));

        // Release A's cancelled month span AFTER B settled:
        let _ = rel_a_month.send(());
        cx.run_until_parked();

        page.read_with(cx, |p, _| {
            assert_eq!(p.what, artist_b);
            assert!(
                p.find_subject_span(artist_a.subject().unwrap()).is_none(),
                "cancelled lifetime span for A must never be stored"
            );
            assert_eq!(
                p.find_subject_span(artist_b.subject().unwrap())
                    .unwrap()
                    .plays,
                12
            );
            assert_eq!(p.calendar().unwrap().active_years(), vec![2018]);
        });
        let calls = asked.lock().unwrap();
        let sub_b = serde_json::to_value(artist_b.subject().unwrap()).unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p)| {
                    m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == sub_b
                })
                .count(),
            1,
            "switching A -> B within a year must fetch B's own lifetime span"
        );
    }

    #[gpui::test]
    fn cancelled_and_pre_reload_lifetime_answers_are_ignored(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let song_a = song_what("Alpha", 0x77);
        let song_b = song_what("Beta", 0x78);
        let (rel_cancelled, gate_cancelled) = oneshot::channel();
        let (rel_pre_reload, gate_pre_reload) = oneshot::channel();
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Song A at AllTime (gated, then cancelled by clearing to All music):
            GatedReply {
                method: "history.span:month",
                outcome: Ok(month_span_json(77, 10, "2016-03", 1)),
                gate: Some(gate_cancelled),
            },
            // Song B at AllTime (gated pre-reload answer 999, then reload answers 12):
            GatedReply {
                method: "history.span:month",
                outcome: Ok(month_span_json(999, 50, "2016-03", 1)),
                gate: Some(gate_pre_reload),
            },
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply("history.span:month", month_span_json(12, 4, "2018-03", 2)),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        // Part 1: cancel Song A's lifetime span by switching back to All music:
        let sub_a = serde_json::to_value(song_a.subject().unwrap()).unwrap();
        page.update(cx, |p, cx| p.choose_what(song_a.clone(), false, cx));
        wait_for(cx, "Song A month span received by hub", |cx| {
            asked.lock().unwrap().iter().any(|(m, p)| {
                m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == sub_a
            }) && page.read_with(cx, |p, _| p.subject_river.is_reading())
        });
        page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
        let _ = rel_cancelled.send(());
        cx.run_until_parked();
        page.read_with(cx, |p, _| {
            assert!(p.find_subject_span(song_a.subject().unwrap()).is_none());
            assert!(p.subject_calendar.is_none());
        });

        // Part 2: Song B pre-reload answer arrives AFTER reload's fresh answer:
        let sub_b = serde_json::to_value(song_b.subject().unwrap()).unwrap();
        page.update(cx, |p, cx| p.choose_what(song_b.clone(), false, cx));
        wait_for(cx, "Song B pre-reload span received by hub", |cx| {
            asked.lock().unwrap().iter().any(|(m, p)| {
                m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == sub_b
            }) && page.read_with(cx, |p, _| p.subject_river.is_reading())
        });
        page.update(cx, |p, cx| p.load_all(cx));
        wait_for(cx, "Song B reload settled with 12 plays", |cx| {
            is_idle(&page, cx)
        });
        let _ = rel_pre_reload.send(());
        cx.run_until_parked();
        page.read_with(cx, |p, _| {
            assert_eq!(
                p.find_subject_span(song_b.subject().unwrap())
                    .unwrap()
                    .plays,
                12
            );
            assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 12);
        });
    }

    #[gpui::test]
    fn not_found_from_view_or_lifetime_span_cancels_siblings_and_clears_subject_span(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let artist_a = artist_what("Removed After Cached", Some(0x79));
        let artist_b = artist_what("Removed On Lifetime", Some(0x7a));
        let (rel_a_albums, gate_a_albums) = oneshot::channel();
        let (rel_b_day, gate_b_day) = oneshot::channel();
        let (rel_b_albums, gate_b_albums) = oneshot::channel();
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Case 1: Load Artist A at AllTime so subject_spans + subject_calendar are populated:
            reply("history.span:month", month_span_json(30, 10, "2016-03", 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Narrow Artist A to 2018 -> view day span returns NotFound while albums is gated:
            err_reply("history.span:day", ErrorCode::NotFound, "gone"),
            GatedReply {
                method: "history.albums",
                outcome: Ok(rich_albums_json(1, 1, 1)),
                gate: Some(gate_a_albums),
            },
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Case 2: Choose Artist B in 2018 -> lifetime month span returns NotFound while
            // day span and albums are gated:
            err_reply("history.span:month", ErrorCode::NotFound, "gone"),
            GatedReply {
                method: "history.span:day",
                outcome: Ok(span_json(5, 2, 1, serde_json::json!([]))),
                gate: Some(gate_b_day),
            },
            GatedReply {
                method: "history.albums",
                outcome: Ok(rich_albums_json(1, 1, 1)),
                gate: Some(gate_b_albums),
            },
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_what(artist_a.clone(), false, cx));
        wait_for(cx, "Artist A loaded with lifetime span", |cx| {
            is_idle(&page, cx)
        });
        assert!(page.read_with(cx, |p, _| {
            p.find_subject_span(artist_a.subject().unwrap()).is_some()
                && p.subject_calendar.is_some()
        }));

        // View NotFound cancels sibling reads and evicts subject_spans + subject_calendar:
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        wait_for(cx, "Artist A view NotFound cancels siblings", |cx| {
            is_idle(&page, cx)
        });
        let _ = rel_a_albums.send(());
        cx.run_until_parked();
        page.read_with(cx, |p, _| {
            assert!(matches!(
                p.view.as_ref().unwrap().span,
                Slot::Failed(SpanError::NotFound)
            ));
            assert!(p.find_subject_span(artist_a.subject().unwrap()).is_none());
            assert!(p.subject_calendar.is_none());
        });

        // Lifetime span NotFound must cancel sibling day span & list reads too:
        page.update(cx, |p, cx| p.choose_what(artist_b.clone(), false, cx));
        wait_for(cx, "Artist B lifetime NotFound cancels siblings", |cx| {
            is_idle(&page, cx)
        });
        let _ = rel_b_day.send(());
        let _ = rel_b_albums.send(());
        cx.run_until_parked();
        page.read_with(cx, |p, _| {
            assert_eq!(p.what, artist_b);
            assert!(matches!(
                p.view.as_ref().unwrap().span,
                Slot::Failed(SpanError::NotFound)
            ));
            assert!(p.find_subject_span(artist_b.subject().unwrap()).is_none());
            assert!(p.subject_calendar.is_none());
            assert!(
                p.find_cached(&artist_b, HistoryWhen::Year(2018), p.sort)
                    .is_none()
            );
        });
    }

    #[gpui::test]
    fn failed_subject_lifetime_span_retries_when_shown_again(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let artist = artist_what("Alder", Some(0x7b));
        let song = song_what("Harbor", 0x7c);
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply(
                "history.span:day",
                span_json(25, 8, 1, serde_json::json!([])),
            ),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // 1. Artist in Year(2018): lifetime span fails first, succeeds on seen(true) retry:
            err_reply("history.span:month", ErrorCode::Internal, "river down"),
            reply(
                "history.span:day",
                span_json(10, 4, 1, serde_json::json!([])),
            ),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply("history.span:month", month_span_json(30, 10, "2018-03", 1)),
            // 2. Song at AllTime: lifetime span fails first, succeeds on seen(true) retry:
            err_reply("history.span:month", ErrorCode::Internal, "river down"),
            reply("history.span:month", month_span_json(14, 5, "2018-04", 1)),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        wait_for(cx, "2018", |cx| is_idle(&page, cx));

        // Year case:
        page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
        wait_for(cx, "artist lifetime failed", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.has_active_stream_problem()));
        page.update(cx, |p, cx| p.seen(false, cx));
        page.update(cx, |p, cx| p.seen(true, cx));
        wait_for(cx, "artist lifetime retried on seen(true)", |cx| {
            is_idle(&page, cx)
        });
        page.read_with(cx, |p, _| {
            assert!(!p.has_active_stream_problem());
            assert!(p.subject_calendar.is_some());
        });

        // AllTime case:
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));
        page.update(cx, |p, cx| p.choose_what(song.clone(), false, cx));
        wait_for(cx, "song AllTime lifetime failed", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.has_active_stream_problem()));
        page.update(cx, |p, cx| p.seen(false, cx));
        page.update(cx, |p, cx| p.seen(true, cx));
        wait_for(cx, "song AllTime lifetime retried on seen(true)", |cx| {
            is_idle(&page, cx)
        });
        page.read_with(cx, |p, _| {
            assert!(!p.has_active_stream_problem());
            assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 14);
        });
    }

    #[gpui::test]
    fn choosing_music_resets_list_expansion(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let artist = artist_what("Alder", Some(0x7d));
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(6, 40, 1)),
            reply("history.albums", rich_albums_json(6, 20, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Expanding Albums:
            reply("history.albums", rich_albums_json(20, 20, 1)),
            // Choosing Artist must reset expansion and request collapsed limit (6):
            reply("history.span:month", month_span_json(30, 10, "2018-03", 1)),
            reply("history.albums", rich_albums_json(6, 15, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.toggle_expand(ListKind::Albums, cx));
        wait_for(cx, "albums expanded", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.expanded.albums));

        let before = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.choose_what(artist, false, cx));
        wait_for(cx, "artist loaded", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p.expanded),
            ExpandedLists::default()
        );
        let calls = asked.lock().unwrap();
        let album_call = calls[before..]
            .iter()
            .find(|(m, _)| m == "history.albums")
            .unwrap();
        assert_eq!(album_call.1["limit"], COLLAPSED_LIMIT);
    }

    #[gpui::test]
    fn reconnect_keeps_subject_calendar_until_fresh_span_arrives(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let artist = artist_what("Alder", Some(0x7e));
        let replies1 = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply("history.span:month", month_span_json(40, 12, "2016-03", 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];
        let (rel_fresh, gate_fresh) = oneshot::channel();
        let replies2 = vec![
            reply("history.span:all-month", two_year_gap_span_json(2)),
            GatedReply {
                method: "history.span:month",
                outcome: Ok(month_span_json(77, 20, "2018-04", 2)),
                gate: Some(gate_fresh),
            },
            reply("history.albums", rich_albums_json(1, 1, 2)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
            ),
        ];

        let (net1, _) = gated_hub(replies1, None);
        let (net2, _) = gated_hub(replies2, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net1))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
        wait_for(cx, "artist loaded", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.calendar().is_some()));

        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net2))));
        wait_for(cx, "reconnected while fresh lifetime span gated", |cx| {
            page.read_with(cx, |p, _| {
                !p.all_river.is_reading() && p.subject_river.is_reading()
            })
        });
        page.read_with(cx, |p, _| {
            assert!(
                p.calendar().is_some(),
                "subject river must stay on screen across reconnect until fresh span arrives"
            );
            assert_eq!(p.subject_calendar.as_ref().unwrap().span.plays, 40);
        });

        let _ = rel_fresh.send(());
        wait_for(cx, "reconnected fresh lifetime span settled", |cx| {
            is_idle(&page, cx)
        });
        page.read_with(cx, |p, _| {
            assert_eq!(p.subject_calendar.as_ref().unwrap().span.plays, 77);
            assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 77);
        });
    }

    #[gpui::test]
    fn legend_click_attaches_artist_only_from_server_sent_artist_subject(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let artist_id = Id::from_bytes([0x81; 16]);
        let solo_rg = Id::from_bytes([0x82; 16]);
        let comp_rg = Id::from_bytes([0x83; 16]);
        let artist_sub = HistorySubject::artist_id(artist_id.into());
        let solo_sub = HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::ReleaseGroup { id: solo_rg.into() }),
            artist_key: None,
            key: None,
        };
        let comp_sub = HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::ReleaseGroup { id: comp_rg.into() }),
            artist_key: None,
            key: None,
        };
        let artist = artist_what("Alder", Some(0x81));
        let artist_albums = serde_json::to_value(HeardAlbums {
            albums: vec![
                HeardAlbum {
                    artist_key: "alder".into(),
                    key: "solo".into(),
                    name: "Solo".into(),
                    artist_name: "Alder".into(),
                    release_group_id: Some(solo_rg.into()),
                    subject: Some(solo_sub.clone()),
                    artist_subject: Some(artist_sub.clone()),
                    image_id: None,
                    dominant_color: None,
                    heard: Heard {
                        plays: 20,
                        days: Some(6),
                        ..Default::default()
                    },
                },
                HeardAlbum {
                    artist_key: "various".into(),
                    key: "comp".into(),
                    name: "Autumn Mix".into(),
                    artist_name: "Various Artists".into(),
                    release_group_id: Some(comp_rg.into()),
                    subject: Some(comp_sub.clone()),
                    artist_subject: None,
                    image_id: None,
                    dominant_color: None,
                    heard: Heard {
                        plays: 10,
                        days: Some(4),
                        ..Default::default()
                    },
                },
            ],
            total: 2,
            library_revision: 1,
        })
        .unwrap();

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Artist AllTime (populates cached albums with solo + compilation):
            reply("history.span:month", month_span_json(30, 10, "2018-03", 1)),
            reply("history.albums", artist_albums),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Click compilation in legend -> about has artistSubject: null:
            reply("history.span:month", {
                let mut v = month_span_json(10, 4, "2018-03", 1);
                v["about"] = serde_json::to_value(SubjectSummary {
                    subject: Some(comp_sub.clone()),
                    name: "Autumn Mix".into(),
                    artist_name: Some("Various Artists".into()),
                    artist_subject: None,
                    album_name: None,
                    album_subject: None,
                    image_id: None,
                    portrait: None,
                    dominant_color: None,
                })
                .unwrap();
                v
            }),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Click solo album in legend -> about carries verified artistSubject:
            reply("history.span:month", {
                let mut v = month_span_json(20, 6, "2018-03", 1);
                v["about"] = serde_json::to_value(SubjectSummary {
                    subject: Some(solo_sub.clone()),
                    name: "Solo".into(),
                    artist_name: Some("Alder".into()),
                    artist_subject: Some(artist_sub.clone()),
                    album_name: None,
                    album_subject: None,
                    image_id: None,
                    portrait: None,
                    dominant_color: None,
                })
                .unwrap();
                v
            }),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
        wait_for(cx, "artist loaded", |cx| is_idle(&page, cx));

        // Clicking compilation series must NOT attach Alder as parent crumb:
        let comp_series = SpanSeries {
            subject: Some(comp_sub),
            name: "Autumn Mix".into(),
            cohort_year: None,
            image_id: None,
            dominant_color: None,
            plays: 10,
        };
        page.update(cx, |p, cx| p.choose_legend_series(&comp_series, cx));
        wait_for(cx, "compilation loaded", |cx| is_idle(&page, cx));
        assert!(
            page.read_with(cx, |p, _| p.what.chosen().unwrap().artist.is_none()),
            "compilation album from legend must have no artist crumb"
        );

        // Return to artist (cached) and click solo album -> gets server-sent artistSubject:
        page.update(cx, |p, cx| p.choose_what(artist, false, cx));
        let solo_series = SpanSeries {
            subject: Some(solo_sub),
            name: "Solo".into(),
            cohort_year: None,
            image_id: None,
            dominant_color: None,
            plays: 20,
        };
        page.update(cx, |p, cx| p.choose_legend_series(&solo_series, cx));
        wait_for(cx, "solo album loaded", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .what
                .chosen()
                .unwrap()
                .artist
                .as_ref()
                .unwrap()
                .subject
                .clone()),
            artist_sub,
            "single-artist album from legend gets server-sent artistSubject"
        );
    }

    #[gpui::test]
    fn restoring_subject_at_all_time_with_span_in_flight_waits_for_scroll_and_adopts_on_tab_return(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let artist = artist_what("Alder", Some(0x84));
        let (rel_month, gate_month) = oneshot::channel();
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Artist at AllTime: lists finish immediately while lifetime month span stays gated:
            GatedReply {
                method: "history.span:month",
                outcome: Ok(month_span_json(40, 12, "2018-03", 1)),
                gate: Some(gate_month),
            },
            reply("history.albums", rich_albums_json(2, 2, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));
        let before_artist = asked.lock().unwrap().len();

        let artist_sub = serde_json::to_value(artist.subject().unwrap()).unwrap();
        page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
        wait_for(cx, "artist lists done while month span gated", |cx| {
            asked.lock().unwrap().iter().any(|(m, p)| {
                m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == artist_sub
            }) && page.read_with(cx, |p, _| {
                !p.reading_lists.any_running() && p.reading_current_all_time_river()
            })
        });

        // Restore the same subject visit with saved scroll top while lifetime span is in flight:
        let visit = HistoryVisit {
            what: artist.clone(),
            when: HistoryWhen::AllTime,
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 240.,
            feed_anchor: None,
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        page.read_with(cx, |p, _| {
            let waiting = matches!(
                p.pending_scroll,
                Some(PendingScroll::WaitingForView { target, .. }) if (target - 240.).abs() < 0.5
            );
            assert!(
                waiting,
                "restored scroll must wait while subject lifetime span is still in flight"
            );
        });

        // Tab round trip while lifetime span is still in flight must adopt and re-read nothing:
        page.update(cx, |p, cx| p.seen(false, cx));
        page.update(cx, |p, cx| p.restore(&visit, cx));
        page.update(cx, |p, cx| p.seen(true, cx));
        page.read_with(cx, |p, _| {
            let waiting = matches!(
                p.pending_scroll,
                Some(PendingScroll::WaitingForView { target, .. }) if (target - 240.).abs() < 0.5
            );
            assert!(
                waiting,
                "tab return must still wait for in-flight subject lifetime span"
            );
            assert!(!p.reading_lists.any_running());
        });

        let _ = rel_month.send(());
        wait_for(cx, "adopted lifetime span settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert!(
                matches!(
                    p.pending_scroll,
                    Some(PendingScroll::ReadyToApply { target, .. }) if (target - 240.).abs() < 0.5
                ),
                "scroll must promote once lifetime span finishes"
            );
            assert!(
                p.find_cached(&artist, HistoryWhen::AllTime, p.sort)
                    .is_some()
            );
        });

        let calls = asked.lock().unwrap();
        let after = &calls[before_artist..];
        let count = |m: &str| after.iter().filter(|(method, _)| method == m).count();
        assert_eq!(count("history.span"), 1);
        assert_eq!(count("history.albums"), 1);
        assert_eq!(count("history.songs"), 1);
    }

    #[gpui::test]
    fn restored_uncached_song_draws_name_picture_color_and_crumbs_from_about(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let artist_id = Id::from_bytes([0x91; 16]);
        let album_id = Id::from_bytes([0x92; 16]);
        let song_id = Id::from_bytes([0x93; 16]);
        let cover_id = Id::from_bytes([0x94; 16]);
        let artist_sub = HistorySubject::artist_id(artist_id.into());
        let album_sub = HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
                id: album_id.into(),
            }),
            artist_key: None,
            key: None,
        };
        let song_sub = HistorySubject::song_recording(song_id.into());
        let song_color = DominantColor {
            hue: 170,
            saturation: 72,
        };
        let song_about = SubjectSummary {
            subject: Some(song_sub.clone()),
            name: "Harbor".into(),
            artist_name: Some("Alder".into()),
            artist_subject: Some(artist_sub.clone()),
            album_name: Some("Cairn".into()),
            album_subject: Some(album_sub.clone()),
            image_id: Some(cover_id.into()),
            portrait: None,
            dominant_color: Some(song_color),
        };
        let mut month_with_about = month_span_json(14, 6, "2018-03", 1);
        month_with_about["about"] = serde_json::to_value(&song_about).unwrap();
        let mut empty_day_with_about = span_json(0, 0, 1, serde_json::json!([]));
        empty_day_with_about["about"] = serde_json::to_value(&song_about).unwrap();

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(0, 0, 1)),
            reply("history.albums", rich_albums_json(0, 0, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Restore bare uncached song in Year(2016) where plays == 0 (resolves but empty):
            reply("history.span:month", month_with_about),
            reply("history.span:day", empty_day_with_about),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        let bare_song = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
            song_sub.clone(),
            String::new(),
            None,
            None,
        )));
        let visit = HistoryVisit {
            what: bare_song,
            when: HistoryWhen::Year(2016),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 0.,
            feed_anchor: None,
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        wait_for(cx, "restored song settled", |cx| is_idle(&page, cx));

        page.read_with(cx, |p, _| {
            let chosen = p.what.chosen().unwrap();
            assert_eq!(chosen.name, "Harbor");
            assert_eq!(chosen.image_id, Some(cover_id.into()));
            assert_eq!(chosen.dominant_color, Some(song_color));
            assert_eq!(chosen.artist.as_ref().unwrap().name, "Alder");
            assert_eq!(chosen.artist.as_ref().unwrap().subject, artist_sub);
            assert_eq!(chosen.album.as_ref().unwrap().name, "Cairn");
            assert_eq!(chosen.album.as_ref().unwrap().subject, album_sub);
            // Empty-period span stays ready with 0 plays (not treated as NotFound):
            assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 0);

            // Song river palette uses the song's own cover colour from `about`,
            // not the app accent fallback:
            let accent = gpui::rgb(0xd45b28);
            let bg = gpui::rgb(0x141414);
            let with_song_color =
                RiverPalette::for_subject(chosen.dominant_color, &[], accent, bg, true);
            let accent_fallback = RiverPalette::for_subject(None, &[], accent, bg, true);
            assert_ne!(
                with_song_color.bands[0], accent_fallback.bands[0],
                "song river must use about.dominantColor instead of accent fallback"
            );
        });
    }

    #[test]
    fn song_album_artist_subject_carries_artist_only_when_verified() {
        let artist_id = Id::from_bytes([0x95; 16]);
        let solo_rg = Id::from_bytes([0x96; 16]);
        let comp_rg = Id::from_bytes([0x97; 16]);
        let rec_id = Id::from_bytes([0x98; 16]);
        let artist_sub = HistorySubject::artist_id(artist_id.into());
        let solo_sub = HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::ReleaseGroup { id: solo_rg.into() }),
            artist_key: None,
            key: None,
        };
        let comp_sub = HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::ReleaseGroup { id: comp_rg.into() }),
            artist_key: None,
            key: None,
        };

        let solo_song = HeardSong {
            subject: HistorySubject::song_recording(rec_id.into()),
            artist_subject: Some(artist_sub.clone()),
            title: "Harbor".into(),
            artist_name: "Alder".into(),
            image_id: None,
            dominant_color: None,
            albums: vec![ritornel_contract::SongAlbum {
                subject: solo_sub,
                artist_subject: Some(artist_sub.clone()),
                artist_name: Some("Alder".into()),
                name: "Cairn".into(),
                image_id: None,
                dominant_color: None,
                plays: 10,
            }],
            album_count: None,
            heard: Heard {
                plays: 10,
                days: Some(4),
                ..Default::default()
            },
        };
        let solo_chosen = ChosenMusic::from_song(&solo_song, None);
        assert_eq!(
            solo_chosen
                .album
                .as_ref()
                .unwrap()
                .artist
                .as_ref()
                .unwrap()
                .subject,
            artist_sub,
            "verified SongAlbum.artistSubject carries artist crumb"
        );

        let comp_song = HeardSong {
            albums: vec![ritornel_contract::SongAlbum {
                subject: comp_sub,
                artist_subject: None,
                artist_name: None,
                name: "Various Mix".into(),
                image_id: None,
                dominant_color: None,
                plays: 5,
            }],
            ..solo_song.clone()
        };
        let comp_chosen = ChosenMusic::from_song(&comp_song, None);
        assert!(
            comp_chosen.album.as_ref().unwrap().artist.is_none(),
            "compilation SongAlbum without artistSubject carries no artist crumb"
        );

        let host_artist_id = Id::from_bytes([0x99; 16]);
        let host_artist_sub = HistorySubject::artist_id(host_artist_id.into());
        let guest_album_rg = Id::from_bytes([0x9a; 16]);
        let guest_album_sub = HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
                id: guest_album_rg.into(),
            }),
            artist_key: None,
            key: None,
        };
        let guest_song = HeardSong {
            albums: vec![ritornel_contract::SongAlbum {
                subject: guest_album_sub,
                artist_subject: Some(host_artist_sub.clone()),
                artist_name: Some("Host Artist".into()),
                name: "Host Album".into(),
                image_id: None,
                dominant_color: None,
                plays: 4,
            }],
            ..solo_song
        };
        let guest_chosen = ChosenMusic::from_song(&guest_song, None);
        let guest_album_artist = guest_chosen
            .album
            .as_ref()
            .unwrap()
            .artist
            .as_ref()
            .unwrap();
        assert_eq!(
            guest_album_artist.subject, host_artist_sub,
            "guest track's album crumb must carry SongAlbum.artistSubject, not the song's artist"
        );
        assert_ne!(guest_album_artist.subject, artist_sub);
        assert_eq!(
            guest_album_artist.name, "Host Artist",
            "SongAlbum.artistName supplies the album artist's display name immediately"
        );
    }

    #[test]
    fn with_about_preserves_navigated_album_crumb_and_known_artwork() {
        let artist_sub = HistorySubject::artist_id(Id::from_bytes([0xa1; 16]).into());
        let nav_album_sub = HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
                id: Id::from_bytes([0xa2; 16]).into(),
            }),
            artist_key: None,
            key: None,
        };
        let primary_album_sub = HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
                id: Id::from_bytes([0xa3; 16]).into(),
            }),
            artist_key: None,
            key: None,
        };
        let song_sub = HistorySubject::song_recording(Id::from_bytes([0xa4; 16]).into());
        let row_img = ImageId::from(Id::from_bytes([0xa5; 16]));
        let new_img = ImageId::from(Id::from_bytes([0xa6; 16]));
        let row_color = DominantColor {
            hue: 210,
            saturation: 64,
        };
        let new_color = DominantColor {
            hue: 45,
            saturation: 80,
        };

        let navigated_album = ChosenMusic::new(
            nav_album_sub.clone(),
            "Live Edition".into(),
            Some(row_img),
            Some(row_color),
        );
        let song = HeardSong {
            subject: song_sub.clone(),
            artist_subject: Some(artist_sub.clone()),
            title: "Harbor".into(),
            artist_name: "Alder".into(),
            image_id: Some(row_img),
            dominant_color: Some(row_color),
            albums: vec![ritornel_contract::SongAlbum {
                subject: primary_album_sub.clone(),
                artist_subject: Some(artist_sub.clone()),
                artist_name: Some("Alder".into()),
                name: "Cairn".into(),
                image_id: None,
                dominant_color: None,
                plays: 12,
            }],
            album_count: None,
            heard: Heard {
                plays: 12,
                days: Some(4),
                ..Default::default()
            },
        };
        let chosen = ChosenMusic::from_song(&song, Some(&navigated_album));
        assert_eq!(chosen.album.as_ref().unwrap().subject, nav_album_sub);

        let about_no_art = SubjectSummary {
            subject: Some(song_sub.clone()),
            name: "Harbor".into(),
            artist_name: Some("Alder".into()),
            artist_subject: Some(artist_sub.clone()),
            album_name: Some("Cairn".into()),
            album_subject: Some(primary_album_sub.clone()),
            image_id: None,
            portrait: None,
            dominant_color: None,
        };
        let kept = chosen.with_about(&about_no_art);
        assert_eq!(
            kept.album.as_ref().unwrap().subject,
            nav_album_sub,
            "about's primary album must not overwrite the album crumb navigated from"
        );
        assert_eq!(kept.album.as_ref().unwrap().name, "Live Edition");
        assert_eq!(kept.image_id, Some(row_img));
        assert_eq!(kept.dominant_color, Some(row_color));

        let about_same_img_unmeasured = SubjectSummary {
            image_id: Some(row_img),
            dominant_color: None,
            ..about_no_art.clone()
        };
        let kept_color = chosen.with_about(&about_same_img_unmeasured);
        assert_eq!(kept_color.image_id, Some(row_img));
        assert_eq!(kept_color.dominant_color, Some(row_color));

        let about_new_art_no_color = SubjectSummary {
            image_id: Some(new_img),
            dominant_color: None,
            ..about_no_art.clone()
        };
        let cleared_color = chosen.with_about(&about_new_art_no_color);
        assert_eq!(cleared_color.image_id, Some(new_img));
        assert_eq!(
            cleared_color.dominant_color, None,
            "replacing the image with a different unmeasured image must not keep the old colour"
        );

        let about_new_art = SubjectSummary {
            image_id: Some(new_img),
            dominant_color: Some(new_color),
            ..about_no_art
        };
        let updated = chosen.with_about(&about_new_art);
        assert_eq!(updated.image_id, Some(new_img));
        assert_eq!(updated.dominant_color, Some(new_color));
    }

    #[gpui::test]
    fn what_equality_ignores_name_and_restore_applies_cached_about(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let artist_sub = HistorySubject::artist_id(Id::from_bytes([0xb1; 16]).into());
        let cover_id = ImageId::from(Id::from_bytes([0xb2; 16]));
        let color = DominantColor {
            hue: 120,
            saturation: 60,
        };
        let bare = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
            artist_sub.clone(),
            String::new(),
            None,
            None,
        )));
        let named = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
            artist_sub.clone(),
            "Alder".into(),
            Some(cover_id),
            Some(color),
        )));
        assert_eq!(bare, named, "HistoryWhat equality must ignore name/about");
        assert!(
            HistoryVisit {
                what: bare.clone(),
                ..Default::default()
            }
            .same_position(&HistoryVisit {
                what: named.clone(),
                ..Default::default()
            })
        );

        let about = SubjectSummary {
            subject: Some(artist_sub.clone()),
            name: "Alder".into(),
            artist_name: None,
            artist_subject: None,
            album_name: None,
            album_subject: None,
            image_id: Some(cover_id),
            portrait: Some(true),
            dominant_color: Some(color),
        };
        let mut month_with_about = month_span_json(20, 8, "2018-03", 1);
        month_with_about["about"] = serde_json::to_value(&about).unwrap();

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(0, 0, 1)),
            reply("history.albums", rich_albums_json(0, 0, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // First visit to bare artist at AllTime populates cache and subject_spans with `about`:
            reply("history.span:month", month_with_about),
            reply("history.albums", rich_albums_json(0, 0, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ];

        let (net, seen) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        let visits: Rc<std::cell::RefCell<Vec<HistoryEvent>>> = Rc::default();
        let visits_seen = Rc::clone(&visits);
        let _sub = cx.update(|cx| {
            cx.subscribe(&page, move |_, event: &HistoryEvent, _| {
                visits_seen.borrow_mut().push(event.clone());
            })
        });
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        // Open bare subject; `about` enriches name, artwork, and colour.
        page.update(cx, |p, cx| p.choose_what(bare.clone(), false, cx));
        wait_for(cx, "bare subject settled", |cx| is_idle(&page, cx));
        assert_eq!(visits.borrow().len(), 1);
        page.read_with(cx, |p, _| {
            let chosen = p.what.chosen().unwrap();
            assert_eq!(chosen.name, "Alder");
            assert_eq!(chosen.image_id, Some(cover_id));
            assert_eq!(chosen.dominant_color, Some(color));
        });

        // Choosing the same subject again (named or bare) is one position: no second Visit event.
        visits.borrow_mut().clear();
        page.update(cx, |p, cx| p.choose_what(named.clone(), false, cx));
        page.update(cx, |p, cx| p.choose_what(bare.clone(), false, cx));
        assert!(
            visits.borrow().is_empty(),
            "same subject with or without about must not push a second Back entry"
        );

        // Move to All music, then restore the bare visit: hits cache (0 RPCs)
        // and applies cached `about`.
        page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
        wait_for(cx, "back to all music", |cx| is_idle(&page, cx));
        let calls_before_restore = seen.lock().unwrap().len();
        let bare_visit = HistoryVisit {
            what: bare,
            when: HistoryWhen::AllTime,
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 0.,
            feed_anchor: None,
        };
        page.update(cx, |p, cx| p.restore(&bare_visit, cx));
        assert_eq!(
            seen.lock().unwrap().len(),
            calls_before_restore,
            "restoring bare visit for cached subject must reuse same cache key with zero RPCs"
        );
        page.read_with(cx, |p, _| {
            let chosen = p.what.chosen().unwrap();
            assert_eq!(chosen.name, "Alder");
            assert_eq!(chosen.image_id, Some(cover_id));
            assert_eq!(chosen.dominant_color, Some(color));
        });
    }

    fn ym(year: i32, month: u32) -> HistoryWhen {
        HistoryWhen::month(year, month).unwrap()
    }

    #[gpui::test]
    fn subject_metadata_reload_updates_chip_picture_and_color_in_place(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::collections::HashMap;

        cx.executor().allow_parking();
        let img_late = Id::from_bytes([0xc1; 16]);
        let late_color = ritornel_contract::DominantColor {
            hue: 165,
            saturation: 68,
        };
        let (art_addr, _) = art_server(HashMap::from([(
            img_late,
            ArtReply::Ok(test_jpeg([30, 170, 140])),
        )]));
        let artist_sub = HistorySubject::Artist {
            artist_id: None,
            key: Some("artist-0".into()),
        };
        let history_only_artist = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
            artist_sub.clone(),
            "Artist 0".into(),
            None,
            None,
        )));

        let mut span_v2 = month_span_json(20, 8, "2018-03", 2);
        span_v2["about"] = serde_json::to_value(SubjectSummary {
            subject: Some(artist_sub.clone()),
            name: "Artist 0".into(),
            artist_name: None,
            artist_subject: None,
            album_name: None,
            album_subject: None,
            image_id: Some(img_late.into()),
            portrait: Some(true),
            dominant_color: Some(late_color),
        })
        .unwrap();

        let replies = vec![
            // Initial All music (rev 1):
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(0, 0, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Open history-only artist (rev 1, no picture or colour yet):
            reply("history.span:month", month_span_json(20, 8, "2018-03", 1)),
            reply("history.albums", rich_albums_json(0, 0, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Metadata reload (rev 2): server now returns image_id + dominant_color in `about`:
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply("history.span:month", span_v2),
            reply("history.albums", rich_albums_json(0, 0, 2)),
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
        wait_for(cx, "all music rev 1", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| {
            p.choose_what(history_only_artist.clone(), false, cx)
        });
        wait_for(cx, "history-only artist rev 1", |cx| is_idle(&page, cx));
        cx.refresh().unwrap();
        let chip_before = cx.debug_bounds("history-music-chip").unwrap();
        page.read_with(cx, |p, _| {
            let chosen = p.what.chosen().unwrap();
            assert_eq!(chosen.image_id, None);
            assert_eq!(chosen.dominant_color, None);
        });

        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: 2,
                catalog_revision: 2,
                changed: vec![LibraryChange::Metadata],
            })));
        });
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "metadata reload rev 2", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.revision == 2)
        });
        cx.refresh().unwrap();
        wait_for(cx, "chip picture decoded in place", |cx| {
            page.read_with(cx, |p, _| p.thumbs.contains(img_late, THUMB_PX))
        });
        cx.refresh().unwrap();

        let chip_after = cx.debug_bounds("history-music-chip").unwrap();
        assert_eq!(chip_after.size, chip_before.size);
        page.read_with(cx, |p, _| {
            let chosen = p.what.chosen().unwrap();
            assert_eq!(chosen.subject, artist_sub);
            assert_eq!(chosen.image_id, Some(img_late.into()));
            assert_eq!(chosen.dominant_color, Some(late_color));
            assert!(p.thumbs.is_protected(img_late));
        });
    }

    #[gpui::test]
    fn month_opens_with_daily_span_leap_february_cache_and_stepping_across_gaps(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty_lists_replies = || {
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
        };
        let mut replies = vec![reply("history.span:all-month", two_year_gap_span_json(1))];
        replies.extend(empty_lists_replies());
        // 2016-03, 2018-03, 2024-02 (leap), 2023-02 (non-leap):
        for (plays, days, period, prev, next) in [
            (10, 4, "2016-03-04", None, Some("2018-03-10")),
            (25, 7, "2018-03-10", Some("2016-03-04"), None),
            (8, 2, "2024-02-29", None, None),
            (6, 2, "2023-02-28", None, None),
        ] {
            let bucket = serde_json::json!([{
                "period": period, "plays": plays, "days": 1, "layers": []
            }]);
            let mut month_span = span_json(plays, days, 1, bucket.clone());
            if let Some(p) = prev {
                month_span["previousDate"] = serde_json::json!(p);
            }
            if let Some(n) = next {
                month_span["nextDate"] = serde_json::json!(n);
            }
            replies.push(reply("history.span:day_hour:month", month_span));
            replies.push(reply(
                "history.span:day:year",
                span_json(plays, days, 1, bucket),
            ));
            replies.extend(empty_lists_replies());
        }

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        // Open first active month 2016-03.
        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(cx, "2016-03 loaded", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.step_target(-1), None, "disabled at first active month");
            assert_eq!(
                p.step_target(1),
                Some(ym(2018, 3)),
                "steps across silent 2017 and year boundary"
            );
            assert!(
                p.find_cached(&HistoryWhat::All, ym(2016, 3), p.sort)
                    .is_some()
            );
        });

        // Step forward -> 2018-03 (last active month).
        page.update(cx, |p, cx| p.step_when(1, cx));
        wait_for(cx, "2018-03 loaded", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.when, ym(2018, 3));
            assert_eq!(p.step_target(1), None, "disabled at last active month");
            assert_eq!(p.step_target(-1), Some(ym(2016, 3)));
        });

        // Step back -> hits both view cache and year_spans cache for 2016-03 without extra RPCs.
        let before_cached = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.step_when(-1, cx));
        assert_eq!(asked.lock().unwrap().len(), before_cached);
        assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 3));

        // Leap vs non-leap February send exact end-of-month bounds.
        page.update(cx, |p, cx| p.choose_when(ym(2024, 2), cx));
        wait_for(cx, "2024-02 loaded", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_when(ym(2023, 2), cx));
        wait_for(cx, "2023-02 loaded", |cx| is_idle(&page, cx));

        let calls = asked.lock().unwrap();
        let spans: Vec<&Value> = calls
            .iter()
            .filter(|(m, _)| m == "history.span")
            .map(|(_, p)| p)
            .collect();
        assert!(spans.iter().any(|p| p["by"] == "day_hour"
            && p["layers"] == "artist_first_played_year"
            && p["scope"]["fromDate"] == "2016-03-01"
            && p["scope"]["toDate"] == "2016-03-31"));
        assert!(spans.iter().any(|p| p["by"] == "day_hour"
            && p["layers"] == "artist_first_played_year"
            && p["scope"]["fromDate"] == "2024-02-01"
            && p["scope"]["toDate"] == "2024-02-29"));
        assert!(spans.iter().any(|p| p["by"] == "day_hour"
            && p["layers"] == "artist_first_played_year"
            && p["scope"]["fromDate"] == "2023-02-01"
            && p["scope"]["toDate"] == "2023-02-28"));
    }

    #[gpui::test]
    fn changing_month_while_reads_in_flight_drops_stale_answers(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_span, gate_span) = oneshot::channel();
        let (rel_year, gate_year) = oneshot::channel();
        let (rel_artists, gate_artists) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // 2016-03 gated:
            GatedReply {
                method: "history.span:day_hour:month",
                outcome: Ok(span_json(10, 4, 1, serde_json::json!([]))),
                gate: Some(gate_span),
            },
            GatedReply {
                method: "history.span:day:year",
                outcome: Ok(span_json(10, 4, 1, serde_json::json!([]))),
                gate: Some(gate_year),
            },
            GatedReply {
                method: "history.artists",
                outcome: Ok(rich_artists_json(2, 2, 1)),
                gate: Some(gate_artists),
            },
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // 2018-03 immediate:
            reply(
                "history.span:day_hour:month",
                span_json(25, 7, 1, serde_json::json!([])),
            ),
            reply(
                "history.span:day:year",
                span_json(25, 7, 1, serde_json::json!([])),
            ),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(cx, "2016-03 gated reads received", |_| {
            let calls = asked.lock().unwrap();
            calls
                .iter()
                .any(|(m, p)| m == "history.span" && p["scope"]["fromDate"] == "2016-03-01")
                && calls
                    .iter()
                    .any(|(m, p)| m == "history.span" && p["scope"]["fromDate"] == "2016-01-01")
                && calls
                    .iter()
                    .any(|(m, p)| m == "history.artists" && p["scope"]["fromDate"] == "2016-03-01")
        });

        page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
        wait_for(cx, "2018-03 loaded", |cx| is_idle(&page, cx));

        // Release stale 2016-03 and 2016-year replies after 2018-03 settled.
        let _ = rel_span.send(());
        let _ = rel_year.send(());
        let _ = rel_artists.send(());
        cx.run_until_parked();

        page.read_with(cx, |p, _| {
            assert_eq!(p.when, ym(2018, 3));
            assert_eq!(
                p.view
                    .as_deref()
                    .and_then(|v| v.span_ready())
                    .map(|s| s.plays),
                Some(25)
            );
            assert!(
                p.find_cached(&HistoryWhat::All, ym(2016, 3), p.sort)
                    .is_none(),
                "stale month answers must never enter cache"
            );
            assert!(
                p.find_year_span(&HistoryWhat::All, 2016).is_none(),
                "stale parent-year span must never enter year_spans cache"
            );
        });
    }

    #[gpui::test]
    fn month_with_subject_adopts_lifetime_span_and_widens_step_by_step_from_finder(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let artist = artist_what("Alder", Some(0x84));
        let song_in_year = song_what("Moss", 0x10);
        let song_all_time = song_what("Fern", 0x11);
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let (rel_song_year_month, gate_song_year_month) = oneshot::channel();
        let (rel_song_all_year, gate_song_all_year) = oneshot::channel();
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open 2018-03 for All music:
            reply(
                "history.span:day_hour:month",
                span_json(25, 7, 1, serde_json::json!([])),
            ),
            reply(
                "history.span:day:year",
                span_json(25, 7, 1, serde_json::json!([])),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Choose Artist at 2018-03 (non-finder): lifetime span has 2016-03 & 2018-03;
            // 2018-03 daily span has 0 plays (kept when not widened):
            reply(
                "history.span:month",
                serde_json::json!({
                    "plays": 12, "days": 4, "undated": 0, "todayDate": "2026-12-20",
                    "buckets": [
                        { "period": "2016-03", "plays": 5, "days": 2, "layers": [] },
                        { "period": "2018-03", "plays": 7, "days": 2, "layers": [] }
                    ],
                    "series": [], "libraryRevision": 1
                }),
            ),
            reply("history.span:day_hour:month", {
                let mut v = empty_span_json();
                v["previousDate"] = serde_json::json!("2016-03-04");
                v
            }),
            reply(
                "history.span:day:year",
                span_json(7, 2, 1, serde_json::json!([])),
            ),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Step to 2016-03 for Artist -> lifetime span reused, daily month + year + lists read:
            reply(
                "history.span:day_hour:month",
                span_json(5, 2, 1, serde_json::json!([])),
            ),
            reply(
                "history.span:day:year",
                span_json(5, 2, 1, serde_json::json!([])),
            ),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Finder pick of song_in_year at 2018-11: year span lands first (4 plays), then
            // month (0 plays) widens Month -> Year(2018) reusing cached year span:
            reply("history.span:month", month_span_json(4, 2, "2018-03", 1)),
            reply(
                "history.span:day:year",
                span_json(4, 2, 1, serde_json::json!([])),
            ),
            GatedReply {
                method: "history.span:day_hour:month",
                outcome: Ok(empty_span_json()),
                gate: Some(gate_song_year_month),
            },
            // Finder pick of song_all_time at 2016-11: year_river gated while month (0 plays)
            // widens to Year(2016) -> adopts gated year_river (0 plays) -> widens to AllTime(9):
            reply("history.span:month", month_span_json(9, 3, "2018-03", 1)),
            reply("history.span:day_hour:month", empty_span_json()),
            GatedReply {
                method: "history.span:day:year",
                outcome: Ok(empty_span_json()),
                gate: Some(gate_song_all_year),
            },
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
        wait_for(cx, "2018-03 all", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
        wait_for(cx, "artist 2018-03", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.when, ym(2018, 3));
            assert_eq!(p.step_target(-1), Some(ym(2016, 3)));
            assert_eq!(p.step_target(1), None);
        });

        let artist_sub = serde_json::to_value(artist.subject().unwrap()).unwrap();
        let before_step = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p)| {
                m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == artist_sub
            })
            .count();
        assert_eq!(before_step, 1);

        // Step artist back to 2016-03: lifetime span reused!
        page.update(cx, |p, cx| p.step_when(-1, cx));
        wait_for(cx, "artist 2016-03", |cx| is_idle(&page, cx));
        let after_step = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p)| {
                m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == artist_sub
            })
            .count();
        assert_eq!(after_step, 1, "stepping months must reuse lifetime span");

        // Finder pick at 2018-11 widens ONE step (Month -> Year) and stops when Year has plays.
        page.update(cx, |p, _| p.when = ym(2018, 11));
        page.update(cx, |p, cx| p.choose_what(song_in_year.clone(), true, cx));
        wait_for(cx, "song_in_year 2018 year_span settled", |cx| {
            page.read_with(cx, |p, _| p.find_year_span(&song_in_year, 2018).is_some())
        });
        let _ = rel_song_year_month.send(());
        wait_for(cx, "widened to 2018", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2018));

        // Finder pick at 2016-11 widens Month -> Year (adopting gated year_river) -> AllTime.
        page.update(cx, |p, _| p.when = ym(2016, 11));
        page.update(cx, |p, cx| p.choose_what(song_all_time.clone(), true, cx));
        wait_for(cx, "widened to Year(2016) adopting year_river", |cx| {
            page.read_with(cx, |p, _| {
                p.when == HistoryWhen::Year(2016) && p.year_river.is_reading()
            })
        });
        let _ = rel_song_all_year.send(());
        wait_for(cx, "widened to AllTime", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);
    }

    #[gpui::test]
    fn month_renders_strip_and_non_clickable_days_while_months_and_closed_slots_open(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        // 2016 has active March and November, silent January.
        let all_2016 = serde_json::json!({
            "plays": 24,
            "days": 4,
            "undated": 0,
            "todayDate": "2016-12-31",
            "series": [{ "name": "2016", "cohortYear": 2016, "plays": 24 }],
            "buckets": [
                {
                    "period": "2016-03", "plays": 10, "days": 2,
                    "layers": [{ "series": 0, "plays": 10 }],
                },
                {
                    "period": "2016-11", "plays": 14, "days": 2,
                    "layers": [{ "series": 0, "plays": 14 }],
                },
            ],
            "libraryRevision": 1,
        });
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let replies = vec![
            reply("history.span:all-month", all_2016),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Year(2016) daily span with March + November buckets:
            reply(
                "history.span:day:year",
                span_json(
                    24,
                    3,
                    1,
                    serde_json::json!([
                        { "period": "2016-03-04", "plays": 6, "days": 1, "layers": [] },
                        { "period": "2016-03-19", "plays": 4, "days": 1, "layers": [] },
                        { "period": "2016-11-08", "plays": 14, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Month(2016, 3) daily span (parent year span already cached from Year(2016)):
            reply(
                "history.span:day_hour:month",
                span_json(
                    10,
                    2,
                    1,
                    serde_json::json!([
                        { "period": "2016-03-04", "plays": 6, "days": 1, "layers": [] },
                        { "period": "2016-03-19", "plays": 4, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Month(2016, 11) daily span (parent year span still cached):
            reply(
                "history.span:day_hour:month",
                span_json(
                    14,
                    1,
                    1,
                    serde_json::json!([
                        { "period": "2016-11-08", "plays": 14, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(900.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        // Open Year(2016) and click the March row in the Months list.
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "year 2016", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let mar_row = cx.debug_bounds("history-month-2016-03").unwrap();
        cx.simulate_click(mar_row.center(), gpui::Modifiers::none());
        wait_for(cx, "month 2016-03", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 3));
        assert!(cx.refresh().is_ok());

        let day_cell_1 = cx.debug_bounds("history-strip-day-1").unwrap();
        let day_cell_4 = cx.debug_bounds("history-strip-day-4").unwrap();
        let day_row_4 = cx.debug_bounds("history-day-2016-03-04").unwrap();
        let year_crumb = cx.debug_bounds("history-time-year-crumb").unwrap();
        let nov_slot = cx.debug_bounds("history-strip-month-2016-11").unwrap();
        let jan_slot = cx.debug_bounds("history-strip-month-2016-01").unwrap();
        assert!(cx.debug_bounds("history-month-strip").is_some());

        // Focus-order check: walk the entire keyboard focus cycle and verify
        // focus rings visit clickable controls (year crumb, active closed month,
        // active day cell, active Days row) and NEVER land on silent day cells
        // or silent closed months.
        let ring = gpui::Hsla::from(theme::focus_ring());
        let mut saw_year_crumb = false;
        let mut saw_nov_slot = false;
        let mut saw_day_cell_4 = false;
        let mut saw_day_row_4 = false;
        let mut unique_stops = Vec::new();
        cx.simulate_keystrokes("tab");
        for _ in 0..24 {
            let (focused, scale, ring_boxes) = cx.update(|window, cx| {
                window.focus_next(cx);
                window.draw(cx).clear(cx);
                let boxes: Vec<Bounds<gpui::ScaledPixels>> = window
                    .rendered_scene()
                    .shadows
                    .iter()
                    .filter(|s| s.color == ring)
                    .map(|s| s.bounds)
                    .collect();
                (window.focused(cx), window.scale_factor(), boxes)
            });
            if let Some(f) = focused
                && !unique_stops.contains(&f)
            {
                unique_stops.push(f);
            }
            for b in ring_boxes {
                let c = b.center();
                if year_crumb.scale(scale).contains(&c) {
                    saw_year_crumb = true;
                }
                if nov_slot.scale(scale).contains(&c) {
                    saw_nov_slot = true;
                }
                if day_cell_4.scale(scale).contains(&c) {
                    saw_day_cell_4 = true;
                }
                if day_row_4.scale(scale).contains(&c) {
                    saw_day_row_4 = true;
                }
                assert!(
                    !day_cell_1.scale(scale).contains(&c),
                    "silent strip day cells must not enter focus order (ring at {b:?})"
                );
                assert!(
                    !jan_slot.scale(scale).contains(&c),
                    "silent closed month must not enter focus order (ring at {b:?})"
                );
            }
        }
        assert!(saw_year_crumb, "Tab must reach the year crumb button");
        assert!(saw_nov_slot, "Tab must reach active closed month November");
        assert!(saw_day_cell_4, "Tab must reach active strip day cell 4");
        assert!(saw_day_row_4, "Tab must reach active Days row 2016-03-04");
        assert!(
            unique_stops.len() <= 14,
            "focus ring must contain only the real interactive controls (got {})",
            unique_stops.len()
        );

        // Clicking silent strip day 1 (0 plays) must NOT change `when`.
        cx.simulate_click(day_cell_1.center(), gpui::Modifiers::none());
        assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 3));

        // Clicking silent closed month Jan (0 plays) must NOT change `when`.
        cx.simulate_click(jan_slot.center(), gpui::Modifiers::none());
        assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 3));

        // Clicking active closed month Nov opens Month(2016, 11).
        cx.simulate_click(nov_slot.center(), gpui::Modifiers::none());
        wait_for(cx, "month 2016-11", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 11));
        assert!(cx.refresh().is_ok());

        // Narrow width (< 960) hides closed months and keeps opened month strip cleanly.
        cx.simulate_window_resize(cx.window_handle(), size(px(500.), px(800.)));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-month-open-strip").is_some());
        assert!(cx.debug_bounds("history-strip-month-2016-03").is_none());

        // Clicking year crumb in time chip returns to Year(2016) (cached).
        let crumb = cx.debug_bounds("history-time-year-crumb").unwrap();
        cx.simulate_click(crumb.center(), gpui::Modifiers::none());
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2016));
    }

    #[gpui::test]
    fn older_hub_drops_month_to_all_time_and_rejects_opening_month(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (net, _) = gated_hub(
            Vec::new(),
            Some(descriptor_with_contract(ServerRole::Hub, 19, None)),
        );
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        let synced = Rc::new(std::cell::RefCell::new(Vec::<HistoryWhen>::new()));
        let synced_out = Rc::clone(&synced);
        let _sub = cx.update(|cx| {
            cx.subscribe(&page, move |_, event, _| {
                if let HistoryEvent::Sync(v) = event {
                    synced_out.borrow_mut().push(v.when);
                }
            })
        });
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "v19 stream", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);

        let visit = HistoryVisit {
            what: HistoryWhat::All,
            when: ym(2016, 3),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 0.,
            feed_anchor: None,
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);
        assert_eq!(synced.borrow().as_slice(), &[HistoryWhen::AllTime]);
    }

    #[gpui::test]
    fn month_visit_restores_scroll_and_recovers_on_reconnect(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let (net1, _) = gated_hub(
            vec![
                reply("history.span:all-month", two_year_gap_span_json(1)),
                reply(
                    "history.span:day_hour:month",
                    span_json(10, 4, 1, serde_json::json!([])),
                ),
                reply(
                    "history.span:day:year",
                    span_json(10, 4, 1, serde_json::json!([])),
                ),
                reply("history.artists", empty("artists")),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
            ],
            None,
        );
        let (net2, _) = gated_hub(
            vec![
                reply("history.span:all-month", two_year_gap_span_json(2)),
                reply(
                    "history.span:day_hour:month",
                    span_json(15, 5, 2, serde_json::json!([])),
                ),
                reply(
                    "history.span:day:year",
                    span_json(15, 5, 2, serde_json::json!([])),
                ),
                reply("history.artists", empty("artists")),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
            ],
            None,
        );
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        let visit = HistoryVisit {
            what: HistoryWhat::All,
            when: ym(2016, 3),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 180.,
            feed_anchor: None,
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net1))));
        wait_for(cx, "restored month loaded", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.when, ym(2016, 3));
            assert!(matches!(
                p.pending_scroll,
                Some(PendingScroll::ReadyToApply { target, .. }) if (target - 180.).abs() < 0.5
            ));
            assert_eq!(
                p.view
                    .as_deref()
                    .and_then(|v| v.span_ready())
                    .map(|s| s.plays),
                Some(10)
            );
        });

        // Disconnect and reconnect reloads Month(2016, 3) cleanly.
        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net2))));
        wait_for(cx, "reconnected month loaded", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(p.when, ym(2016, 3));
            assert_eq!(
                p.view
                    .as_deref()
                    .and_then(|v| v.span_ready())
                    .map(|s| s.plays),
                Some(15)
            );
        });
    }

    #[gpui::test]
    fn month_strip_geometry_is_route_independent_adopts_year_span_and_isolates_year_and_subject(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let artist = artist_what("Alder", Some(0x88));

        // 2016 All: March peak is 10, November peak is 40 (so year max_day_plays = 40).
        let span_2016_mar = span_json(
            10,
            1,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] }
            ]),
        );
        let span_2016_nov = span_json(
            40,
            1,
            1,
            serde_json::json!([
                { "period": "2016-11-08", "plays": 40, "days": 1, "layers": [] }
            ]),
        );
        let span_2016_year = span_json(
            50,
            2,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] },
                { "period": "2016-11-08", "plays": 40, "days": 1, "layers": [] }
            ]),
        );
        // 2018 All: March peak is 5, June peak is 20 (distinct year max = 20, NOT 40).
        let span_2018_mar = span_json(
            5,
            1,
            1,
            serde_json::json!([
                { "period": "2018-03-02", "plays": 5, "days": 1, "layers": [] }
            ]),
        );
        let span_2018_year = span_json(
            25,
            2,
            1,
            serde_json::json!([
                { "period": "2018-03-02", "plays": 5, "days": 1, "layers": [] },
                { "period": "2018-06-12", "plays": 20, "days": 1, "layers": [] }
            ]),
        );
        // 2016 Artist: March peak is 3, September peak is 15 (distinct subject max = 15, NOT 40).
        let span_artist_2016_mar = span_json(
            3,
            1,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 3, "days": 1, "layers": [] }
            ]),
        );
        let span_artist_2016_year = span_json(
            18,
            2,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 3, "days": 1, "layers": [] },
                { "period": "2016-09-09", "plays": 15, "days": 1, "layers": [] }
            ]),
        );

        let geometry_of = |page: &Entity<HistoryPage>, cx: &gpui::TestAppContext| {
            page.read_with(cx, |p, _| {
                let HistoryWhen::Month(year, month) = p.when else {
                    unreachable!("expected Month, got {:?}", p.when);
                };
                let span = p.view.as_deref().unwrap().span_ready().unwrap();
                let year_span = p.find_year_span(&p.what, year).unwrap();
                let layers = p.calendar().map_or(&[][..], |c| c.layers.as_slice());
                let cohorts = p.calendar().map_or(&[][..], |c| c.cohort_years.as_slice());
                views::month_strip_geometry(year, month, span, &year_span, layers, cohorts)
            })
        };

        // Route A: arrive at Month(2016, 3) DIRECTLY from AllTime.
        let (rel_direct_year, gate_direct_year) = oneshot::channel();
        let (net_direct, asked_direct) = gated_hub(
            vec![
                reply("history.span:all-month", two_year_gap_span_json(1)),
                reply("history.artists", empty("artists")),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
                // Direct 2016-03 (year span gated to also test in-flight adoption on step):
                reply("history.span:day_hour:month", span_2016_mar.clone()),
                GatedReply {
                    method: "history.span:day:year",
                    outcome: Ok(span_2016_year.clone()),
                    gate: Some(gate_direct_year),
                },
                reply("history.artists", empty("artists")),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
                // Step to 2016-11 while 2016 year span is still in flight -> adopts it.
                reply("history.span:day_hour:month", span_2016_nov.clone()),
                reply("history.artists", empty("artists")),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
                // Change year to 2018-03 -> must fetch 2018's year span, never reuse 2016's!
                reply("history.span:day_hour:month", span_2018_mar.clone()),
                reply("history.span:day:year", span_2018_year.clone()),
                reply("history.artists", empty("artists")),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
                // Back to cached 2016-03, then switch subject -> fetches Artist's 2016 year span.
                reply("history.span:month", month_span_json(18, 2, "2016-03", 1)),
                reply("history.span:day_hour:month", span_artist_2016_mar.clone()),
                reply("history.span:day:year", span_artist_2016_year.clone()),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
            ],
            None,
        );
        let link_direct = cx.update(crate::link::unlinked);
        let page_direct = gpui::AppContext::new(cx, |cx| shown_page(&link_direct, cx));
        link_direct.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(net_direct)))
        });
        wait_for(cx, "direct initial", |cx| is_idle(&page_direct, cx));

        // Open 2016-03 directly; while year_river is in flight, step to 2016-11 to adopt it.
        page_direct.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(
            cx,
            "direct 2016-03 month ready while year in flight",
            |cx| {
                page_direct.read_with(cx, |p, _| {
                    !p.reading_any_view() && p.year_river.is_reading()
                })
            },
        );
        page_direct.update(cx, |p, cx| p.choose_when(ym(2016, 11), cx));
        wait_for(
            cx,
            "2016-11 month ready while adopted year still in flight",
            |cx| {
                page_direct.read_with(cx, |p, _| {
                    !p.reading_any_view() && p.year_river.is_reading()
                })
            },
        );
        let _ = rel_direct_year.send(());
        wait_for(cx, "adopted 2016 year span landed", |cx| {
            is_idle(&page_direct, cx)
        });

        let year_2016_calls = asked_direct
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p)| {
                m == "history.span"
                    && p["by"] == "day"
                    && p["scope"]["fromDate"] == "2016-01-01"
                    && p["scope"]["toDate"] == "2016-12-31"
                    && p["scope"].get("subject").is_none()
            })
            .count();
        assert_eq!(
            year_2016_calls, 1,
            "stepping 2016-03 -> 2016-11 must adopt in-flight year span and issue no second read"
        );

        // Return to 2016-03 (cached!) -> still 1 year span read total, geometry scaled to 40.
        let before_step_back = asked_direct.lock().unwrap().len();
        page_direct.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        assert_eq!(
            asked_direct.lock().unwrap().len(),
            before_step_back,
            "returning to cached 2016-03 must reuse cached year span and issue 0 RPCs"
        );
        let direct_geom = geometry_of(&page_direct, cx);
        assert_eq!(direct_geom.max_day_plays, 40.0);

        // Route B: fresh page arrives at Month(2016, 3) THROUGH Year(2016).
        let (net_via_year, asked_via_year) = gated_hub(
            vec![
                reply("history.span:all-month", two_year_gap_span_json(1)),
                reply("history.artists", empty("artists")),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
                // Year(2016):
                reply("history.span:day:year", span_2016_year),
                reply("history.artists", empty("artists")),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
                // Month(2016, 3) reuses Year(2016)'s span (no second year read):
                reply("history.span:day_hour:month", span_2016_mar),
                reply("history.artists", empty("artists")),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
            ],
            None,
        );
        let link_via_year = cx.update(crate::link::unlinked);
        let page_via_year = gpui::AppContext::new(cx, |cx| shown_page(&link_via_year, cx));
        link_via_year.update(cx, |_, cx| {
            cx.emit(LinkEvent::Connected(Arc::new(net_via_year)))
        });
        wait_for(cx, "via_year initial", |cx| is_idle(&page_via_year, cx));
        page_via_year.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "via_year 2016", |cx| is_idle(&page_via_year, cx));
        page_via_year.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(cx, "via_year 2016-03", |cx| is_idle(&page_via_year, cx));

        let via_year_geom = geometry_of(&page_via_year, cx);
        assert_eq!(
            direct_geom, via_year_geom,
            "strip geometry for (All, 2016-03) must match directly vs via Year(2016)"
        );
        let via_year_calls = asked_via_year
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p)| {
                m == "history.span"
                    && p["by"] == "day"
                    && p["scope"]["fromDate"] == "2016-01-01"
                    && p["scope"]["toDate"] == "2016-12-31"
            })
            .count();
        assert_eq!(
            via_year_calls, 1,
            "entering Month(2016, 3) from Year(2016) must reuse Year(2016)'s daily span"
        );

        // Year isolation: changing year to 2018-03 uses 2018's span (max 20), NOT 2016's (max 40).
        page_direct.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
        wait_for(cx, "direct 2018-03", |cx| is_idle(&page_direct, cx));
        let geom_2018 = geometry_of(&page_direct, cx);
        assert_eq!(
            geom_2018.max_day_plays, 20.0,
            "2018-03 must scale to 2018's peak day (20), never 2016's (40)"
        );
        assert_eq!(geom_2018.year_months[5][11].0, 20);
        assert_eq!(geom_2018.year_months[10][7].0, 0);

        // Subject isolation: switching to Artist at 2016-03 uses Artist's span (15), not All's.
        page_direct.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        page_direct.update(cx, |p, cx| p.choose_what(artist, false, cx));
        wait_for(cx, "artist 2016-03", |cx| is_idle(&page_direct, cx));
        let geom_artist_2016 = geometry_of(&page_direct, cx);
        assert_eq!(
            geom_artist_2016.max_day_plays, 15.0,
            "Artist 2016-03 must scale to Artist's 2016 peak day (15), never All's (40)"
        );
        assert_eq!(geom_artist_2016.year_months[8][8].0, 15);
        assert_eq!(geom_artist_2016.year_months[10][7].0, 0);
    }

    #[gpui::test]
    fn opening_two_months_in_same_year_shows_each_months_own_data(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // 2016-03: 10 plays
            reply(
                "history.span:day_hour:month",
                span_json(
                    10,
                    2,
                    1,
                    serde_json::json!([
                        { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply(
                "history.span:day:year",
                span_json(
                    52,
                    4,
                    1,
                    serde_json::json!([
                        { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] },
                        { "period": "2016-06-15", "plays": 42, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // 2016-06: 42 plays (same year, parent year span already cached -> 0 second year read!)
            reply(
                "history.span:day_hour:month",
                span_json(
                    42,
                    3,
                    1,
                    serde_json::json!([
                        { "period": "2016-06-15", "plays": 42, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(cx, "2016-03", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_deref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            10
        );

        page.update(cx, |p, cx| p.choose_when(ym(2016, 6), cx));
        wait_for(cx, "2016-06", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_deref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            42,
            "second month of same year must show its own data, not the first month's"
        );

        // Switching back and forth hits distinct cache entries with 0 RPCs:
        let before = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_deref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            10
        );
        page.update(cx, |p, cx| p.choose_when(ym(2016, 6), cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_deref()
                .unwrap()
                .span_ready()
                .unwrap()
                .plays),
            42
        );
        assert_eq!(asked.lock().unwrap().len(), before);
    }

    #[gpui::test]
    fn cached_widen_from_month_stops_at_non_empty_year(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let artist = artist_what("Alder", Some(0x89));
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Populate cache for (Artist, Year(2018)) with 12 plays:
            reply("history.span:month", month_span_json(12, 4, "2018-06", 1)),
            reply(
                "history.span:day:year",
                span_json(12, 4, 1, serde_json::json!([])),
            ),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Populate cache for (Artist, Month(2018, 3)) with 0 plays:
            reply("history.span:day_hour:month", empty_span_json()),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Visit (All, Month(2018, 3)):
            reply(
                "history.span:day_hour:month",
                span_json(25, 7, 1, serde_json::json!([])),
            ),
            reply(
                "history.span:day:year",
                span_json(25, 7, 1, serde_json::json!([])),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        // Cache (Artist, Year(2018)) = 12 plays and (Artist, Month(2018, 3)) = 0 plays.
        page.update(cx, |p, _| p.when = HistoryWhen::Year(2018));
        page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
        wait_for(cx, "artist year 2018 cached", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
        wait_for(cx, "artist 2018-03 cached empty", |cx| is_idle(&page, cx));

        // Switch back to All at Month(2018, 3), then pick Artist via finder (widen_if_empty: true).
        page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
        wait_for(cx, "all 2018-03 loaded", |cx| is_idle(&page, cx));

        let before = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.choose_what(artist.clone(), true, cx));
        page.read_with(cx, |p, _| {
            assert_eq!(
                p.when,
                HistoryWhen::Year(2018),
                "cached widen from empty Month must stop at non-empty Year, not jump to AllTime"
            );
            assert_eq!(p.view.as_deref().unwrap().span_ready().unwrap().plays, 12);
        });
        assert_eq!(
            asked.lock().unwrap().len(),
            before,
            "cached widen must hit Year(2018) cache without extra RPCs"
        );
    }

    #[gpui::test]
    fn month_snaps_river_springs_and_year_crumb_keeps_them_snapped(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open 2018-03 directly from AllTime:
            reply(
                "history.span:day_hour:month",
                span_json(25, 7, 1, serde_json::json!([])),
            ),
            reply(
                "history.span:day:year",
                span_json(25, 7, 1, serde_json::json!([])),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Return to Year(2018) via year crumb (reuses cached year span, reads lists):
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(900.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        // 2018 is year index 2 in two_year_gap_span_json (2016=0, 2017=1, 2018=2).
        page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
        page.read_with(cx, |p, _| {
            assert!(
                p.column.arrived() && p.open.arrived(),
                "opening a month must snap river springs immediately rather than aiming"
            );
            assert!((p.column.value() - 2.0).abs() < 1e-5);
            assert!((p.open.value() - 1.0).abs() < 1e-5);
        });

        wait_for(cx, "2018-03 loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());

        // Returning to Year(2018) via the year crumb finds the river already snapped open on 2018.
        let crumb = cx.debug_bounds("history-time-year-crumb").unwrap();
        cx.simulate_click(crumb.center(), gpui::Modifiers::none());
        page.read_with(cx, |p, _| {
            assert_eq!(p.when, HistoryWhen::Year(2018));
            assert!(
                p.column.arrived() && p.open.arrived(),
                "returning via year crumb must find river springs already arrived on 2018"
            );
            assert!((p.column.value() - 2.0).abs() < 1e-5);
            assert!((p.open.value() - 1.0).abs() < 1e-5);
        });
    }

    #[gpui::test]
    fn month_to_year_mid_load_adopts_year_span_with_single_read(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_2016_mar = span_json(
            12,
            2,
            1,
            serde_json::json!([{ "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] }]),
        );
        let span_2016_year = span_json(
            52,
            4,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] },
                { "period": "2016-11-10", "plays": 40, "days": 1, "layers": [] }
            ]),
        );
        let (rel_year, gate_year) = oneshot::channel();
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open 2016-03 while 2016 year span is gated:
            reply("history.span:day_hour:month", span_2016_mar),
            GatedReply {
                method: "history.span:day:year",
                outcome: Ok(span_2016_year),
                gate: Some(gate_year),
            },
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Click year crumb to Year(2016) mid-load -> adopts year_river, reads only lists:
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(cx, "month ready while year span in flight", |cx| {
            page.read_with(cx, |p, _| {
                !p.reading_any_view() && p.year_river.is_reading()
            })
        });

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        assert!(
            page.read_with(cx, |p, _| p.year_river.is_reading()),
            "moving Month(2016, 3) -> Year(2016) must adopt in-flight year_river without resetting"
        );
        let _ = rel_year.send(());
        wait_for(cx, "year view settled", |cx| is_idle(&page, cx));

        let year_span_reads = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p)| {
                m == "history.span"
                    && p["by"] == "day"
                    && p["scope"]["fromDate"] == "2016-01-01"
                    && p["scope"]["toDate"] == "2016-12-31"
            })
            .count();
        assert_eq!(
            year_span_reads, 1,
            "Month -> Year mid-load must send exactly one year daily span read"
        );
        page.read_with(cx, |p, _| {
            assert_eq!(p.view.as_deref().unwrap().span_ready().unwrap().plays, 52);
            assert!(
                p.find_cached(&HistoryWhat::All, HistoryWhen::Year(2016), p.sort)
                    .is_some()
            );
        });
    }

    #[gpui::test]
    fn year_to_month_mid_load_adopts_year_span_with_single_read(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_2016_year = span_json(
            52,
            4,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] },
                { "period": "2016-11-10", "plays": 40, "days": 1, "layers": [] }
            ]),
        );
        let span_2016_mar = span_json(
            12,
            2,
            1,
            serde_json::json!([{ "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] }]),
        );
        let (rel_year, gate_year) = oneshot::channel();
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open Year(2016) with year span gated:
            GatedReply {
                method: "history.span:day:year",
                outcome: Ok(span_2016_year),
                gate: Some(gate_year),
            },
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Move to Month(2016, 3) mid-load -> adopts year_river, reads only month span + lists:
            reply("history.span:day_hour:month", span_2016_mar),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "year lists ready while year span in flight", |cx| {
            page.read_with(cx, |p, _| {
                !p.reading_lists.any_running() && p.year_river.is_reading()
            })
        });

        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(
            cx,
            "month view ready while adopted year still in flight",
            |cx| {
                page.read_with(cx, |p, _| {
                    !p.reading_any_view() && p.year_river.is_reading()
                })
            },
        );
        let _ = rel_year.send(());
        wait_for(cx, "month settled with adopted year span", |cx| {
            is_idle(&page, cx)
        });

        let year_span_reads = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p)| {
                m == "history.span"
                    && p["by"] == "day"
                    && p["scope"]["fromDate"] == "2016-01-01"
                    && p["scope"]["toDate"] == "2016-12-31"
            })
            .count();
        assert_eq!(
            year_span_reads, 1,
            "Year -> Month mid-load must send exactly one year daily span read"
        );
        page.read_with(cx, |p, _| {
            assert_eq!(p.find_year_span(&HistoryWhat::All, 2016).unwrap().plays, 52);
            assert_eq!(p.view.as_deref().unwrap().span_ready().unwrap().plays, 12);
        });
    }

    #[gpui::test]
    fn stepping_to_another_years_month_mid_load_replaces_in_flight_year_span(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_2016_mar = span_json(
            10,
            1,
            1,
            serde_json::json!([{ "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] }]),
        );
        let span_2016_year = span_json(
            10,
            1,
            1,
            serde_json::json!([{ "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] }]),
        );
        let span_2018_mar = span_json(
            25,
            1,
            1,
            serde_json::json!([{ "period": "2018-03-12", "plays": 25, "days": 1, "layers": [] }]),
        );
        let span_2018_year = span_json(
            25,
            1,
            1,
            serde_json::json!([{ "period": "2018-03-12", "plays": 25, "days": 1, "layers": [] }]),
        );
        let (rel_2016, gate_2016) = oneshot::channel();
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open 2016-03 with 2016 year span held open:
            reply("history.span:day_hour:month", span_2016_mar),
            GatedReply {
                method: "history.span:day:year",
                outcome: Ok(span_2016_year),
                gate: Some(gate_2016),
            },
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Step to 2018-03 while 2016 year span is still in flight -> must load 2018!
            reply("history.span:day_hour:month", span_2018_mar),
            reply("history.span:day:year", span_2018_year),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(cx, "2016-03 ready while 2016 year span in flight", |cx| {
            page.read_with(cx, |p, _| {
                !p.reading_any_view() && p.year_river.is_reading()
            })
        });

        // Step across the gap to 2018-03 while 2016 is still loading:
        page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
        wait_for(cx, "2018-03 and 2018 year span settled", |cx| {
            is_idle(&page, cx)
        });
        let _ = rel_2016.send(());
        cx.run_until_parked();

        page.read_with(cx, |p, _| {
            assert_eq!(
                p.find_year_span(&HistoryWhat::All, 2018).unwrap().plays,
                25,
                "stepping to another year mid-load must fetch the new year, not sit on placeholder"
            );
            assert!(
                p.find_year_span(&HistoryWhat::All, 2016).is_none(),
                "cancelled 2016 year span must not enter cache after stepping to 2018"
            );
        });
    }

    #[gpui::test]
    fn year_view_reuses_cached_year_span_without_rereading(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_2016_mar = span_json(
            12,
            2,
            1,
            serde_json::json!([{ "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] }]),
        );
        let span_2016_year = span_json(
            48,
            5,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] },
                { "period": "2016-11-08", "plays": 36, "days": 1, "layers": [] }
            ]),
        );
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Direct to Month(2016, 3) populates year_spans[(All, 2016)]:
            reply("history.span:day_hour:month", span_2016_mar),
            reply("history.span:day:year", span_2016_year),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open Year(2016) for the first time -> must reuse cached year span (only lists read):
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(cx, "2016-03 settled", |cx| is_idle(&page, cx));
        let span_calls_before = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "history.span")
            .count();

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "Year(2016) settled", |cx| is_idle(&page, cx));
        let span_calls_after = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "history.span")
            .count();

        assert_eq!(
            span_calls_after, span_calls_before,
            "Year view must reuse the cached parent-year span without issuing history.span"
        );
        page.read_with(cx, |p, _| {
            assert_eq!(p.view.as_deref().unwrap().span_ready().unwrap().plays, 48);
        });
    }

    #[gpui::test]
    fn failed_year_span_retries_when_page_shown_again(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_2016_mar = span_json(
            12,
            2,
            1,
            serde_json::json!([{ "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] }]),
        );
        let span_2016_year = span_json(
            48,
            5,
            1,
            serde_json::json!([{ "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] }]),
        );
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Month(2016, 3): month span succeeds, year span fails.
            reply("history.span:day_hour:month", span_2016_mar),
            err_reply("history.span:day:year", ErrorCode::Internal, "transient"),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // On seen(true), the failed year span retries and succeeds:
            reply("history.span:day:year", span_2016_year),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(cx, "2016-03 settled with failed year span", |cx| {
            is_idle(&page, cx)
        });
        page.read_with(cx, |p, _| {
            assert!(p.year_span_problem().is_some());
            assert!(p.find_year_span(&HistoryWhat::All, 2016).is_none());
        });

        page.update(cx, |p, cx| p.seen(false, cx));
        page.update(cx, |p, cx| p.seen(true, cx));
        wait_for(cx, "year span retried on seen(true)", |cx| {
            is_idle(&page, cx)
        });
        page.read_with(cx, |p, _| {
            assert!(p.year_span_problem().is_none());
            assert_eq!(p.find_year_span(&HistoryWhat::All, 2016).unwrap().plays, 48);
        });
    }

    #[gpui::test]
    fn not_found_drops_that_subjects_year_spans_without_dropping_others(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let artist_sub = HistorySubject::artist_id(Id::from_bytes([0xc1; 16]).into());
        let artist_what = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
            artist_sub,
            "Alder".into(),
            None,
            None,
        )));
        let day_bucket = |d: &str, n: u64| {
            span_json(
                n,
                1,
                1,
                serde_json::json!([{ "period": d, "plays": n, "days": 1, "layers": [] }]),
            )
        };
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Cache All-music 2016 year span:
            reply("history.span:day_hour:month", day_bucket("2016-03-04", 10)),
            reply("history.span:day:year", day_bucket("2016-03-04", 40)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Cache Artist 2016 year span:
            reply("history.span:month", month_span_json(15, 3, "2016-03", 1)),
            reply("history.span:day_hour:month", day_bucket("2016-03-04", 5)),
            reply("history.span:day:year", day_bucket("2016-03-04", 15)),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Step Artist to 2018-03 where Artist has been removed -> NotFound!
            err_reply(
                "history.span:day_hour:month",
                ErrorCode::NotFound,
                "removed",
            ),
            err_reply("history.span:day:year", ErrorCode::NotFound, "removed"),
            err_reply("history.albums", ErrorCode::NotFound, "removed"),
            err_reply("history.songs", ErrorCode::NotFound, "removed"),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(cx, "all 2016-03 settled", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_what(artist_what.clone(), false, cx));
        wait_for(cx, "artist 2016-03 settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert!(p.find_year_span(&HistoryWhat::All, 2016).is_some());
            assert!(p.find_year_span(&artist_what, 2016).is_some());
        });

        page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
        wait_for(cx, "artist 2018-03 NotFound settled", |cx| {
            is_idle(&page, cx)
        });
        page.read_with(cx, |p, _| {
            assert!(
                p.find_year_span(&artist_what, 2016).is_none(),
                "NotFound must drop that subject's cached year spans"
            );
            assert!(
                p.find_year_span(&HistoryWhat::All, 2016).is_some(),
                "NotFound must leave other subjects' cached year spans intact"
            );
        });
    }

    fn play_bounds(cx: &mut gpui::VisualTestContext, id: PlayId) -> Option<Bounds<Pixels>> {
        let sel: &'static str = Box::leak(format!("history-play-{id}").into_boxed_str());
        cx.debug_bounds(sel)
    }

    fn ymd(year: i32, month: u32, day: u32) -> HistoryWhen {
        HistoryWhen::day(year, month, day).unwrap()
    }

    fn play_id_of(seed: u16) -> PlayId {
        let mut bytes = [0u8; 16];
        bytes[0..2].copy_from_slice(&seed.to_be_bytes());
        bytes[15] = 1;
        Id::from_bytes(bytes).into()
    }

    fn cursor_of(seed: u16, ms: i64) -> Value {
        serde_json::json!({
            "playedAtMs": ms,
            "playId": play_id_of(seed).to_string(),
        })
    }

    fn day_ms(date: &str, hour: i8, minute: i8) -> i64 {
        let d = CalendarDate::parse_ymd(date).unwrap();
        jiff::tz::Offset::UTC
            .to_timestamp(
                jiff::civil::date(d.year as i16, d.month.number() as i8, d.day() as i8)
                    .at(hour, minute, 0, 0),
            )
            .unwrap()
            .as_millisecond()
    }

    fn test_play_json(
        seed: u16,
        date: &str,
        hour: u32,
        minute: u32,
        session_start: bool,
        start_seed: u16,
    ) -> Value {
        let ms = day_ms(date, hour as i8, minute as i8);
        let item = HistorySessionPlay {
            play: ritornel_contract::HistoryPlay {
                play: ritornel_contract::Play {
                    play_id: play_id_of(seed),
                    played_at_ms: Some(ms),
                    local_date: Some(date.to_owned()),
                    local_hour: Some(hour),
                    zone_name: Some("UTC".into()),
                    utc_offset_minutes: Some(0),
                    clock_basis: "server_wall".into(),
                    track: ritornel_contract::PlayedTrack {
                        track_id: None,
                        recording_id: None,
                        title: Some(format!("Track {seed}")),
                        artist: Some("Alder".into()),
                        album: Some("Cairn".into()),
                        song_subject: Some(HistorySubject::Song {
                            recording_id: None,
                            artist_key: Some("alder".into()),
                            title_key: Some(format!("track-{seed}")),
                        }),
                        artist_subject: Some(HistorySubject::Artist {
                            artist_id: None,
                            key: Some("alder".into()),
                        }),
                        album_subject: Some(HistorySubject::Album {
                            album: None,
                            artist_key: Some("alder".into()),
                            key: Some("cairn".into()),
                        }),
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
                session_start,
                session_start_play_id: Some(play_id_of(start_seed)),
                first_song_play: seed.is_multiple_of(5),
                first_artist_play: seed == 1,
            },
            position: Some(0),
            omitted_before: None,
            matched: None,
        };
        serde_json::to_value(item).unwrap()
    }

    fn test_session_json(
        plays: Vec<Value>,
        omitted_before: Option<u64>,
        omitted_after: Option<u64>,
    ) -> Value {
        let start_id = plays
            .first()
            .and_then(|p| p.get("playId"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let started_at_ms = plays
            .first()
            .and_then(|p| p.get("playedAtMs"))
            .and_then(Value::as_i64);
        let ended_at_ms = plays
            .last()
            .and_then(|p| p.get("playedAtMs"))
            .and_then(Value::as_i64);
        let play_count = match (omitted_before, omitted_after) {
            (Some(a), Some(b)) => Some(a + plays.len() as u64 + b),
            _ => None,
        };
        let mut obj = serde_json::json!({
            "plays": plays,
        });
        if omitted_before.is_some()
            && let Some(id) = start_id
        {
            obj["sessionStartPlayId"] = Value::String(id);
        }
        if let Some(c) = play_count {
            obj["playCount"] = Value::from(c);
        }
        if let Some(ms) = started_at_ms {
            obj["startedAtMs"] = Value::from(ms);
        }
        if let Some(ms) = ended_at_ms {
            obj["endedAtMs"] = Value::from(ms);
        }
        if let Some(b) = omitted_before {
            obj["omittedBefore"] = Value::from(b);
        }
        if let Some(a) = omitted_after {
            obj["omittedAfter"] = Value::from(a);
        }
        obj
    }

    fn sessions_page_json(
        sessions: Vec<Value>,
        older: Option<Value>,
        newer: Option<Value>,
        rev: u64,
    ) -> Value {
        let mut obj = serde_json::json!({
            "sessions": sessions,
            "libraryRevision": rev,
        });
        if let Some(o) = older {
            obj["older"] = o;
        }
        if let Some(n) = newer {
            obj["newer"] = n;
        }
        obj
    }

    fn dense_session(start_seed: u16, date: &str, hour: u32, count: u16) -> Value {
        let plays: Vec<Value> = (0..count)
            .map(|i| {
                let total_min = hour * 60 + u32::from(i);
                test_play_json(
                    start_seed + i,
                    date,
                    (total_min / 60) % 24,
                    total_min % 60,
                    i == 0,
                    start_seed,
                )
            })
            .collect();
        test_session_json(plays, Some(0), Some(0))
    }

    #[gpui::test]
    fn day_prepend_and_append_keep_anchor_play_painted_position_unchanged(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let (rel_older, gate_older) = oneshot::channel();
        let (rel_newer, gate_newer) = oneshot::channel();

        let year_span = span_json(
            180,
            3,
            1,
            serde_json::json!([
                { "period": "2016-03-03", "plays": 40, "days": 1, "layers": [] },
                { "period": "2016-03-04", "plays": 80, "days": 1, "layers": [] },
                { "period": "2016-03-05", "plays": 60, "days": 1, "layers": [] }
            ]),
        );
        // 80 plays on Mar 4 (~3,600pt tall) so scrolling to the middle sits >1200pt from both ends
        // until we explicitly scroll near top / near bottom.
        let mar4 = dense_session(100, "2016-03-04", 10, 80);
        let mar3 = dense_session(1, "2016-03-03", 10, 40);
        let mar5 = dense_session(200, "2016-03-05", 10, 40);

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", year_span),
            reply(
                "history.sessions:date",
                sessions_page_json(
                    vec![mar4],
                    Some(cursor_of(100, day_ms("2016-03-04", 10, 0))),
                    Some(cursor_of(179, day_ms("2016-03-04", 11, 19))),
                    1,
                ),
            ),
            GatedReply {
                method: "history.sessions:before",
                outcome: Ok(sessions_page_json(vec![mar3], None, None, 1)),
                gate: Some(gate_older),
            },
            GatedReply {
                method: "history.sessions:after",
                outcome: Ok(sessions_page_json(vec![mar5], None, None, 1)),
                gate: Some(gate_newer),
            },
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial all time", |cx| is_idle(&page, cx));

        // Open 2016-03-04 -> lands at top, which immediately starts Older prefetch (gated).
        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "day initial settled while older gated", |cx| {
            page.read_with(cx, |p, _| p.feed.settled && p.feed.older_read.is_reading())
        });
        assert!(cx.refresh().is_ok());

        // Measure painted Y of play #102 BEFORE prepend arrives.
        let y_before_prepend = f32::from(play_bounds(cx, play_id_of(102)).unwrap().origin.y);

        // Release Older prepend and re-render.
        let _ = rel_older.send(());
        wait_for(cx, "older prepended", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let y_after_prepend = f32::from(play_bounds(cx, play_id_of(102)).unwrap().origin.y);
        assert!(
            (y_after_prepend - y_before_prepend).abs() < 0.5,
            "prepend moved anchor play from {y_before_prepend} to {y_after_prepend}"
        );

        // Scroll near the bottom to trigger Newer prefetch (gated), measure painted Y of play #170.
        let near_bottom = page.read_with(cx, |p, _| p.feed.total_height - 900.);
        let scroll = page.read_with(cx, |p, _| p.scroll.clone());
        scroll.update(cx, |s, cx| s.jump(near_bottom - s.top(), 800., cx));
        wait_for(cx, "newer edge started", |cx| {
            page.read_with(cx, |p, _| p.feed.newer_read.is_reading())
        });
        assert!(cx.refresh().is_ok());

        let y_before_append = f32::from(play_bounds(cx, play_id_of(170)).unwrap().origin.y);

        let _ = rel_newer.send(());
        wait_for(cx, "newer appended", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let y_after_append = f32::from(play_bounds(cx, play_id_of(170)).unwrap().origin.y);
        assert!(
            (y_after_append - y_before_append).abs() < 0.5,
            "append moved anchor play from {y_before_append} to {y_after_append}"
        );
    }

    #[gpui::test]
    fn day_deduplicates_edge_cursor_requests_and_recovers_per_end_failure_without_blanking(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let (rel_older, gate_older) = oneshot::channel();

        let year_span = span_json(
            80,
            2,
            1,
            serde_json::json!([
                { "period": "2016-03-03", "plays": 20, "days": 1, "layers": [] },
                { "period": "2016-03-04", "plays": 60, "days": 1, "layers": [] }
            ]),
        );
        let mar4 = dense_session(100, "2016-03-04", 10, 60);
        let mar3 = dense_session(1, "2016-03-03", 10, 20);

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", year_span),
            reply(
                "history.sessions:date",
                sessions_page_json(
                    vec![mar4],
                    Some(cursor_of(100, day_ms("2016-03-04", 10, 0))),
                    None,
                    1,
                ),
            ),
            // First Older attempt fails; retry succeeds!
            GatedReply {
                method: "history.sessions:before",
                outcome: Err(RpcError::new(ErrorCode::Internal, "transient older error")),
                gate: Some(gate_older),
            },
            reply(
                "history.sessions:before",
                sessions_page_json(vec![mar3], None, None, 1),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "older in flight", |cx| {
            page.read_with(cx, |p, _| p.feed.settled && p.feed.older_read.is_reading())
        });

        // Fire repeated scroll events near the top while Older is in flight -> must NOT duplicate!
        let scroll = page.read_with(cx, |p, _| p.scroll.clone());
        for _ in 0..8 {
            scroll.update(cx, |s, cx| s.jump(10., 800., cx));
            scroll.update(cx, |s, cx| s.jump(-10., 800., cx));
            assert!(cx.refresh().is_ok());
        }
        let older_calls = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p)| m == "history.sessions" && p.get("before").is_some())
            .count();
        assert_eq!(
            older_calls, 1,
            "repeated scroll events must not duplicate in-flight cursor"
        );

        // Release Older failure: existing Mar 4 plays stay rendered AND top error notice appears.
        let _ = rel_older.send(());
        wait_for(cx, "older failed", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-feed-older-error").is_some());
        assert!(
            play_bounds(cx, play_id_of(100)).is_some(),
            "per-end failure must not blank the loaded scroll"
        );

        // Retry recovers and prepends Mar 3 cleanly.
        page.update(cx, |p, cx| p.retry_feed_edge(FeedDir::Older, cx));
        wait_for(cx, "older retry succeeded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-feed-older-error").is_none());
        assert_eq!(page.read_with(cx, |p, _| p.feed.pages.len()), 2);
    }

    #[gpui::test]
    fn stale_feed_answers_dropped_on_strip_day_change_what_change_and_leave_return(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let artist = artist_what("Alder", Some(0x55));

        let year_span = span_json(
            30,
            3,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] },
                { "period": "2016-03-20", "plays": 10, "days": 1, "layers": [] },
                { "period": "2016-03-25", "plays": 10, "days": 1, "layers": [] }
            ]),
        );

        // Gates for stale Older and Newer pages in flight across day switches and leave/return.
        let (rel_old_1, gate_old_1) = oneshot::channel();
        let (rel_new_1, gate_new_1) = oneshot::channel();
        let (rel_old_2, gate_old_2) = oneshot::channel();
        let (rel_new_2, gate_new_2) = oneshot::channel();

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", year_span.clone()),
            // 1) Initial Day 2016-03-04 (both Older and Newer gated)
            reply(
                "history.sessions:date",
                sessions_page_json(
                    vec![dense_session(10, "2016-03-04", 12, 3)],
                    Some(cursor_of(10, day_ms("2016-03-04", 12, 0))),
                    Some(cursor_of(12, day_ms("2016-03-04", 12, 2))),
                    1,
                ),
            ),
            GatedReply {
                method: "history.sessions:before",
                outcome: Ok(sessions_page_json(
                    vec![dense_session(900, "2016-02-01", 9, 2)],
                    None,
                    None,
                    1,
                )),
                gate: Some(gate_old_1),
            },
            GatedReply {
                method: "history.sessions:after",
                outcome: Ok(sessions_page_json(
                    vec![dense_session(910, "2016-04-01", 9, 2)],
                    None,
                    None,
                    1,
                )),
                gate: Some(gate_new_1),
            },
            // 2) Switch day by strip to 2016-03-20 (both Older and Newer gated)
            reply(
                "history.sessions:date",
                sessions_page_json(
                    vec![dense_session(20, "2016-03-20", 14, 3)],
                    Some(cursor_of(20, day_ms("2016-03-20", 14, 0))),
                    Some(cursor_of(22, day_ms("2016-03-20", 14, 2))),
                    1,
                ),
            ),
            GatedReply {
                method: "history.sessions:before",
                outcome: Ok(sessions_page_json(
                    vec![dense_session(920, "2016-02-02", 9, 2)],
                    None,
                    None,
                    1,
                )),
                gate: Some(gate_old_2),
            },
            GatedReply {
                method: "history.sessions:after",
                outcome: Ok(sessions_page_json(
                    vec![dense_session(930, "2016-04-02", 9, 2)],
                    None,
                    None,
                    1,
                )),
                gate: Some(gate_new_2),
            },
            // 3) Change `what` to Artist at 2016-03-20 -> reloads feed scoped to Artist,
            // cancelling and dropping stale all-music edge reads (`920`/`930`).
            reply("history.span:month", month_span_json(10, 3, "2016-03", 1)),
            reply("history.span:day:year", year_span),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![dense_session(30, "2016-03-20", 14, 2)], None, None, 1),
            ),
            // 4) Leave to Month(2016, 3) and return to Day(2016-03-25)
            reply(
                "history.span:day_hour:month",
                span_json(10, 3, 1, serde_json::json!([])),
            ),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![dense_session(40, "2016-03-25", 18, 3)], None, None, 1),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        // 1) Open 2016-03-04 -> wait until BOTH ends are in flight.
        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "both ends in flight for 03-04", |cx| {
            page.read_with(cx, |p, _| {
                p.feed.older_read.is_reading() && p.feed.newer_read.is_reading()
            })
        });

        // Change day by strip to 2016-03-20, then release stale 03-04 edges.
        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 20), cx));
        let _ = rel_old_1.send(());
        let _ = rel_new_1.send(());
        wait_for(cx, "both ends in flight for 03-20", |cx| {
            page.read_with(cx, |p, _| {
                p.feed.older_read.is_reading() && p.feed.newer_read.is_reading()
            })
        });
        page.read_with(cx, |p, _| {
            assert!(p.feed.session(play_id_of(900)).is_none());
            assert!(p.feed.session(play_id_of(910)).is_none());
            assert!(p.feed.session(play_id_of(20)).is_some());
        });

        // 2) Change `what` to Artist while at 03-20: cancels all-music edge reads and
        // reloads the subject-filtered feed; releasing stale edges drops `920`/`930`.
        let epoch_before = page.read_with(cx, |p, _| p.feed.epoch);
        page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
        let _ = rel_old_2.send(());
        let _ = rel_new_2.send(());
        wait_for(cx, "artist feed settled on 03-20", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert_ne!(p.feed.epoch, epoch_before);
            assert_eq!(p.feed.what, artist);
            assert!(p.feed.session(play_id_of(920)).is_none());
            assert!(p.feed.session(play_id_of(930)).is_none());
            assert!(p.feed.session(play_id_of(30)).is_some());
        });

        // 3) Leave to Month and return to 2016-03-25.
        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 25), cx));
        wait_for(cx, "returned day 03-25 idle", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert!(p.feed.session(play_id_of(920)).is_none());
            assert!(p.feed.session(play_id_of(930)).is_none());
            assert!(p.feed.session(play_id_of(40)).is_some());
            assert_eq!(p.feed.pages.len(), 1);
        });
        let _ = asked;
    }

    #[gpui::test]
    fn sliding_window_evicts_distant_pages_and_rereads_on_scroll_back(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });

        // 5 pages of 35 plays each (~1600pt per page) with max_pages = 4, trim_guard = 200.
        let mk_page = |idx: u16, has_older: bool, has_newer: bool| {
            let date = format!("2016-03-{:02}", idx + 1);
            let start = idx * 40 + 1;
            let older = has_older.then(|| cursor_of(start, day_ms(&date, 10, 0)));
            let newer = has_newer.then(|| cursor_of(start + 34, day_ms(&date, 10, 34)));
            sessions_page_json(vec![dense_session(start, &date, 10, 35)], older, newer, 1)
        };

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.span:day:year",
                span_json(175, 5, 1, serde_json::json!([])),
            ),
            reply("history.sessions:date", mk_page(0, false, true)),
            reply("history.sessions:after", mk_page(1, true, true)),
            reply("history.sessions:after", mk_page(2, true, true)),
            reply("history.sessions:after", mk_page(3, true, true)),
            reply("history.sessions:after", mk_page(4, true, false)),
            // Re-read page 0 when scrolling back to the top!
            reply("history.sessions:before", mk_page(0, false, true)),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        page.update(cx, |p, _| {
            p.feed.max_pages = 4;
            p.feed.trim_guard = 200.;
        });
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 1), cx));
        wait_for(cx, "page 0 ready", |cx| is_idle(&page, cx));

        // Scroll steadily to the bottom across pages 1..=4 until page 4 loads and page 0 evicts.
        let scroll = page.read_with(cx, |p, _| p.scroll.clone());
        for _ in 0..4 {
            assert!(cx.refresh().is_ok());
            let target = page.read_with(cx, |p, _| (p.feed.total_height - 500.).max(0.));
            scroll.update(cx, |s, cx| s.jump(target - s.top(), 700., cx));
            wait_for(cx, "next page loaded", |cx| is_idle(&page, cx));
        }

        page.read_with(cx, |p, _| {
            assert_eq!(
                p.feed.pages.len(),
                4,
                "sliding window must stay bounded at max_pages"
            );
            assert!(
                p.feed.session(play_id_of(1)).is_none(),
                "oldest page 0 must be evicted once distant"
            );
            assert!(
                p.feed.session(play_id_of(161)).is_some(),
                "newest page 4 must be loaded"
            );
            assert!(
                p.feed.older_cursor().is_some(),
                "evicting front must expose retained page 1's server-issued older cursor"
            );
        });

        // Scroll back to the top -> triggers a fresh `before` read using
        // retained cursor & reloads page 0.
        scroll.update(cx, |s, cx| s.jump(-s.top(), 700., cx));
        wait_for(cx, "page 0 re-read on scroll back", |cx| is_idle(&page, cx));
        assert!(
            page.read_with(cx, |p, _| p.feed.session(play_id_of(1)).is_some()),
            "scrolling back must re-read evicted page 0"
        );
        assert!(
            asked
                .lock()
                .unwrap()
                .iter()
                .any(|(m, p)| m == "history.sessions" && p.get("before").is_some()),
            "scroll back must issue a `before` cursor request"
        );
    }

    #[gpui::test]
    fn strip_and_chip_follow_scroll_across_midnight_month_and_year_end(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });

        let span_24_25 = serde_json::json!({
            "plays": 40,
            "days": 2,
            "undated": 0,
            "todayDate": "2025-12-31",
            "series": [{ "name": "2024", "cohortYear": 2024, "plays": 40 }],
            "buckets": [
                {
                    "period": "2024-12", "plays": 20, "days": 1,
                    "layers": [{ "series": 0, "plays": 20 }],
                },
                {
                    "period": "2025-01", "plays": 20, "days": 1,
                    "layers": [{ "series": 0, "plays": 20 }],
                },
            ],
            "libraryRevision": 1,
        });
        let span_2024 = span_json(
            20,
            1,
            1,
            serde_json::json!([
                { "period": "2024-12-31", "plays": 20, "days": 1, "layers": [] }
            ]),
        );
        let span_2025 = span_json(
            20,
            1,
            1,
            serde_json::json!([
                { "period": "2025-01-01", "plays": 20, "days": 1, "layers": [] }
            ]),
        );

        // Overnight session: 10 plays on 2024-12-31 23:40..23:49, then
        // 10 plays on 2025-01-01 00:05..00:14.
        let mut plays = Vec::new();
        for i in 0..10u16 {
            plays.push(test_play_json(
                1 + i,
                "2024-12-31",
                23,
                40 + u32::from(i),
                i == 0,
                1,
            ));
        }
        for i in 0..10u16 {
            plays.push(test_play_json(
                11 + i,
                "2025-01-01",
                0,
                5 + u32::from(i),
                false,
                1,
            ));
        }
        let overnight = test_session_json(plays, Some(0), Some(0));

        let replies = vec![
            reply("history.span:all-month", span_24_25),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", span_2024),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![overnight], None, None, 1),
            ),
            reply("history.span:day:year", span_2025),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        let visits = Rc::new(std::cell::RefCell::new(Vec::<HistoryWhen>::new()));
        let syncs = Rc::new(std::cell::RefCell::new(Vec::<HistoryWhen>::new()));
        let visits_out = Rc::clone(&visits);
        let syncs_out = Rc::clone(&syncs);
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&page, move |_, event, _| match event {
                HistoryEvent::Visit { next, .. } => visits_out.borrow_mut().push(next.when),
                HistoryEvent::Sync(v) => syncs_out.borrow_mut().push(v.when),
                HistoryEvent::Notice(_) => {}
            })
        });
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2024, 12, 31), cx));
        wait_for(cx, "dec 31 loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());

        // Overnight session filed under Dec 31, with MidnightDivider for Jan 1.
        assert!(cx.debug_bounds("history-feed-day-2024-12-31").is_some());
        assert!(
            cx.debug_bounds("history-feed-midnight-2025-01-01")
                .is_some()
        );
        assert_eq!(visits.borrow().as_slice(), &[ymd(2024, 12, 31)]);

        // Scroll past midnight into 2025-01-01 -> `when` updates via Sync
        // (no new Visit!) and 2025 span loads.
        let jan1_y = page.read_with(cx, |p, _| {
            p.feed
                .offset_of(&FeedAnchorKey::Play(play_id_of(13)))
                .unwrap()
        });
        let scroll = page.read_with(cx, |p, _| p.scroll.clone());
        scroll.update(cx, |s, cx| s.jump(jan1_y - s.top(), 700., cx));
        wait_for(cx, "2025 year span loaded after year crossing", |cx| {
            is_idle(&page, cx)
        });
        assert!(cx.refresh().is_ok());

        assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2025, 1, 1));
        assert_eq!(
            visits.borrow().len(),
            1,
            "scrolling across midnight/month/year must emit Sync, never a new Visit"
        );
        assert!(syncs.borrow().contains(&ymd(2025, 1, 1)));
        assert!(
            page.read_with(cx, |p, _| p
                .find_year_span(&HistoryWhat::All, 2025)
                .is_some()),
            "crossing into 2025 must fetch 2025's daily span for the pinned strip"
        );
    }

    #[gpui::test]
    fn long_session_opens_two_way_without_moving_anchor_and_preserves_unknown_omitted(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });

        // 300-play session: initially truncated with unknown `omittedBefore`
        // (`None`) and `omittedAfter: Some(100)`.
        let initial_plays: Vec<Value> = (101..=200u16)
            .map(|i| {
                test_play_json(
                    i,
                    "2016-03-04",
                    10 + u32::from(i / 60),
                    u32::from(i % 60),
                    false,
                    1,
                )
            })
            .collect();
        let truncated = test_session_json(initial_plays, None, Some(100));

        // `history.session` open returns plays 101..=200 with BOTH `older` and `newer` cursors!
        let open_plays: Vec<Value> = (101..=200u16)
            .map(|i| {
                test_play_json(
                    i,
                    "2016-03-04",
                    10 + u32::from(i / 60),
                    u32::from(i % 60),
                    false,
                    1,
                )
            })
            .collect();
        let before_plays: Vec<Value> = (1..=100u16)
            .map(|i| {
                test_play_json(
                    i,
                    "2016-03-04",
                    8 + u32::from(i / 60),
                    u32::from(i % 60),
                    i == 1,
                    1,
                )
            })
            .collect();
        let after_plays: Vec<Value> = (201..=300u16)
            .map(|i| {
                test_play_json(
                    i,
                    "2016-03-04",
                    12 + u32::from(i / 60),
                    u32::from(i % 60),
                    false,
                    1,
                )
            })
            .collect();

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.span:day:year",
                span_json(
                    300,
                    1,
                    1,
                    serde_json::json!([
                        { "period": "2016-03-04", "plays": 300, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![truncated], None, None, 1),
            ),
            reply(
                "history.session:before",
                serde_json::json!({
                    "sessionStartPlayId": play_id_of(1).to_string(),
                    "startedAtMs": day_ms("2016-03-04", 8, 1),
                    "plays": before_plays,
                    "libraryRevision": 1
                }),
            ),
            reply(
                "history.session:after",
                serde_json::json!({
                    "endedAtMs": day_ms("2016-03-04", 17, 0),
                    "plays": after_plays,
                    "libraryRevision": 1
                }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "truncated session loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());

        // Unknown `omittedBefore: None` stays `None` (no invented count);
        // `omittedAfter` is `Some(100)`.
        page.read_with(cx, |p, _| {
            let mores: Vec<Option<u64>> = p
                .feed
                .items
                .iter()
                .filter_map(|item| match *item {
                    feed::FeedItem::MoreRow { omitted, .. } => Some(omitted),
                    _ => None,
                })
                .collect();
            assert_eq!(mores, vec![None, Some(100)]);
        });

        // Measure painted Y of play #103 BEFORE expanding (100 plays will be prepended above it!).
        let y_before = f32::from(play_bounds(cx, play_id_of(103)).unwrap().origin.y);

        // Expand one page Before, then one page After via `history.session` (`before` / `after`).
        let session_key = page.read_with(cx, |p, _| p.feed.pages[0].sessions[0].key);
        page.update(cx, |p, cx| {
            p.expand_session(session_key, GapTarget::Before, cx);
        });
        wait_for(cx, "before page expanded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let y_after = f32::from(play_bounds(cx, play_id_of(103)).unwrap().origin.y);
        assert!(
            (y_after - y_before).abs() < 0.5,
            "prepending 100 plays must preserve anchor Y ({y_before} -> {y_after})"
        );
        page.read_with(cx, |p, _| {
            assert_eq!(p.feed.pages[0].sessions[0].session.plays.len(), 200);
            assert_eq!(p.feed.pages[0].sessions[0].session.omitted_before, Some(0));
            assert_eq!(p.feed.pages[0].sessions[0].session.omitted_after, Some(100));
        });

        page.update(cx, |p, cx| {
            p.expand_session(session_key, GapTarget::After, cx);
        });
        wait_for(cx, "after page expanded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        page.read_with(cx, |p, _| {
            assert_eq!(p.feed.pages[0].sessions[0].session.plays.len(), 300);
            assert!(
                !p.feed
                    .items
                    .iter()
                    .any(|item| matches!(item, feed::FeedItem::MoreRow { .. })),
                "all More rows must disappear once server returns no cursor on either side"
            );
        });

        let session_calls: Vec<Value> = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "history.session")
            .map(|(_, p)| p.clone())
            .collect();
        assert_eq!(session_calls.len(), 2);
        assert!(session_calls[0].get("playId").is_none());
        assert!(session_calls[0].get("beforePlayId").is_some());
        assert!(session_calls[1].get("playId").is_none());
        assert!(session_calls[1].get("afterPlayId").is_some());
        let _ = open_plays;
    }

    #[gpui::test]
    fn empty_day_stands_between_nearest_older_and_newer_sessions(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });

        let mar01 = dense_session(1, "2016-03-01", 10, 5);
        let mar20 = dense_session(50, "2016-03-20", 18, 5);

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.span:day:year",
                span_json(
                    10,
                    2,
                    1,
                    serde_json::json!([
                        { "period": "2016-03-01", "plays": 5, "days": 1, "layers": [] },
                        { "period": "2016-03-20", "plays": 5, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply(
                "history.sessions:date",
                sessions_page_json(
                    vec![],
                    Some(cursor_of(5, day_ms("2016-03-01", 10, 4))),
                    Some(cursor_of(50, day_ms("2016-03-20", 18, 0))),
                    1,
                ),
            ),
            reply(
                "history.sessions:before",
                sessions_page_json(vec![mar01], None, None, 1),
            ),
            reply(
                "history.sessions:after",
                sessions_page_json(vec![mar20], None, None, 1),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        // Open silent day 2016-03-10 -> empty notice stands between Mar 1
        // (above) and Mar 20 (below).
        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 10), cx));
        wait_for(cx, "empty day and neighbors loaded", |cx| {
            is_idle(&page, cx)
        });
        assert!(cx.refresh().is_ok());

        assert!(cx.debug_bounds("history-feed-empty-2016-03-10").is_some());
        page.read_with(cx, |p, _| {
            let y_mar01 = p
                .feed
                .offset_of(&FeedAnchorKey::Day(
                    CalendarDate::parse_ymd("2016-03-01").unwrap(),
                ))
                .unwrap();
            let y_empty = p
                .feed
                .offset_of(&FeedAnchorKey::EmptyDay(
                    CalendarDate::parse_ymd("2016-03-10").unwrap(),
                ))
                .unwrap();
            let y_mar20 = p
                .feed
                .offset_of(&FeedAnchorKey::Day(
                    CalendarDate::parse_ymd("2016-03-20").unwrap(),
                ))
                .unwrap();
            assert!(
                y_mar01 < y_empty && y_empty < y_mar20,
                "empty day must stand between older and newer \
                 ({y_mar01} < {y_empty} < {y_mar20})"
            );
            assert_eq!(p.when, ymd(2016, 3, 10));
        });
        // Verify neither Older nor Newer was duplicated when landing on empty day.
        let before_cnt = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p)| m == "history.sessions" && p.get("before").is_some())
            .count();
        let after_cnt = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p)| m == "history.sessions" && p.get("after").is_some())
            .count();
        assert_eq!((before_cnt, after_cnt), (1, 1));

        // Stepping away from the empty day to an already-loaded neighbor clears the
        // empty-day notice instead of leaving it pinned inside the feed.
        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 1), cx));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-feed-empty-2016-03-10").is_none());
        assert!(page.read_with(cx, |p, _| p.feed.empty_day.is_none()));
    }

    #[gpui::test]
    fn day_restores_exact_play_and_offset_across_back_tab_return_and_library_reload(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });

        let ses_rev1 = dense_session(100, "2016-03-04", 10, 40);
        // After a new play arrives on 2016-03-04 (revision 2), session now has 41 plays!
        let ses_rev2 = dense_session(100, "2016-03-04", 10, 41);

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.span:day:year",
                span_json(
                    40,
                    1,
                    1,
                    serde_json::json!([
                        { "period": "2016-03-04", "plays": 40, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses_rev1.clone()], None, None, 1),
            ),
            // Back to Month, then Forward/restore Day via aroundPlayId:
            reply(
                "history.span:day_hour:month",
                span_json(40, 1, 1, serde_json::json!([])),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![ses_rev1], None, None, 1),
            ),
            // Library-change reload (rev 2) reloads via aroundPlayId keeping scroll anchored!
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply(
                "history.span:day:year",
                span_json(
                    41,
                    1,
                    2,
                    serde_json::json!([
                        { "period": "2016-03-04", "plays": 41, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply(
                "history.sessions:refresh",
                sessions_page_json(vec![ses_rev2], None, None, 2),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        // Open 2016-03-04, scroll to a mid-play offset (play #115 + 17px offset).
        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());

        let target_play = play_id_of(115);
        let desired_top = page.read_with(cx, |p, _| {
            p.feed.offset_of(&FeedAnchorKey::Play(target_play)).unwrap() - 17.
        });
        let scroll = page.read_with(cx, |p, _| p.scroll.clone());
        scroll.update(cx, |s, cx| s.jump(desired_top - s.top(), 700., cx));
        assert!(cx.refresh().is_ok());

        let painted_y = f32::from(play_bounds(cx, target_play).unwrap().origin.y);
        let saved_visit = page.read_with(cx, |p, cx| p.visit(cx));
        assert!(matches!(
            saved_visit.feed_anchor,
            Some(FeedAnchor {
                key: FeedAnchorKey::Play(_),
                ..
            })
        ));

        // Leave to Month (drops feed) then restore the saved Day visit -> uses
        // `aroundPlayId` & exact Y!
        page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
        wait_for(cx, "month loaded", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.restore(&saved_visit, cx));
        wait_for(cx, "day restored via aroundPlayId", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let restored_y = f32::from(play_bounds(cx, target_play).unwrap().origin.y);
        assert!(
            (restored_y - painted_y).abs() < 0.5,
            "Back/Forward restore must hit exact play + pixel offset ({painted_y} -> {restored_y})"
        );

        // Tab away and return (fresh) -> keeps exact painted Y with zero RPCs.
        let before_tab = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.seen(false, cx));
        page.update(cx, |p, cx| p.seen(true, cx));
        assert!(cx.refresh().is_ok());
        assert_eq!(asked.lock().unwrap().len(), before_tab);
        let tab_y = f32::from(play_bounds(cx, target_play).unwrap().origin.y);
        assert!((tab_y - painted_y).abs() < 0.5);

        // Library change reload (new play #140 arrives!) -> reloads via
        // `aroundPlayId` without jumping.
        page.update(cx, |p, cx| p.load_all(cx));
        wait_for(cx, "library reload finished", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let reload_y = f32::from(play_bounds(cx, target_play).unwrap().origin.y);
        assert!(
            (reload_y - painted_y).abs() < 0.5,
            "library reload must preserve exact play + pixel offset ({painted_y} -> {reload_y})"
        );
        assert_eq!(
            page.read_with(cx, |p, _| p.feed.total_plays()),
            41,
            "new play from library reload must appear in the feed"
        );
    }

    #[gpui::test]
    fn older_hub_drops_day_visit_to_all_time_and_rejects_opening_day(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (net, _) = gated_hub(
            Vec::new(),
            Some(descriptor_with_contract(ServerRole::Hub, 19, None)),
        );
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        let synced = Rc::new(std::cell::RefCell::new(Vec::<HistoryWhen>::new()));
        let synced_out = Rc::clone(&synced);
        let _sub = cx.update(|cx| {
            cx.subscribe(&page, move |_, event, _| {
                if let HistoryEvent::Sync(v) = event {
                    synced_out.borrow_mut().push(v.when);
                }
            })
        });
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "v19 stream", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);

        let visit = HistoryVisit {
            what: HistoryWhat::All,
            when: ymd(2016, 3, 4),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 0.,
            feed_anchor: Some(FeedAnchor {
                key: FeedAnchorKey::Play(play_id_of(1)),
                session_key: None,
                play_ms: None,
                offset: 12.,
            }),
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);
        assert_eq!(synced.borrow().as_slice(), &[HistoryWhen::AllTime]);
    }

    #[gpui::test]
    fn day_strip_click_selected_returns_to_month_and_closed_month_opens_first_active_day(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let year_span = span_json(
            30,
            3,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] },
                { "period": "2016-11-08", "plays": 10, "days": 1, "layers": [] },
                { "period": "2016-11-12", "plays": 10, "days": 1, "layers": [] }
            ]),
        );

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", year_span),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![dense_session(1, "2016-03-04", 10, 3)], None, None, 1),
            ),
            // Clicking closed Nov in Day view opens Nov's first active day (2016-11-08):
            reply(
                "history.sessions:date",
                sessions_page_json(vec![dense_session(20, "2016-11-08", 10, 3)], None, None, 1),
            ),
            // Clicking selected day 8 returns to Month(2016, 11):
            reply(
                "history.span:day_hour:month",
                span_json(
                    20,
                    2,
                    1,
                    serde_json::json!([
                        { "period": "2016-11-08", "plays": 10, "days": 1, "layers": [] },
                        { "period": "2016-11-12", "plays": 10, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "mar 4 loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-strip-day-on").is_some());

        // Click closed month Nov -> opens 2016-11-08 (first active day of Nov).
        let nov_slot = cx.debug_bounds("history-strip-month-2016-11").unwrap();
        cx.simulate_click(nov_slot.center(), gpui::Modifiers::none());
        wait_for(cx, "nov 8 loaded", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2016, 11, 8));
        assert!(cx.refresh().is_ok());

        // Click the already-selected day 8 -> returns to Month(2016, 11).
        let day_8 = cx.debug_bounds("history-strip-day-8").unwrap();
        cx.simulate_click(day_8.center(), gpui::Modifiers::none());
        wait_for(cx, "returned to month nov", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 11));
    }

    #[gpui::test]
    fn day_steps_across_silent_year_gap_and_play_row_subject_keeps_day(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let mut span_2018 = span_json(
            10,
            1,
            1,
            serde_json::json!([
                { "period": "2018-03-02", "plays": 10, "days": 1, "layers": [] }
            ]),
        );
        span_2018["previousDate"] = serde_json::json!("2016-11-08");
        let span_2016 = span_json(
            10,
            2,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 4, "days": 1, "layers": [] },
                { "period": "2016-11-08", "plays": 6, "days": 1, "layers": [] }
            ]),
        );
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open 2018-03-02
            reply("history.span:day:year", span_2018),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![dense_session(1, "2018-03-02", 10, 3)], None, None, 1),
            ),
            // Step earlier across silent 2017 -> fetches 2016 daily span -> lands on 2016-11-08!
            reply("history.span:day:year", span_2016.clone()),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![dense_session(20, "2016-11-08", 10, 30)], None, None, 1),
            ),
            // Choosing artist from play row keeps Day(2016-11-08) and reloads feed
            // scoped to Alder anchored around the reading play!
            reply("history.span:month", month_span_json(6, 1, "2016-11", 1)),
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![dense_session(20, "2016-11-08", 10, 30)], None, None, 1),
            ),
            // Back to All music reloads All music around the saved anchor:
            reply(
                "history.sessions:around",
                sessions_page_json(vec![dense_session(20, "2016-11-08", 10, 30)], None, None, 1),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2018, 3, 2), cx));
        wait_for(cx, "2018-03-02 loaded", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.can_step(-1) && !p.can_step(1)));

        // Step earlier crosses silent 2017 into 2016-11-08 (last active day of 2016).
        page.update(cx, |p, cx| p.step_when(-1, cx));
        wait_for(cx, "stepped across gap to 2016-11-08", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.when == ymd(2016, 11, 8))
        });
        assert!(cx.refresh().is_ok());

        // Scroll partway down 2016-11-08, then choose an artist from a play row:
        page.read_with(cx, |p, _| p.scroll.clone())
            .update(cx, |s, cx| s.jump(220., 800., cx));
        let top_before = page.read_with(cx, |p, cx| p.scroll.read(cx).top());
        assert!(top_before > 100.);
        let visit_before = page.read_with(cx, |p, cx| p.visit(cx));

        let alder = artist_what("Alder", None);
        page.update(cx, |p, cx| p.choose_what(alder.clone(), false, cx));
        wait_for(cx, "play row artist chosen at day", |cx| is_idle(&page, cx));
        let last_session_params = asked
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, _)| m == "history.sessions")
            .unwrap()
            .1
            .clone();
        assert_eq!(
            last_session_params["scope"]["subject"],
            serde_json::to_value(alder.subject().unwrap()).unwrap(),
            "choosing music at a Day must reload the feed with scope.subject set"
        );
        assert!(last_session_params.get("aroundPlayId").is_some());
        page.read_with(cx, |p, cx| {
            assert_eq!(p.when, ymd(2016, 11, 8));
            assert_eq!(p.what, alder);
            assert_eq!(p.feed.what, alder);
            assert!(p.feed.settled);
            assert!((p.scroll.read(cx).top() - top_before).abs() < 0.5);
        });

        // Restoring Back to All music reloads All music around the saved anchor.
        page.update(cx, |p, cx| p.restore(&visit_before, cx));
        wait_for(cx, "restored All music at 2016-11-08", |cx| {
            is_idle(&page, cx)
        });
        page.read_with(cx, |p, cx| {
            assert_eq!(p.what, HistoryWhat::All);
            assert_eq!(p.feed.what, HistoryWhat::All);
            assert!((p.scroll.read(cx).top() - top_before).abs() < 0.5);
        });
    }

    #[gpui::test]
    fn day_steppers_wait_for_current_year_span_and_stay_disabled_on_failure(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_2016 = span_json(
            20,
            2,
            1,
            serde_json::json!([
                { "period": "2016-03-10", "plays": 10, "days": 1, "layers": [] },
                { "period": "2016-03-20", "plays": 10, "days": 1, "layers": [] },
            ]),
        );

        // Part 1: direct restore to 2016-03-10 while 2016's daily span is gated.
        let (rel_2016, gate_2016) = oneshot::channel();
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            GatedReply {
                method: "history.span:day:year",
                outcome: Ok(span_2016.clone()),
                gate: Some(gate_2016),
            },
            reply(
                "history.sessions:date",
                sessions_page_json(vec![dense_session(1, "2016-03-10", 10, 4)], None, None, 1),
            ),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![dense_session(20, "2016-03-20", 10, 4)], None, None, 1),
            ),
        ];
        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, vcx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        link.update(vcx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(vcx, "all time loaded", |cx| is_idle(&page, cx));

        let visit = HistoryVisit {
            when: ymd(2016, 3, 10),
            ..HistoryVisit::default()
        };
        page.update(vcx, |p, cx| p.restore(&visit, cx));
        wait_for(vcx, "feed settled while 2016 span still gated", |cx| {
            page.read_with(cx, |p, _| p.feed.settled && p.year_river.is_reading())
        });
        page.read_with(vcx, |p, _| {
            assert!(
                !p.can_step(-1) && !p.can_step(1),
                "day steppers must stay disabled until the current year's span is loaded"
            );
        });

        let _ = rel_2016.send(());
        wait_for(vcx, "2016 span loaded", |cx| is_idle(&page, cx));
        page.read_with(vcx, |p, _| {
            assert!(!p.can_step(-1));
            assert!(p.can_step(1));
        });
        page.update(vcx, |p, cx| p.step_when(1, cx));
        wait_for(vcx, "stepped to 2016-03-20 in same year", |cx| {
            is_idle(&page, cx)
        });
        assert_eq!(page.read_with(vcx, |p, _| p.when), ymd(2016, 3, 20));

        // Part 2: 2016's daily span fails -> steppers stay disabled; after retry they enable.
        let replies_fail = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            err_reply("history.span:day:year", ErrorCode::Internal, "span down"),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![dense_session(1, "2016-03-10", 10, 4)], None, None, 1),
            ),
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![dense_session(20, "2016-03-20", 10, 4)], None, None, 1),
            ),
        ];
        let (net2, _) = gated_hub(replies_fail, None);
        let link2 = cx.update(crate::link::unlinked);
        let (page2, cx2) = cx.add_window_view(|_, cx| shown_page(&link2, cx));
        link2.update(cx2, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net2))));
        wait_for(cx2, "all time loaded", |cx| is_idle(&page2, cx));
        page2.update(cx2, |p, cx| p.restore(&visit, cx));
        wait_for(cx2, "failed year span settled", |cx| is_idle(&page2, cx));
        page2.read_with(cx2, |p, _| {
            assert!(p.year_span_problem().is_some());
            assert!(
                !p.can_step(-1) && !p.can_step(1),
                "failed year span must keep day steppers disabled instead of skipping to 2018"
            );
        });
        page2.update(cx2, |p, cx| p.retry_year_span(cx));
        wait_for(cx2, "retried year span loaded", |cx| is_idle(&page2, cx));
        assert!(page2.read_with(cx2, |p, _| p.can_step(1)));
        page2.update(cx2, |p, cx| p.step_when(1, cx));
        wait_for(cx2, "stepped after retry to 2016-03-20", |cx| {
            is_idle(&page2, cx)
        });
        assert_eq!(page2.read_with(cx2, |p, _| p.when), ymd(2016, 3, 20));
    }

    #[gpui::test]
    fn live_restore_honours_saved_anchor_offset_and_reading_line_switches_day(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_2016 = span_json(
            40,
            2,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 20, "days": 1, "layers": [] },
                { "period": "2016-03-05", "plays": 20, "days": 1, "layers": [] },
            ]),
        );
        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:date",
                sessions_page_json(
                    vec![
                        dense_session(1, "2016-03-04", 10, 20),
                        dense_session(50, "2016-03-05", 10, 20),
                    ],
                    None,
                    None,
                    1,
                ),
            ),
        ];
        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(600.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());

        // Reading-line offset (40pt) decides when the observer switches `when` to Mar 5.
        let y_mar5 = page.read_with(cx, |p, _| {
            p.feed
                .offset_of(&FeedAnchorKey::Day(
                    CalendarDate::parse_ymd("2016-03-05").unwrap(),
                ))
                .unwrap()
        });
        let scroll = page.read_with(cx, |p, _| p.scroll.clone());
        let above_line = y_mar5 - feed::READING_LINE_OFFSET - 2.;
        scroll.update(cx, |s, cx| s.jump(above_line - s.top(), 600., cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2016, 3, 4));
        scroll.update(cx, |s, cx| s.jump(4., 600., cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2016, 3, 5));

        // Capture a visit with a non-zero play anchor offset (17pt inside play #10),
        // scroll away, then live-restore and verify exact offset with zero RPCs.
        let y_p10 = page.read_with(cx, |p, _| {
            p.feed
                .offset_of(&FeedAnchorKey::Play(play_id_of(10)))
                .unwrap()
        });
        let saved_top = y_p10 + 17.;
        scroll.update(cx, |s, cx| s.jump(saved_top - s.top(), 600., cx));
        let visit = page.read_with(cx, |p, cx| p.visit(cx));
        assert!(matches!(
            &visit.feed_anchor,
            Some(FeedAnchor { key, offset, .. })
                if *key == FeedAnchorKey::Play(play_id_of(10)) && (*offset + 17.).abs() < 0.5
        ));

        scroll.update(cx, |s, cx| s.jump(y_mar5 - s.top(), 600., cx));
        let calls_before = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.restore(&visit, cx));
        assert_eq!(
            asked.lock().unwrap().len(),
            calls_before,
            "live restore inside loaded feed must issue zero RPCs"
        );
        let restored_top = page.read_with(cx, |p, cx| p.scroll.read(cx).top());
        assert!(
            (restored_top - saved_top).abs() < 0.5,
            "live restore must honour saved offset ({saved_top} vs {restored_top})"
        );
    }

    #[gpui::test]
    fn long_session_3000_plays_bounded_both_ends_and_early_stop_never_complete(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        const TOTAL: usize = 3_000;
        const MAX_PLAYS_BOUND: usize = 1_200;

        let play_id_u32 = |i: usize| -> PlayId {
            let mut bytes = [0u8; 16];
            bytes[12..16].copy_from_slice(&(i as u32 + 1).to_be_bytes());
            Id::from_bytes(bytes).into()
        };
        let play_ms = |i: usize| -> i64 { day_ms("2016-03-04", 0, 0) + (i as i64) * 20_000 };
        let make_play_json = move |i: usize| -> Value {
            let pid = play_id_u32(i);
            let start = play_id_u32(0);
            let mins = (i * 20) / 60;
            let day_idx = mins / (24 * 60);
            let date = format!("2016-03-{:02}", 4 + day_idx);
            let hour = ((mins / 60) % 24) as u32;
            serde_json::to_value(HistorySessionPlay {
                play: ritornel_contract::HistoryPlay {
                    play: ritornel_contract::Play {
                        play_id: pid,
                        played_at_ms: Some(play_ms(i)),
                        local_date: Some(date),
                        local_hour: Some(hour),
                        zone_name: Some("UTC".into()),
                        utc_offset_minutes: Some(0),
                        clock_basis: "server_wall".into(),
                        track: ritornel_contract::PlayedTrack {
                            track_id: None,
                            recording_id: None,
                            title: Some(format!("Track {i}")),
                            artist: Some("Alder".into()),
                            album: Some("Marathon".into()),
                            song_subject: None,
                            artist_subject: None,
                            album_subject: None,
                            image_id: None,
                            dominant_color: None,
                        },
                        played_ms: Some(20_000),
                        duration_ms: Some(20_000),
                        outcome: ritornel_contract::PlayOutcome::Listened,
                        counts: true,
                        excluded: false,
                        captures: Vec::new(),
                    },
                    session_start: i == 0,
                    session_start_play_id: Some(start),
                    first_song_play: false,
                    first_artist_play: false,
                },
                position: Some(i as u64),
                omitted_before: None,
                matched: None,
            })
            .unwrap()
        };

        // Simulated server handling `history.sessions` (middle 50 plays) and `history.session`
        // (`before`/`after` 500-play pages) for a 3,000-play session.
        let (send, mut calls) = tokio::sync::mpsc::channel::<String>(64);
        let (answer, receive) = tokio::sync::mpsc::channel::<String>(64);
        let _guard = crate::net::rt().enter();
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let all_ids: Vec<PlayId> = (0..TOTAL).map(play_id_u32).collect();
        let all_ids_bg = all_ids.clone();
        crate::net::rt().spawn(async move {
            while let Some(text) = calls.recv().await {
                let Ok(Frame::Request(req)) = Frame::decode(&text) else {
                    continue;
                };
                let params = req.params.clone().unwrap_or(Value::Null);
                let result = match req.method.as_str() {
                    "history.span" => {
                        if params["by"] == "month" {
                            Ok(two_year_gap_span_json(1))
                        } else {
                            let bucket = serde_json::json!({
                                "period": "2016-03-04",
                                "plays": TOTAL as u64,
                                "days": 1,
                                "layers": [],
                            });
                            Ok(span_json(TOTAL as u64, 1, 1, serde_json::json!([bucket])))
                        }
                    }
                    "history.artists" => {
                        Ok(serde_json::json!({ "artists": [], "total": 0, "libraryRevision": 1 }))
                    }
                    "history.albums" => {
                        Ok(serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 }))
                    }
                    "history.songs" => {
                        Ok(serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }))
                    }
                    "history.sessions" => {
                        let mid: Vec<Value> = (1475..1525).map(&make_play_json).collect();
                        Ok(sessions_page_json(
                            vec![serde_json::json!({
                                "sessionStartPlayId": play_id_u32(0).to_string(),
                                "playCount": TOTAL as u64,
                                "startedAtMs": play_ms(0),
                                "endedAtMs": play_ms(TOTAL - 1),
                                "omittedBefore": 1475,
                                "omittedAfter": 1475,
                                "plays": mid,
                            })],
                            None,
                            None,
                            1,
                        ))
                    }
                    "history.session" => {
                        let limit = params["limit"].as_u64().unwrap_or(500) as usize;
                        if let Some(after_id) = params["afterPlayId"].as_str() {
                            let idx = all_ids_bg
                                .iter()
                                .position(|id| id.to_string() == after_id)
                                .unwrap();
                            let start = idx + 1;
                            let end = (start + limit).min(TOTAL);
                            let plays: Vec<Value> = (start..end).map(&make_play_json).collect();
                            let newer = (end < TOTAL).then(|| play_id_u32(end - 1).to_string());
                            Ok(serde_json::json!({
                                "sessionStartPlayId": play_id_u32(0).to_string(),
                                "playCount": TOTAL as u64,
                                "startedAtMs": play_ms(0),
                                "endedAtMs": (end == TOTAL).then(|| play_ms(TOTAL - 1)),
                                "omittedAfter": (TOTAL - end) as u64,
                                "plays": plays,
                                "newerPlayId": newer,
                                "libraryRevision": 1,
                            }))
                        } else if let Some(before_id) = params["beforePlayId"].as_str() {
                            let idx = all_ids_bg
                                .iter()
                                .position(|id| id.to_string() == before_id)
                                .unwrap();
                            let end = idx;
                            let start = end.saturating_sub(limit);
                            let plays: Vec<Value> = (start..end).map(&make_play_json).collect();
                            let older = (start > 0).then(|| play_id_u32(start).to_string());
                            Ok(serde_json::json!({
                                "sessionStartPlayId": play_id_u32(0).to_string(),
                                "playCount": TOTAL as u64,
                                "startedAtMs": play_ms(0),
                                "omittedBefore": start as u64,
                                "plays": plays,
                                "olderPlayId": older,
                                "libraryRevision": 1,
                            }))
                        } else {
                            Err(RpcError::new(ErrorCode::Internal, "missing anchor"))
                        }
                    }
                    _ => Err(RpcError::new(ErrorCode::Internal, "unexpected")),
                };
                let frame = Frame::Response(Response {
                    id: Some(req.id),
                    outcome: result,
                })
                .encode();
                let _ = answer.send(frame).await;
            }
        });
        let net = Net::satellite(client, true);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(600.)));
        page.update(cx, |p, _| {
            p.feed.max_plays = MAX_PLAYS_BOUND;
            p.feed.trim_guard = 200.;
        });
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "middle of 3000-play session loaded", |cx| {
            is_idle(&page, cx)
        });
        assert!(cx.refresh().is_ok());

        let assert_invariants = |page: &Entity<HistoryPage>, cx: &mut gpui::VisualTestContext| {
            page.read_with(cx, |p, _| {
                let total_loaded = p.feed.total_plays();
                assert!(
                    total_loaded <= MAX_PLAYS_BOUND,
                    "loaded plays {total_loaded} exceeded bound {MAX_PLAYS_BOUND}"
                );
                let s = &p.feed.pages[0].sessions[0].session;
                let before = s.omitted_before.unwrap() as usize;
                let after = s.omitted_after.unwrap() as usize;
                assert_eq!(before + s.plays.len() + after, TOTAL);
                let got: Vec<PlayId> = s.plays.iter().map(|e| e.play.play.play_id).collect();
                assert_eq!(got, all_ids[before..before + s.plays.len()]);
            });
        };
        assert_invariants(&page, cx);

        // Open `After` once -> expands exactly ONE page (500 plays), leaving 975 remaining
        // (early stop never shows complete!).
        let key = page.read_with(cx, |p, _| p.feed.pages[0].sessions[0].key);
        page.update(cx, |p, cx| p.expand_session(key, GapTarget::After, cx));
        wait_for(cx, "first after page loaded", |cx| is_idle(&page, cx));
        assert_invariants(&page, cx);
        page.read_with(cx, |p, _| {
            let s = &p.feed.pages[0].sessions[0].session;
            assert_eq!(s.omitted_before, Some(1475));
            assert_eq!(s.omitted_after, Some(975));
        });

        // Scroll down to the true bottom end of the 3,000-play session.
        let scroll = page.read_with(cx, |p, _| p.scroll.clone());
        for _ in 0..10 {
            let (done, bottom_y) = page.read_with(cx, |p, _| {
                let s = &p.feed.pages[0].sessions[0].session;
                (s.omitted_after == Some(0), p.feed.total_height)
            });
            if done {
                break;
            }
            scroll.update(cx, |s, cx| s.jump(bottom_y - s.top(), 600., cx));
            wait_for(cx, "scrolling down 3000-play session", |cx| {
                is_idle(&page, cx)
            });
            assert_invariants(&page, cx);
        }
        page.read_with(cx, |p, _| {
            let s = &p.feed.pages[0].sessions[0].session;
            assert_eq!(s.omitted_after, Some(0));
            assert_eq!(
                s.plays.last().unwrap().play.play.play_id,
                all_ids[TOTAL - 1]
            );
            assert!(s.omitted_before.unwrap() >= (TOTAL - MAX_PLAYS_BOUND) as u64);
        });

        // Scroll all the way back up to the true start of the 3,000-play session.
        for _ in 0..12 {
            let done = page.read_with(cx, |p, _| {
                p.feed.pages[0].sessions[0].session.omitted_before == Some(0)
            });
            if done {
                break;
            }
            scroll.update(cx, |s, cx| s.jump(-s.top(), 600., cx));
            wait_for(cx, "scrolling up 3000-play session", |cx| {
                is_idle(&page, cx)
            });
            assert_invariants(&page, cx);
        }
        page.read_with(cx, |p, _| {
            let s = &p.feed.pages[0].sessions[0].session;
            assert_eq!(s.omitted_before, Some(0));
            assert_eq!(s.plays.first().unwrap().play.play.play_id, all_ids[0]);
            assert!(s.omitted_after.unwrap() >= (TOTAL - MAX_PLAYS_BOUND) as u64);
        });
    }

    #[gpui::test]
    fn failed_or_early_stopped_session_expansion_never_marks_complete_and_unknown_start_anchors(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_2016 = span_json(
            20,
            2,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] },
                { "period": "2016-03-05", "plays": 10, "days": 1, "layers": [] },
            ]),
        );
        // Truncated overnight session whose start is initially unknown (`startedAtMs: None`,
        // `omittedBefore: None`), filed under Mar 5 until `Before` reaches Mar 4 23:30.
        let initial_plays: Vec<Value> = (10..15)
            .map(|i| test_play_json(i, "2016-03-05", 0, u32::from(i), false, 1))
            .collect();
        let truncated = serde_json::json!({
            "omittedAfter": 50,
            "plays": initial_plays,
        });
        let mar4_plays: Vec<Value> = (1..10)
            .map(|i| test_play_json(i, "2016-03-04", 23, 30 + u32::from(i), i == 1, 1))
            .collect();

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![truncated], None, None, 1),
            ),
            // 1. After expansion fails -> omittedAfter stays Some(50), never Some(0):
            err_reply("history.session:after", ErrorCode::Internal, "busy"),
            // 2. Before expansion discovers Mar 4 start -> re-files without moving Mar 5:
            reply(
                "history.session:before",
                serde_json::json!({
                    "sessionStartPlayId": play_id_of(1).to_string(),
                    "startedAtMs": day_ms("2016-03-04", 23, 31),
                    "plays": mar4_plays,
                    "libraryRevision": 1
                }),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(600.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 5), cx));
        wait_for(cx, "truncated overnight session loaded", |cx| {
            is_idle(&page, cx)
        });
        assert!(cx.refresh().is_ok());

        let mar4 = CalendarDate::parse_ymd("2016-03-04").unwrap();
        let mar5 = CalendarDate::parse_ymd("2016-03-05").unwrap();
        let key = page.read_with(cx, |p, _| {
            let fs = &p.feed.pages[0].sessions[0];
            assert_eq!(fs.filed_date(), Some(mar5));
            fs.key
        });

        // Failed After expansion must NOT mark omitted_after as Some(0).
        page.update(cx, |p, cx| p.expand_session(key, GapTarget::After, cx));
        wait_for(cx, "failed expand settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            let fs = &p.feed.pages[0].sessions[0];
            assert_eq!(fs.session.omitted_after, Some(50));
            assert!(fs.expand_error(GapTarget::After).is_some());
            assert!(fs.expand_error(GapTarget::Before).is_none());
        });

        // Record painted Y of Mar 5 play #10, then expand Before reaching Mar 4 start:
        assert!(cx.refresh().is_ok());
        let y_before = f32::from(play_bounds(cx, play_id_of(10)).unwrap().origin.y);
        page.update(cx, |p, cx| p.expand_session(key, GapTarget::Before, cx));
        wait_for(cx, "before start discovered", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let y_after = f32::from(play_bounds(cx, play_id_of(10)).unwrap().origin.y);
        assert!(
            (y_after - y_before).abs() < 0.5,
            "re-filing under discovered start must not move plays ({y_before} -> {y_after})"
        );
        page.read_with(cx, |p, _| {
            let fs = &p.feed.pages[0].sessions[0];
            assert_eq!(fs.filed_date(), Some(mar4));
            assert_eq!(fs.session.omitted_before, Some(0));
            assert_eq!(fs.session.omitted_after, Some(50));
        });
    }

    fn single_play_session_json(
        id: u16,
        day: &str,
        hour: i8,
        min: i8,
        omitted_after: u64,
        play_count: u64,
    ) -> Value {
        serde_json::json!({
            "sessionStartPlayId": play_id_of(id).to_string(),
            "startedAtMs": day_ms(day, hour, min),
            "endedAtMs": day_ms(day, hour, min + 3),
            "playCount": play_count,
            "omittedBefore": 0,
            "omittedAfter": omitted_after,
            "plays": [test_play_json(id, day, hour as u32, min as u32, true, 0)],
        })
    }

    #[gpui::test]
    fn day_with_both_stream_and_year_span_failed_shows_single_retry_that_retries_both(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let ses_2016 = single_play_session_json(1, "2016-03-04", 10, 0, 0, 1);
        let span_2016 = span_json(
            5,
            2,
            1,
            serde_json::json!([
                {"period": "2016-03-04", "plays": 3, "days": 1, "layers": []},
                {"period": "2016-03-05", "plays": 2, "days": 1, "layers": []}
            ]),
        );
        let replies = vec![
            // Restoring directly to Day(2016-03-04) while BOTH stream & year span fail:
            err_reply("history.span:all-month", ErrorCode::Internal, "stream down"),
            err_reply("history.span:day:year", ErrorCode::Internal, "span down"),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses_2016], None, None, 1),
            ),
            // Retry recovers BOTH stream & year span:
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.span:day:year", span_2016),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| HistoryPage::new_dormant(&followed, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        let visit = HistoryVisit {
            when: ymd(2016, 3, 4),
            ..HistoryVisit::default()
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        page.update(cx, |p, cx| p.seen(true, cx));
        wait_for(
            cx,
            "day settled with both stream and year span failed",
            |cx| is_idle(&page, cx),
        );
        assert!(cx.refresh().is_ok());

        // Must render the pinned retry notice (never stranded on a placeholder without retry).
        assert!(
            cx.debug_bounds("history-month-strip-notice").is_some(),
            "Day must draw a retry notice when both stream and year span fail"
        );
        assert!(cx.debug_bounds("history-month-strip-placeholder").is_none());
        assert!(!page.read_with(cx, |p, _| p.can_step(1)));

        // Retrying retries BOTH all-music span (month) and year span (day) and restores strip.
        let before = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.retry_problem(ProblemSource::Stream, cx));
        wait_for(cx, "retry recovered both reads", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let retry_calls = &asked.lock().unwrap()[before..];
        assert!(
            retry_calls
                .iter()
                .any(|(m, p)| m == "history.span" && p["by"] == "month")
        );
        assert!(
            retry_calls
                .iter()
                .any(|(m, p)| m == "history.span" && p["by"] == "day")
        );
        assert!(cx.debug_bounds("history-month-strip").is_some());
        assert!(page.read_with(cx, |p, _| p.can_step(1)));
    }

    #[gpui::test]
    fn jumping_in_window_from_silent_day_does_not_resurrect_empty_notice_on_edge_load(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let span_2016 = span_json(
            4,
            3,
            1,
            serde_json::json!([
                {"period": "2016-03-03", "plays": 1, "days": 1, "layers": []},
                {"period": "2016-03-05", "plays": 1, "days": 1, "layers": []},
                {"period": "2016-03-06", "plays": 2, "days": 1, "layers": []}
            ]),
        );
        let c = |b: u16, day: &str| {
            serde_json::json!({
                "playedAtMs": day_ms(day, 10, 0),
                "playId": play_id_of(b).to_string()
            })
        };
        let ses = |base: u16, day: &str| {
            let plays: Vec<Value> = (0..25u16)
                .map(|j| test_play_json(base * 30 + j + 1, day, 10, u32::from(j), j == 0, 1))
                .collect();
            serde_json::json!({
                "sessionStartPlayId": play_id_of(base * 30 + 1).to_string(),
                "startedAtMs": day_ms(day, 10, 0),
                "endedAtMs": day_ms(day, 10, 24),
                "playCount": 25,
                "omittedBefore": 0,
                "omittedAfter": 0,
                "plays": plays,
            })
        };
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            // Land on silent Mar 4 with older Mar 3 and newer Mar 5:
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:date",
                sessions_page_json(
                    Vec::new(),
                    Some(c(1, "2016-03-03")),
                    Some(c(2, "2016-03-05")),
                    1,
                ),
            ),
            reply(
                "history.sessions:before",
                sessions_page_json(
                    vec![ses(1, "2016-03-03")],
                    None,
                    Some(c(2, "2016-03-05")),
                    1,
                ),
            ),
            reply(
                "history.sessions:after",
                sessions_page_json(
                    vec![ses(2, "2016-03-05")],
                    Some(c(1, "2016-03-03")),
                    Some(c(3, "2016-03-06")),
                    1,
                ),
            ),
            // Subsequent newer edge load (Mar 6) after jumping in-window to Mar 5:
            reply(
                "history.sessions:after",
                sessions_page_json(
                    vec![ses(3, "2016-03-06")],
                    Some(c(2, "2016-03-05")),
                    None,
                    1,
                ),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "silent day + neighbours loaded", |cx| {
            is_idle(&page, cx)
        });
        assert!(page.read_with(cx, |p, _| p.feed.empty_day.is_some()));

        // Jump within the loaded window to Mar 5 (triggers Mar 6 newer edge load):
        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 5), cx));
        wait_for(cx, "jumped to Mar 5 and loaded Mar 6 edge", |cx| {
            is_idle(&page, cx)
        });
        page.read_with(cx, |p, _| {
            assert_eq!(p.feed.empty_day, None, "old empty day must not resurrect");
            assert_eq!(p.feed.landed_empty_day, None);
            assert!(
                !p.feed
                    .items
                    .iter()
                    .any(|it| matches!(it, FeedItem::EmptyDayNotice { .. }))
            );
        });
    }

    #[gpui::test]
    fn session_expand_no_progress_empty_or_same_cursor_stops_prefetch_until_click(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let span_2016 = span_json(
            5,
            1,
            1,
            serde_json::json!([{"period": "2016-03-04", "plays": 5, "days": 1, "layers": []}]),
        );
        let ses = single_play_session_json(10, "2016-03-04", 12, 0, 20, 21);
        let same_id = play_id_of(10).to_string();
        let next_id = play_id_of(11).to_string();
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses], None, None, 1),
            ),
            // Case 1: empty page with non-null anchor -> no progress -> recoverable error:
            reply(
                "history.session:after",
                serde_json::json!({
                    "sessionStartPlayId": play_id_of(10).to_string(),
                    "playCount": 21,
                    "plays": [],
                    "olderPlayId": null,
                    "newerPlayId": next_id,
                    "omittedAfter": 20,
                    "libraryRevision": 1
                }),
            ),
            // Case 2: non-empty page whose returned anchor equals the sent anchor -> no progress:
            reply(
                "history.session:after",
                serde_json::json!({
                    "sessionStartPlayId": play_id_of(10).to_string(),
                    "playCount": 21,
                    "plays": [test_play_json(11, "2016-03-04", 12, 1, false, 1)],
                    "olderPlayId": null,
                    "newerPlayId": same_id,
                    "omittedAfter": 19,
                    "libraryRevision": 1
                }),
            ),
            // Case 3: explicit click retry recovers when server returns terminal page:
            reply(
                "history.session:after",
                serde_json::json!({
                    "sessionStartPlayId": play_id_of(10).to_string(),
                    "playCount": 2,
                    "plays": [test_play_json(11, "2016-03-04", 12, 1, false, 1)],
                    "olderPlayId": null,
                    "newerPlayId": null,
                    "omittedAfter": 0,
                    "libraryRevision": 1
                }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
        let key = page.read_with(cx, |p, _| p.feed.pages[0].sessions[0].key);

        // 1. Empty page with cursor -> error recorded, scroll prefetch does NOT re-call.
        page.update(cx, |p, cx| p.expand_session(key, GapTarget::After, cx));
        wait_for(cx, "empty expand settled", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| {
            p.feed.pages[0].sessions[0]
                .expand_error(GapTarget::After)
                .is_some()
        }));
        let count_after_1 = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "history.session")
            .count();
        page.update(cx, |p, cx| p.maybe_prefetch_feed(0., 700., true, cx));
        cx.run_until_parked();
        assert_eq!(
            asked
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| m == "history.session")
                .count(),
            count_after_1,
            "scroll prefetch must not loop after an empty non-terminal page"
        );

        // 2. Same cursor returned -> error recorded, scroll prefetch does NOT re-call.
        page.update(cx, |p, cx| p.expand_session(key, GapTarget::After, cx));
        wait_for(cx, "same-cursor expand settled", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| {
            p.feed.pages[0].sessions[0]
                .expand_error(GapTarget::After)
                .is_some()
        }));
        let count_after_2 = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "history.session")
            .count();
        page.update(cx, |p, cx| p.maybe_prefetch_feed(0., 700., true, cx));
        cx.run_until_parked();
        assert_eq!(
            asked
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| m == "history.session")
                .count(),
            count_after_2,
            "scroll prefetch must not loop after a repeated cursor"
        );

        // 3. Explicit click retry completes cleanly.
        page.update(cx, |p, cx| p.expand_session(key, GapTarget::After, cx));
        wait_for(cx, "final expand settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            let fs = &p.feed.pages[0].sessions[0];
            assert!(fs.expand_error(GapTarget::After).is_none());
            assert_eq!(fs.session.omitted_after, Some(0));
        });
    }

    #[gpui::test]
    fn clicking_play_row_song_or_album_leaves_album_artist_unset_until_about_arrives(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let guest_sub = HistorySubject::Artist {
            artist_id: None,
            key: Some("guest".into()),
        };
        let album_sub = HistorySubject::Album {
            album: None,
            artist_key: Some("compilation".into()),
            key: Some("anthology".into()),
        };
        let song_sub = HistorySubject::Song {
            recording_id: None,
            artist_key: Some("guest".into()),
            title_key: Some("duet".into()),
        };
        let mut play = test_play_json(1, "2016-03-04", 10, 0, true, 1);
        play["track"]["title"] = serde_json::json!("Duet");
        play["track"]["artist"] = serde_json::json!("Guest Artist");
        play["track"]["album"] = serde_json::json!("Anthology");
        play["track"]["artistSubject"] = serde_json::to_value(&guest_sub).unwrap();
        play["track"]["albumSubject"] = serde_json::to_value(&album_sub).unwrap();
        play["track"]["songSubject"] = serde_json::to_value(&song_sub).unwrap();
        let ses = serde_json::json!({
            "sessionStartPlayId": play_id_of(1).to_string(),
            "startedAtMs": day_ms("2016-03-04", 10, 0),
            "endedAtMs": day_ms("2016-03-04", 10, 3),
            "playCount": 1,
            "omittedBefore": 0,
            "omittedAfter": 0,
            "plays": [play],
        });
        let span_2016 = span_json(
            1,
            1,
            1,
            serde_json::json!([{"period": "2016-03-04", "plays": 1, "days": 1, "layers": []}]),
        );
        let (rel_song_span, gate_song_span) = oneshot::channel();
        let (rel_album_span, gate_album_span) = oneshot::channel();
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply("history.span:day:year", span_2016.clone()),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses.clone()], None, None, 1),
            ),
            // Clicking song -> gate spans so we inspect initial album crumb before about lands:
            GatedReply {
                method: "history.span:month",
                outcome: Ok(month_span_json(1, 1, "2016-03", 1)),
                gate: Some(gate_song_span),
            },
            reply("history.span:day:year", span_2016.clone()),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![ses.clone()], None, None, 1),
            ),
            // Clicking album -> gate spans so we inspect initial artist crumb before about lands:
            GatedReply {
                method: "history.span:month",
                outcome: Ok(month_span_json(1, 1, "2016-03", 1)),
                gate: Some(gate_album_span),
            },
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![ses], None, None, 1),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());

        // Click song title on the play row: album crumb's artist must be None (not Guest Artist).
        let row_box = play_bounds(cx, play_id_of(1)).unwrap();
        let song_pt = gpui::point(row_box.origin.x + px(140.), row_box.center().y);
        cx.simulate_click(song_pt, gpui::Modifiers::none());
        cx.run_until_parked();
        page.read_with(cx, |p, _| {
            let chosen = p.what.chosen().unwrap();
            assert_eq!(chosen.subject, song_sub);
            assert!(
                chosen.album.as_ref().unwrap().artist.is_none(),
                "clicking a play row song must leave its album crumb's artist unset"
            );
        });
        let _ = rel_song_span.send(());
        wait_for(cx, "song spans settled", |cx| is_idle(&page, cx));

        // Click album name on the play row: album's artist must be None until about supplies it.
        let album_pt = gpui::point(row_box.origin.x + px(780.), row_box.center().y);
        cx.simulate_click(album_pt, gpui::Modifiers::none());
        cx.run_until_parked();
        page.read_with(cx, |p, _| {
            let chosen = p.what.chosen().unwrap();
            assert_eq!(chosen.subject, album_sub);
            assert!(
                chosen.artist.is_none(),
                "clicking a play row album must leave its artist crumb unset for about"
            );
        });
        let _ = rel_album_span.send(());
        wait_for(cx, "album spans settled", |cx| is_idle(&page, cx));
    }

    #[gpui::test]
    fn cross_year_day_step_uses_year_span_adjacent_dates_without_stream(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let mut span_2016 = span_json(
            3,
            1,
            1,
            serde_json::json!([{"period": "2016-03-04", "plays": 3, "days": 1, "layers": []}]),
        );
        span_2016["nextDate"] = serde_json::json!("2018-02-10");
        let mut span_2018 = span_json(
            4,
            1,
            1,
            serde_json::json!([{"period": "2018-02-10", "plays": 4, "days": 1, "layers": []}]),
        );
        span_2018["previousDate"] = serde_json::json!("2016-03-04");
        let ses_2016 = single_play_session_json(1, "2016-03-04", 10, 0, 0, 1);
        let ses_2018 = single_play_session_json(2, "2018-02-10", 10, 0, 0, 1);
        let replies = vec![
            err_reply("history.span:all-month", ErrorCode::Internal, "stream down"),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses_2016], None, None, 1),
            ),
            reply("history.span:day:year", span_2018),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses_2018], None, None, 1),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "2016-03-04 loaded", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert!(p.stream.is_none());
            assert_eq!(p.step_target(-1), None);
            assert_eq!(p.step_target(1), Some(ymd(2018, 2, 10)));
        });

        page.update(cx, |p, cx| p.step_when(1, cx));
        wait_for(cx, "stepped across years to 2018-02-10", |cx| {
            is_idle(&page, cx)
        });
        page.read_with(cx, |p, _| {
            assert_eq!(p.when, ymd(2018, 2, 10));
            assert_eq!(p.step_target(-1), Some(ymd(2016, 3, 4)));
            assert_eq!(p.step_target(1), None);
        });
    }

    #[gpui::test]
    fn jumping_in_window_after_evicting_empty_day_notice_does_not_resurrect_it(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let span_2016 = span_json(
            5,
            5,
            1,
            serde_json::json!([
                {"period": "2016-03-03", "plays": 1, "days": 1, "layers": []},
                {"period": "2016-03-05", "plays": 1, "days": 1, "layers": []},
                {"period": "2016-03-06", "plays": 1, "days": 1, "layers": []},
                {"period": "2016-03-07", "plays": 1, "days": 1, "layers": []},
                {"period": "2016-03-08", "plays": 1, "days": 1, "layers": []}
            ]),
        );
        let c = |b: u16, day: &str| {
            serde_json::json!({
                "playedAtMs": day_ms(day, 10, 0),
                "playId": play_id_of(b).to_string()
            })
        };
        let ses = |base: u16, day: &str| {
            let plays: Vec<Value> = (0..25u16)
                .map(|j| test_play_json(base * 30 + j + 1, day, 10, u32::from(j), j == 0, 1))
                .collect();
            serde_json::json!({
                "sessionStartPlayId": play_id_of(base * 30 + 1).to_string(),
                "startedAtMs": day_ms(day, 10, 0),
                "endedAtMs": day_ms(day, 10, 24),
                "playCount": 25,
                "omittedBefore": 0,
                "omittedAfter": 0,
                "plays": plays,
            })
        };
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply("history.span:day:year", span_2016),
            // Land on silent Mar 4 with neighbours Mar 3 and Mar 5:
            reply(
                "history.sessions:date",
                sessions_page_json(
                    Vec::new(),
                    Some(c(1, "2016-03-03")),
                    Some(c(2, "2016-03-05")),
                    1,
                ),
            ),
            reply(
                "history.sessions:before",
                sessions_page_json(
                    vec![ses(1, "2016-03-03")],
                    None,
                    Some(c(2, "2016-03-05")),
                    1,
                ),
            ),
            reply(
                "history.sessions:after",
                sessions_page_json(
                    vec![ses(2, "2016-03-05")],
                    Some(c(1, "2016-03-03")),
                    Some(c(3, "2016-03-06")),
                    1,
                ),
            ),
            // Load two more newer pages so trimming evicts Mar 3 and the Mar 4 notice:
            reply(
                "history.sessions:after",
                sessions_page_json(
                    vec![ses(3, "2016-03-06")],
                    Some(c(2, "2016-03-05")),
                    Some(c(4, "2016-03-07")),
                    1,
                ),
            ),
            reply(
                "history.sessions:after",
                sessions_page_json(
                    vec![ses(4, "2016-03-07")],
                    Some(c(3, "2016-03-06")),
                    Some(c(5, "2016-03-08")),
                    1,
                ),
            ),
            reply(
                "history.sessions:after",
                sessions_page_json(
                    vec![ses(5, "2016-03-08")],
                    Some(c(4, "2016-03-07")),
                    None,
                    1,
                ),
            ),
            // After jumping in-window to Mar 6, loading older edges brings Mar 5 and Mar 3 back:
            reply(
                "history.sessions:before",
                sessions_page_json(
                    vec![ses(2, "2016-03-05")],
                    Some(c(1, "2016-03-03")),
                    Some(c(3, "2016-03-06")),
                    1,
                ),
            ),
            reply(
                "history.sessions:before",
                sessions_page_json(
                    vec![ses(1, "2016-03-03")],
                    None,
                    Some(c(2, "2016-03-05")),
                    1,
                ),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| {
            p.feed.max_pages = 3;
            p.feed.trim_guard = 0.;
            p.choose_when(ymd(2016, 3, 4), cx);
        });
        wait_for(cx, "silent day + neighbours loaded", |cx| {
            is_idle(&page, cx)
        });
        assert!(page.read_with(cx, |p, _| p.feed.empty_day.is_some()));

        // Scroll to the bottom so newer pages load and evict Mar 3 + Mar 4 empty notice.
        for _ in 0..4 {
            assert!(cx.refresh().is_ok());
            let bottom = page.read_with(cx, |p, _| p.feed.total_height);
            page.update(cx, |p, cx| {
                let content_h = p.day_content_height();
                p.scroll
                    .update(cx, |s, _| s.set_top_with_height(bottom, content_h));
                let top = p.scroll.read(cx).top();
                p.maybe_prefetch_feed(top, p.last_viewport, true, cx);
            });
            wait_for(cx, "newer page settled", |cx| is_idle(&page, cx));
        }
        page.read_with(cx, |p, _| {
            assert_eq!(
                p.feed.empty_day, None,
                "distant empty-day notice must be evicted before the in-window jump"
            );
            assert_eq!(
                p.feed.landed_empty_day,
                CalendarDate::parse_ymd("2016-03-04")
            );
        });

        // Jump in-window to a loaded day (Mar 6); this must clear landed_empty_day
        // unconditionally even though empty_day was already evicted.
        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 6), cx));
        wait_for(cx, "in-window jump settled", |cx| is_idle(&page, cx));
        // Scroll to the top so older edges covering Mar 5 and Mar 3 load back into the window.
        for _ in 0..2 {
            page.update(cx, |p, cx| {
                let content_h = p.day_content_height();
                p.scroll
                    .update(cx, |s, _| s.set_top_with_height(0., content_h));
                p.maybe_prefetch_feed(0., 700., true, cx);
            });
            wait_for(cx, "older edge settled", |cx| is_idle(&page, cx));
        }

        page.read_with(cx, |p, _| {
            let loaded_dates: Vec<_> = p
                .feed
                .pages
                .iter()
                .filter_map(|pg| pg.sessions.first().and_then(FeedSession::filed_date))
                .collect();
            assert!(
                loaded_dates.contains(&CalendarDate::parse_ymd("2016-03-03").unwrap())
                    && loaded_dates.contains(&CalendarDate::parse_ymd("2016-03-05").unwrap()),
                "older edges must span Mar 3..Mar 5 so the old day is covered: {loaded_dates:?}"
            );
            assert_eq!(
                p.feed.empty_day, None,
                "loading an older edge covering Mar 3..Mar 5 must not resurrect evicted empty day"
            );
            assert_eq!(p.feed.landed_empty_day, None);
        });
    }

    fn dyn_bounds(cx: &mut gpui::VisualTestContext, sel: String) -> Option<Bounds<Pixels>> {
        let leaked: &'static str = Box::leak(sel.into_boxed_str());
        cx.debug_bounds(leaked)
    }

    fn scoped_play_json(
        id_byte: u16,
        date: &str,
        hm: (u32, u32),
        session_start: bool,
        matched: bool,
        omitted_before: Option<u64>,
        marks: (bool, bool),
    ) -> Value {
        let mut v = test_play_json(id_byte, date, hm.0, hm.1, session_start, 1);
        v["matched"] = serde_json::json!(matched);
        v["firstArtistPlay"] = serde_json::json!(marks.0);
        v["firstSongPlay"] = serde_json::json!(marks.1);
        if let Some(ob) = omitted_before {
            v["omittedBefore"] = serde_json::json!(ob);
        }
        v
    }

    #[gpui::test]
    fn subject_day_choose_clear_position_rule_and_nearest_fallback(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_2016 = span_json(
            20,
            4,
            1,
            serde_json::json!([
                { "period": "2016-03-02", "plays": 4, "days": 1, "layers": [] },
                { "period": "2016-03-03", "plays": 4, "days": 1, "layers": [] },
                { "period": "2016-03-04", "plays": 6, "days": 1, "layers": [] },
                { "period": "2016-03-14", "plays": 6, "days": 1, "layers": [] },
            ]),
        );
        let ses_mar4 = dense_session(1, "2016-03-04", 12, 16);
        let ses_mar2 = dense_session(40, "2016-03-02", 14, 4);
        let ses_mar3 = dense_session(50, "2016-03-03", 15, 4);

        let alder = artist_what("Alder", Some(0x61));
        let birch = artist_what("Birch", Some(0x62));
        let cedar = artist_what("Cedar", Some(0x63));
        let zero = artist_what("Zero", Some(0x64));

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // 1. Open All music Day 2016-03-04
            reply("history.span:day:year", span_2016.clone()),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses_mar4.clone()], None, None, 1),
            ),
            // 2. Click Alder on play #6 -> aroundPlayId succeeds, anchors & marks play #6
            reply("history.span:month", month_span_json(6, 1, "2016-03", 1)),
            reply("history.span:day:year", span_2016.clone()),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![ses_mar4.clone()], None, None, 1),
            ),
            // 3. Clear music back to All -> aroundPlayId keeps same Y
            reply(
                "history.sessions:around",
                sessions_page_json(vec![ses_mar4], None, None, 1),
            ),
            // 4. Pick unrelated Birch from finder -> around NotFound -> Date empty ->
            // older (Mar 2, 2d) is closer than newer (Mar 14, 10d) -> loads older!
            reply("history.span:month", month_span_json(4, 1, "2016-03", 1)),
            reply("history.span:day:year", span_2016.clone()),
            err_reply(
                "history.sessions:around",
                ErrorCode::NotFound,
                "not in subject",
            ),
            reply(
                "history.sessions:date",
                sessions_page_json(
                    Vec::new(),
                    Some(cursor_of(40, day_ms("2016-03-02", 14, 0))),
                    Some(cursor_of(70, day_ms("2016-03-14", 12, 0))),
                    1,
                ),
            ),
            reply(
                "history.sessions:before",
                sessions_page_json(vec![ses_mar2], None, None, 1),
            ),
            // 5. From Mar 2, pick Cedar -> around NotFound -> Date empty ->
            // newer (Mar 3, 1d) is closer than older (Feb 20, 11d) -> loads newer!
            reply("history.span:month", month_span_json(4, 1, "2016-03", 1)),
            reply("history.span:day:year", span_2016.clone()),
            err_reply(
                "history.sessions:around",
                ErrorCode::NotFound,
                "not in subject",
            ),
            reply(
                "history.sessions:date",
                sessions_page_json(
                    Vec::new(),
                    Some(cursor_of(80, day_ms("2016-02-20", 12, 0))),
                    Some(cursor_of(50, day_ms("2016-03-03", 15, 0))),
                    1,
                ),
            ),
            reply(
                "history.sessions:after",
                sessions_page_json(vec![ses_mar3], None, None, 1),
            ),
            // 6. Pick zero-play subject -> around NotFound -> Date empty (no cursors) -> stays put
            reply("history.span:month", month_span_json(0, 0, "2016-03", 1)),
            reply(
                "history.span:day:year",
                span_json(0, 0, 1, serde_json::json!([])),
            ),
            err_reply("history.sessions:around", ErrorCode::NotFound, "no plays"),
            reply(
                "history.sessions:date",
                sessions_page_json(Vec::new(), None, None, 1),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(600.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "mar 4 loaded", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| p.scroll.clone())
            .update(cx, |s, cx| s.jump(160., 600., cx));
        assert!(cx.refresh().is_ok());
        let p6 = play_id_of(6);
        let y_before = f32::from(play_bounds(cx, p6).unwrap().origin.y);

        // Choose Alder at play #6 -> keeps play #6 at exact same Y and marks it!
        page.update(cx, |p, cx| p.choose_what_at_play(alder.clone(), p6, cx));
        wait_for(cx, "alder anchored on play 6", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let y_alder = f32::from(play_bounds(cx, p6).unwrap().origin.y);
        assert!((y_alder - y_before).abs() < 0.5);
        page.read_with(cx, |p, _| {
            assert_eq!(p.what, alder);
            assert_eq!(p.feed.what, alder);
            assert_eq!(p.feed.marked_play, Some(p6));
            assert_eq!(p.when, ymd(2016, 3, 4));
        });

        // Clear music -> keeps reading position at exact same Y and clears mark.
        page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
        wait_for(cx, "cleared back to All music", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let y_all = f32::from(play_bounds(cx, p6).unwrap().origin.y);
        assert!((y_all - y_alder).abs() < 0.5);
        page.read_with(cx, |p, _| {
            assert_eq!(p.what, HistoryWhat::All);
            assert_eq!(p.feed.marked_play, None);
        });

        // Pick unrelated Birch -> lands on nearer older session (2016-03-02).
        page.update(cx, |p, cx| p.choose_what(birch.clone(), true, cx));
        wait_for(cx, "birch landed on nearest older day", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.when == ymd(2016, 3, 2))
        });
        page.read_with(cx, |p, _| {
            assert_eq!(p.what, birch);
            assert!(p.feed.session(play_id_of(40)).is_some());
        });

        // Pick unrelated Cedar -> lands on nearer newer session (2016-03-03).
        page.update(cx, |p, cx| p.choose_what(cedar.clone(), true, cx));
        wait_for(cx, "cedar landed on nearest newer day", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.when == ymd(2016, 3, 3))
        });
        page.read_with(cx, |p, _| {
            assert_eq!(p.what, cedar);
            assert!(p.feed.session(play_id_of(50)).is_some());
        });

        // Pick zero-play subject -> lands cleanly on empty day notice without looping.
        page.update(cx, |p, cx| p.choose_what(zero.clone(), true, cx));
        wait_for(cx, "zero-play subject settled cleanly", |cx| {
            is_idle(&page, cx)
        });
        page.read_with(cx, |p, _| {
            assert_eq!(p.what, zero);
            assert_eq!(
                p.feed.empty_day,
                Some(CalendarDate::parse_ymd("2016-03-03").unwrap())
            );
        });
    }

    #[gpui::test]
    fn subject_scroll_marks_unknown_counts_and_mid_expansion_failures(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_2016 = span_json(
            10,
            1,
            1,
            serde_json::json!([
                { "period": "2016-03-04", "plays": 4, "days": 1, "layers": [] }
            ]),
        );
        let alder = artist_what("Alder", Some(0x65));
        // Session with unknown leading omitted (None), middle gap of 3, trailing gap of 2,
        // no playCount, and plays showing New artist > First play precedence + context play.
        let p10 = scoped_play_json(
            10,
            "2016-03-04",
            (12, 10),
            false,
            true,
            Some(0),
            (true, true),
        );
        let p11 = scoped_play_json(
            11,
            "2016-03-04",
            (12, 11),
            false,
            false,
            Some(0),
            (false, false),
        );
        let p15 = scoped_play_json(
            15,
            "2016-03-04",
            (12, 15),
            false,
            true,
            Some(3),
            (false, true),
        );
        let ses = serde_json::json!({
            "omittedAfter": 2,
            "plays": [p10, p11, p15],
        });
        let p9 = scoped_play_json(
            9,
            "2016-03-04",
            (12, 9),
            true,
            false,
            Some(0),
            (false, false),
        );
        let mid_plays = vec![
            scoped_play_json(
                12,
                "2016-03-04",
                (12, 12),
                false,
                false,
                None,
                (false, false),
            ),
            scoped_play_json(
                13,
                "2016-03-04",
                (12, 13),
                false,
                false,
                None,
                (false, false),
            ),
            scoped_play_json(
                14,
                "2016-03-04",
                (12, 14),
                false,
                false,
                None,
                (false, false),
            ),
            scoped_play_json(15, "2016-03-04", (12, 15), false, true, None, (false, true)),
        ];
        let after_plays = vec![
            scoped_play_json(
                16,
                "2016-03-04",
                (12, 16),
                false,
                false,
                Some(0),
                (false, false),
            ),
            scoped_play_json(
                17,
                "2016-03-04",
                (12, 17),
                false,
                false,
                Some(0),
                (false, false),
            ),
        ];

        let replies = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Choose Alder at AllTime, then open Day 2016-03-04
            reply("history.span:month", month_span_json(10, 1, "2016-03", 1)),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses], None, None, 1),
            ),
            // Fail Before, Middle, After once each, then succeed on retry:
            err_reply("history.session:before", ErrorCode::Internal, "boom before"),
            err_reply("history.session:after", ErrorCode::Internal, "boom middle"),
            err_reply("history.session:after", ErrorCode::Internal, "boom after"),
            reply(
                "history.session:before",
                serde_json::json!({
                    "sessionStartPlayId": play_id_of(9).to_string(),
                    "startedAtMs": day_ms("2016-03-04", 12, 9),
                    "plays": [p9],
                    "omittedBefore": 0,
                    "libraryRevision": 1
                }),
            ),
            reply(
                "history.session:after",
                serde_json::json!({
                    "plays": mid_plays,
                    "omittedAfter": 0,
                    "libraryRevision": 1
                }),
            ),
            reply(
                "history.session:after",
                serde_json::json!({
                    "plays": after_plays,
                    "omittedAfter": 0,
                    "libraryRevision": 1
                }),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_what(alder, false, cx));
        wait_for(cx, "alder all time", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "alder day loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());

        // Marks drawn on plays 10 ("New artist") and 15 ("First play"), absent on context play 11.
        assert!(dyn_bounds(cx, format!("history-play-tag-{}", play_id_of(10))).is_some());
        assert!(dyn_bounds(cx, format!("history-play-tag-{}", play_id_of(15))).is_some());
        assert!(dyn_bounds(cx, format!("history-play-tag-{}", play_id_of(11))).is_none());

        let mid_target = GapTarget::Middle {
            left: play_id_of(11),
            right: play_id_of(15),
            side: feed::MiddleSide::AfterLeft,
        };
        let key = page.read_with(cx, |p, _| {
            let fs = &p.feed.pages[0].sessions[0];
            assert_eq!(fs.session.omitted_before, None);
            assert_eq!(fs.session.omitted_after, Some(2));
            assert_eq!(fs.session.play_count, None);
            fs.key
        });

        // Fail all three gaps -> none clears or fabricates a count.
        for target in [GapTarget::Before, mid_target, GapTarget::After] {
            page.update(cx, |p, cx| p.expand_session(key, target, cx));
            wait_for(cx, "failed expand settled", |cx| is_idle(&page, cx));
        }
        page.read_with(cx, |p, _| {
            let fs = &p.feed.pages[0].sessions[0];
            assert!(fs.expand_error(GapTarget::Before).is_some());
            assert!(fs.expand_error(mid_target).is_some());
            assert!(fs.expand_error(GapTarget::After).is_some());
            assert_eq!(fs.session.omitted_before, None);
            assert_eq!(fs.session.omitted_after, Some(2));
            assert_eq!(fs.session.plays[2].omitted_before, Some(3));
        });

        // Retry all three -> every gap closes cleanly and full 9..=17 sequence is present.
        let before_retry = asked.lock().unwrap().len();
        for target in [GapTarget::Before, mid_target, GapTarget::After] {
            page.update(cx, |p, cx| p.expand_session(key, target, cx));
            wait_for(cx, "retried expand settled", |cx| is_idle(&page, cx));
        }
        let session_calls: Vec<Value> = asked.lock().unwrap()[before_retry..]
            .iter()
            .filter(|(m, _)| m == "history.session")
            .map(|(_, p)| p.clone())
            .collect();
        assert_eq!(session_calls.len(), 3);
        assert_eq!(
            session_calls[1]["afterPlayId"].as_str(),
            Some(play_id_of(11).to_string().as_str())
        );
        assert_eq!(
            session_calls[1]["untilPlayId"].as_str(),
            Some(play_id_of(15).to_string().as_str())
        );
        page.read_with(cx, |p, _| {
            let fs = &p.feed.pages[0].sessions[0];
            assert_eq!(fs.session.omitted_before, Some(0));
            assert_eq!(fs.session.omitted_after, Some(0));
            assert!(!fs.has_unexpanded_gaps());
            let ids: Vec<PlayId> = fs
                .session
                .plays
                .iter()
                .map(|e| e.play.play.play_id)
                .collect();
            let expected: Vec<PlayId> = (9..=17).map(play_id_of).collect();
            assert_eq!(ids, expected);
        });
    }

    #[gpui::test]
    fn latest_plays_rail_navigation_context_inertia_and_independent_retry(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_2016 = span_json(
            10,
            2,
            1,
            serde_json::json!([
                { "period": "2016-03-02", "plays": 4, "days": 1, "layers": [] },
                { "period": "2016-03-04", "plays": 6, "days": 1, "layers": [] },
            ]),
        );
        let alder = artist_what("Alder", Some(0x66));

        let p_ctx = scoped_play_json(
            20,
            "2016-03-04",
            (18, 10),
            true,
            false,
            Some(0),
            (false, false),
        );
        let p_match = scoped_play_json(
            21,
            "2016-03-04",
            (18, 15),
            false,
            true,
            Some(0),
            (false, true),
        );
        let latest_ses = serde_json::json!({
            "sessionStartPlayId": play_id_of(20).to_string(),
            "startedAtMs": day_ms("2016-03-04", 18, 10),
            "endedAtMs": day_ms("2016-03-04", 18, 25),
            "playCount": 6,
            "omittedBefore": 0,
            "omittedAfter": 4,
            "plays": [p_ctx, p_match],
        });
        let older_ses = serde_json::json!({
            "sessionStartPlayId": play_id_of(10).to_string(),
            "startedAtMs": day_ms("2016-03-02", 14, 0),
            "endedAtMs": day_ms("2016-03-02", 14, 5),
            "playCount": 2,
            "omittedBefore": 0,
            "omittedAfter": 0,
            "plays": [
                scoped_play_json(10, "2016-03-02", (14, 0), true, true, Some(0), (true, true))
            ],
        });

        let replies = vec![
            // Initial AllTime All music: latest fails independently while lists/span succeed!
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(2, 2, 1)),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            err_reply(
                "history.sessions:latest",
                ErrorCode::Internal,
                "latest busy",
            ),
            // Retry latest -> succeeds without re-reading lists or span!
            reply(
                "history.sessions:latest",
                sessions_page_json(vec![older_ses.clone(), latest_ses.clone()], None, None, 1),
            ),
            // Switch to Artist Alder at AllTime -> shows Latest plays for Alder
            reply("history.span:month", month_span_json(10, 2, "2016-03", 1)),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.sessions:latest",
                sessions_page_json(vec![older_ses, latest_ses.clone()], None, None, 1),
            ),
            // Clicking matching play #21 time -> opens Day(2016-03-04) anchored & marked on #21
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![latest_ses], None, None, 1),
            ),
            // Clicking Latest plays Month link opens Month(2016, 3) keeping Alder:
            reply(
                "history.span:day_hour:month",
                span_json(10, 2, 1, serde_json::json!([])),
            ),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1280.), px(900.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial settled with latest error", |cx| {
            is_idle(&page, cx)
        });
        assert!(cx.refresh().is_ok());

        // Latest error renders independently; healthy lists stay intact.
        assert!(cx.debug_bounds("history-latest-error").is_some());
        assert!(cx.debug_bounds("hist-artist-0").is_some());

        // Retrying latest issues ONLY history.sessions (no list or span reads).
        let before_retry = asked.lock().unwrap().len();
        let retry_btn = cx.debug_bounds("try-again").unwrap();
        cx.simulate_click(retry_btn.center(), gpui::Modifiers::none());
        wait_for(cx, "latest retry succeeded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let retry_methods: Vec<String> = asked.lock().unwrap()[before_retry..]
            .iter()
            .map(|(m, _)| m.clone())
            .collect();
        assert_eq!(retry_methods, vec!["history.sessions".to_owned()]);
        assert!(cx.debug_bounds("history-latest-plays").is_some());

        // Switch to Artist Alder at AllTime -> latest rail shows newest session first,
        // newest play (#21) above older context play (#20).
        page.update(cx, |p, cx| p.choose_what(alder.clone(), false, cx));
        wait_for(cx, "alder all time settled", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let y_match = f32::from(
            dyn_bounds(cx, format!("history-latest-play-{}", play_id_of(21)))
                .unwrap()
                .origin
                .y,
        );
        let y_ctx = f32::from(
            dyn_bounds(cx, format!("history-latest-play-{}", play_id_of(20)))
                .unwrap()
                .origin
                .y,
        );
        assert!(
            y_match < y_ctx,
            "Latest plays must draw newest play first ({y_match} < {y_ctx})"
        );

        // Clicking context play #20's time does NOT navigate (inert)!
        let ctx_time = dyn_bounds(cx, format!("history-latest-time-{}", play_id_of(20))).unwrap();
        cx.simulate_click(ctx_time.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);

        // Clicking matching play #21's time opens Day(2016-03-04) anchored & marked on #21!
        let match_time = dyn_bounds(cx, format!("history-latest-time-{}", play_id_of(21))).unwrap();
        cx.simulate_click(match_time.center(), gpui::Modifiers::none());
        wait_for(cx, "opened day from latest plays", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        page.read_with(cx, |p, _| {
            assert_eq!(p.when, ymd(2016, 3, 4));
            assert_eq!(p.what, alder);
            assert_eq!(p.feed.marked_play, Some(play_id_of(21)));
        });
        assert!(
            cx.debug_bounds("history-latest-plays").is_none(),
            "Latest plays rail must not render at Day"
        );

        // Return to AllTime -> click Month YYYY link -> opens Month(2016, 3) keeping Alder,
        // and Latest plays rail is absent at Month!
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));
        wait_for(cx, "back to all time", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        let month_link = cx.debug_bounds("history-latest-month").unwrap();
        cx.simulate_click(month_link.center(), gpui::Modifiers::none());
        wait_for(cx, "opened month from latest plays", |cx| {
            is_idle(&page, cx)
        });
        assert!(cx.refresh().is_ok());
        page.read_with(cx, |p, _| {
            assert_eq!(p.when, ym(2016, 3));
            assert_eq!(p.what, alder);
        });
        assert!(
            cx.debug_bounds("history-latest-plays").is_none(),
            "Latest plays rail must not render at Month"
        );
    }

    #[gpui::test]
    fn latest_plays_overnight_session_header_links_to_feed_filing_date(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let overnight = serde_json::json!({
            "sessionStartPlayId": play_id_of(1).to_string(),
            "startedAtMs": day_ms("2016-12-31", 23, 50),
            "endedAtMs": day_ms("2017-01-01", 0, 10),
            "playCount": 2,
            "omittedBefore": 0,
            "omittedAfter": 0,
            "plays": [
                test_play_json(1, "2016-12-31", 23, 50, true, 1),
                test_play_json(2, "2017-01-01", 0, 10, false, 1),
            ],
        });
        let span_2016 = span_json(
            2,
            1,
            1,
            serde_json::json!([{"period": "2016-12-31", "plays": 2, "days": 1, "layers": []}]),
        );
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply(
                "history.sessions:latest",
                sessions_page_json(vec![overnight.clone()], None, None, 1),
            ),
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![overnight], None, None, 1),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(900.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "all time + latest plays settled", |cx| {
            is_idle(&page, cx)
        });
        assert!(cx.refresh().is_ok());

        // Clicking the overnight session header in Latest plays must open Dec 31
        // (the feed's filing date), not Jan 1 (the newest play's date).
        let hdr = cx.debug_bounds("history-latest-session-0").unwrap();
        cx.simulate_click(hdr.center(), gpui::Modifiers::none());
        wait_for(cx, "opened overnight day from latest plays", |cx| {
            is_idle(&page, cx)
        });
        assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2016, 12, 31));
    }

    #[gpui::test]
    fn choosing_music_while_reading_line_is_on_session_header_anchors_to_its_play(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let alder_sub = HistorySubject::Artist {
            artist_id: None,
            key: Some("alder".into()),
        };
        let alder = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
            alder_sub.clone(),
            "Alder".into(),
            None,
            None,
        )));
        let ses1 = single_play_session_json(10, "2016-03-04", 9, 0, 0, 1);
        let ses2 = single_play_session_json(20, "2016-03-04", 15, 0, 0, 1);
        let ses2_play =
            scoped_play_json(20, "2016-03-04", (15, 0), true, true, None, (false, false));
        let ses2_scoped = serde_json::json!({
            "sessionStartPlayId": play_id_of(20).to_string(),
            "startedAtMs": day_ms("2016-03-04", 15, 0),
            "endedAtMs": day_ms("2016-03-04", 15, 3),
            "playCount": 1,
            "matchedCount": 1,
            "omittedBefore": 0,
            "omittedAfter": 0,
            "plays": [ses2_play],
        });
        let span_2016 = span_json(
            2,
            1,
            1,
            serde_json::json!([{"period": "2016-03-04", "plays": 2, "days": 1, "layers": []}]),
        );
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply("history.span:day:year", span_2016.clone()),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses1, ses2], None, None, 1),
            ),
            reply("history.span:month", month_span_json(1, 1, "2016-03", 1)),
            reply("history.span:day:year", span_2016),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![ses2_scoped], None, None, 1),
            ),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());

        // Position the reading line directly on session 2's SessionHeader (non-PlayRow).
        let ses2_key = play_id_of(20);
        let hdr_y = page
            .read_with(cx, |p, _| {
                p.feed.offset_of(&FeedAnchorKey::Session(ses2_key))
            })
            .unwrap();
        let target_top = (hdr_y - feed::READING_LINE_OFFSET + 4.).max(0.);
        page.update(cx, |p, cx| {
            let content_h = p.day_content_height().max(target_top + 1200.);
            p.scroll
                .update(cx, |s, _| s.set_top_with_height(target_top, content_h));
            // Confirm capture_anchor at scroll_top does NOT point to ses2's play.
            assert_ne!(
                p.feed
                    .capture_anchor(p.scroll.read(cx).top())
                    .map(|a| a.key),
                Some(FeedAnchorKey::Play(ses2_key))
            );
        });

        let before = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.choose_what(alder.clone(), false, cx));
        wait_for(cx, "subject scroll settled around session 2 play", |cx| {
            is_idle(&page, cx)
        });

        let calls = asked.lock().unwrap();
        let around = calls[before..]
            .iter()
            .find(|(m, _)| m == "history.sessions")
            .unwrap();
        assert_eq!(
            around.1["aroundPlayId"].as_str(),
            Some(ses2_key.to_string().as_str()),
            "choosing music on a session header must anchor via aroundPlayId on that session's play"
        );
    }

    #[gpui::test]
    fn year_steppers_use_span_adjacent_dates_even_without_stream(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let mut y2018 = span_json(25, 8, 1, serde_json::json!([]));
        y2018["previousDate"] = serde_json::json!("2016-03-04");
        let mut y2016 = span_json(10, 4, 1, serde_json::json!([]));
        y2016["nextDate"] = serde_json::json!("2018-03-10");
        let mut replies = vec![
            err_reply("history.span:all-month", ErrorCode::Internal, "stream down"),
            reply(
                "history.sessions:latest",
                sessions_page_json(vec![], None, None, 1),
            ),
        ];
        replies.extend(empty_list_replies());
        replies.push(reply("history.span:day:year", y2018));
        replies.extend(empty_list_replies());
        replies.push(reply("history.span:day:year", y2016));
        replies.extend(empty_list_replies());

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        wait_for(cx, "2018 settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert!(p.stream.is_none());
            assert_eq!(p.step_target(-1), Some(HistoryWhen::Year(2016)));
            assert_eq!(p.step_target(1), None);
        });

        page.update(cx, |p, cx| p.step_when(-1, cx));
        wait_for(cx, "2016 settled", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2016));
        assert_eq!(page.read_with(cx, |p, _| p.step_target(-1)), None);
        assert_eq!(
            page.read_with(cx, |p, _| p.step_target(1)),
            Some(HistoryWhen::Year(2018))
        );
    }

    #[gpui::test]
    fn month_steppers_use_span_adjacent_dates_and_day_hour_layers(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let artist = artist_what("Alder", Some(0x89));
        let mut mar = span_json(
            9,
            1,
            1,
            serde_json::json!([
                {
                    "period": "2018-03-04T09",
                    "plays": 4,
                    "days": 1,
                    "firstPlayedAtMs": 1_520_154_000_000_i64,
                    "lastPlayedAtMs": 1_520_156_000_000_i64,
                    "layers": [{ "series": 0, "plays": 4 }]
                },
                {
                    "period": "2018-03-04T20",
                    "plays": 5,
                    "days": 1,
                    "firstPlayedAtMs": 1_520_193_600_000_i64,
                    "lastPlayedAtMs": 1_520_195_400_000_i64,
                    "layers": [{ "series": 1, "plays": 5 }]
                }
            ]),
        );
        mar["previousDate"] = serde_json::json!("2016-11-20");
        mar["nextDate"] = serde_json::json!("2019-02-03");
        mar["series"] = serde_json::json!([
            { "name": "2016", "cohortYear": 2016, "plays": 4 },
            { "name": "2018", "cohortYear": 2018, "plays": 5 }
        ]);
        let mut replies = vec![
            err_reply("history.span:all-month", ErrorCode::Internal, "stream down"),
            reply(
                "history.sessions:latest",
                sessions_page_json(vec![], None, None, 1),
            ),
        ];
        replies.extend(empty_list_replies());
        replies.push(reply("history.span:day_hour:month", mar));
        replies.push(reply(
            "history.span:day:year",
            span_json(9, 1, 1, serde_json::json!([])),
        ));
        replies.extend(empty_list_replies());
        // Artist at 2018-03: sends explicit `layers: "albums"` (never `artist_first_played_year`):
        replies.push(reply(
            "history.span:sub-month",
            month_span_json(9, 1, "2018-03", 1),
        ));
        replies.push(reply(
            "history.span:day_hour:month",
            span_json(4, 1, 1, serde_json::json!([])),
        ));
        replies.push(reply(
            "history.span:day:year",
            span_json(4, 1, 1, serde_json::json!([])),
        ));
        replies.push(reply(
            "history.albums",
            serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 }),
        ));
        replies.push(reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ));

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(900.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
        wait_for(cx, "2018-03 settled", |cx| is_idle(&page, cx));
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("history-day-2018-03-04").is_some());
        page.read_with(cx, |p, _| {
            assert!(p.stream.is_none());
            assert_eq!(p.step_target(-1), Some(ym(2016, 11)));
            assert_eq!(p.step_target(1), Some(ym(2019, 2)));
        });

        page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
        wait_for(cx, "artist 2018-03 settled", |cx| is_idle(&page, cx));

        let calls = asked.lock().unwrap();
        let all_month = calls
            .iter()
            .find(|(m, p)| {
                m == "history.span" && p["by"] == "day_hour" && p["scope"].get("subject").is_none()
            })
            .unwrap();
        assert_eq!(all_month.1["layers"], "artist_first_played_year");
        let sub_month = calls
            .iter()
            .find(|(m, p)| {
                m == "history.span" && p["by"] == "day_hour" && p["scope"].get("subject").is_some()
            })
            .unwrap();
        assert_eq!(
            sub_month.1["layers"], "albums",
            "artist Month read must request explicit layers: albums"
        );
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
            reply(
                "history.sessions:latest",
                sessions_page_json(vec![], None, None, 1),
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
            page.read_with(cx, |p, _| {
                p.reading_span.is_some() || p.year_river.is_reading()
            }) && asked.lock().unwrap()[before_year..]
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

    #[gpui::test]
    fn river_feed_cancel_clears_retrying_flag(cx: &mut gpui::TestAppContext) {
        let mut feed: RiverFeed<u32> = RiverFeed::default();
        feed.fail(7, "temporary".to_owned(), 100);
        assert!(!feed.problem_for(&7).unwrap().retrying);
        let (_epoch, notified) = feed.begin(&7);
        assert!(notified);
        assert!(feed.problem_for(&7).unwrap().retrying);
        let task = cx.spawn(async |_| {});
        feed.start(7, task);
        feed.cancel();
        assert!(!feed.is_reading());
        assert!(
            !feed.problem_for(&7).unwrap().retrying,
            "cancelling an in-flight retry must clear retrying so Try again stays clickable"
        );
    }

    #[gpui::test]
    fn reload_keeps_subject_river_visible_until_refreshed(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_reload_span, gate_reload_span) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let replies = vec![
            // Initial AllTime load:
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Choose Artist 1 -> loads subject lifetime span (12 plays) + albums/songs:
            reply("history.span", month_span_json(12, 5, "2018-01", 1)),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Reload (load_all): subject lifetime span is gated; old river MUST stay visible:
            reply("history.span:all-month", two_year_gap_span_json(2)),
            GatedReply {
                method: "history.span:sub-month",
                outcome: Ok(month_span_json(15, 6, "2018-01", 2)),
                gate: Some(gate_reload_span),
            },
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

        let sub = HistorySubject::Artist {
            artist_id: Some(ritornel_contract::EntityId::from_bytes([1; 16])),
            key: None,
        };
        let artist = ChosenMusic::new(sub.clone(), "Artist 1".to_owned(), None, None);
        page.update(cx, |p, cx| {
            p.choose_what(HistoryWhat::Subject(Arc::new(artist)), false, cx);
        });
        wait_for(cx, "subject settled", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.calendar().is_some()));

        page.update(cx, |p, cx| p.load_all(cx));
        // While reload is in flight, both the subject river and its cached span stay visible:
        assert!(
            page.read_with(cx, |p, _| {
                p.calendar().is_some()
                    && p.find_subject_span(&sub).is_some_and(|s| s.plays == 12)
                    && p.view
                        .as_ref()
                        .and_then(|v| v.span_ready())
                        .is_some_and(|s| s.plays == 12)
            }),
            "reload must keep subject river and span visible until fresh data arrives"
        );

        let _ = rel_reload_span.send(());
        wait_for(cx, "reload settled", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .and_then(|v| v.span_ready())
                .map(|s| s.plays)),
            Some(15),
            "fresh subject span must replace stale data in place on arrival"
        );
    }

    #[gpui::test]
    fn reload_keeps_month_strip_visible_until_refreshed(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_reload_year, gate_reload_year) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let day_bucket = |plays: u64, rev: u64| {
            span_json(
                plays,
                1,
                rev,
                serde_json::json!([{
                    "period": "2018-03-04",
                    "plays": plays,
                    "days": 1,
                    "layers": []
                }]),
            )
        };
        let replies = vec![
            // Initial AllTime:
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open Month(2018, 3): year span (12 plays) + month day_hour span + lists:
            reply("history.span:day:year", day_bucket(12, 1)),
            reply("history.span:day_hour:month", day_bucket(12, 1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Reload (load_all): year span is gated; old strip MUST remain populated:
            reply("history.span:all-month", two_year_gap_span_json(2)),
            GatedReply {
                method: "history.span:day:year",
                outcome: Ok(day_bucket(18, 2)),
                gate: Some(gate_reload_year),
            },
            reply("history.span:day_hour:month", day_bucket(18, 2)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

        let march = HistoryWhen::Month(2018, Month::new(3).unwrap());
        page.update(cx, |p, cx| p.choose_when(march, cx));
        wait_for(cx, "march settled", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .find_year_span(&HistoryWhat::All, 2018)
                .map(|s| s.plays)),
            Some(12)
        );

        page.update(cx, |p, cx| p.load_all(cx));
        // While year span reload is in flight, the cached year span stays available for the strip:
        assert_eq!(
            page.read_with(cx, |p, _| p
                .find_year_span(&HistoryWhat::All, 2018)
                .map(|s| s.plays)),
            Some(12),
            "reload must keep parent-year strip data visible until refreshed"
        );

        let _ = rel_reload_year.send(());
        wait_for(cx, "reload settled", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .find_year_span(&HistoryWhat::All, 2018)
                .map(|s| s.plays)),
            Some(18),
            "refreshed parent-year span must replace stale entry in place"
        );
    }

    #[gpui::test]
    fn changing_sort_at_month_reuses_visible_day_hour_span_and_adopts_inflight(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_apr_span, gate_apr_span) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let replies = vec![
            // Initial AllTime:
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open Month(2018, 3): year span + day_hour span succeed, songs fails (uncached):
            reply("history.span", span_json(14, 3, 1, serde_json::json!([]))),
            reply("history.span", span_json(14, 3, 1, serde_json::json!([]))),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            err_reply("history.songs", ErrorCode::Internal, "songs down"),
            // Switch sort at Month(2018, 3) -> 0 new history.span calls!
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Step to Month(2018, 4): year span cached, day_hour span gated in flight:
            GatedReply {
                method: "history.span",
                outcome: Ok(span_json(21, 5, 1, serde_json::json!([]))),
                gate: Some(gate_apr_span),
            },
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Switch sort while April's day_hour span is in flight -> adopts it (0 extra spans):
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

        let march = HistoryWhen::Month(2018, Month::new(3).unwrap());
        page.update(cx, |p, cx| p.choose_when(march, cx));
        wait_for(cx, "march settled with failed songs", |cx| {
            is_idle(&page, cx)
        });
        assert!(page.read_with(cx, |p, _| {
            p.find_cached(&HistoryWhat::All, march, HistorySort::MostPlayed)
                .is_none()
        }));

        let before_sort = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.set_sort(HistorySort::MostDays, cx));
        wait_for(cx, "march MostDays settled", |cx| is_idle(&page, cx));
        assert_eq!(
            asked.lock().unwrap()[before_sort..]
                .iter()
                .filter(|(m, _)| m == "history.span")
                .count(),
            0,
            "switching sort at Month must reuse visible day_hour span even when uncached"
        );

        let april = HistoryWhen::Month(2018, Month::new(4).unwrap());
        let before_apr = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.choose_when(april, cx));
        wait_for(cx, "april day_hour span in flight", |cx| {
            page.read_with(cx, |p, _| p.reading_span.is_some())
                && asked.lock().unwrap()[before_apr..]
                    .iter()
                    .any(|(m, _)| m == "history.span")
        });
        page.update(cx, |p, cx| p.set_sort(HistorySort::MostPlayed, cx));
        let _ = rel_apr_span.send(());
        wait_for(cx, "april adopted span settled", |cx| is_idle(&page, cx));
        assert_eq!(
            asked.lock().unwrap()[before_apr..]
                .iter()
                .filter(|(m, _)| m == "history.span")
                .count(),
            1,
            "switching sort mid-load at Month must adopt in-flight day_hour span"
        );
        assert_eq!(
            page.read_with(cx, |p, _| p
                .view
                .as_ref()
                .and_then(|v| v.span_ready())
                .map(|s| s.plays)),
            Some(21)
        );
    }

    #[gpui::test]
    fn stats_reload_in_past_window_skips_feed_and_newest_end_keeps_play_230_and_live_scroll(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_refresh, gate_refresh) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let all_plays: Vec<Value> = (1..=260_u16)
            .map(|i| {
                test_play_json(
                    i,
                    "2016-03-04",
                    10 + u32::from(i / 60),
                    u32::from(i % 60),
                    i == 1,
                    1,
                )
            })
            .collect();
        let first_200 = test_session_json(all_plays[..200].to_vec(), Some(0), Some(60));
        let next_60_page = serde_json::json!({
            "sessionStartPlayId": play_id_of(1).to_string(),
            "playCount": 260,
            "omittedAfter": 0,
            "plays": all_plays[200..260],
            "libraryRevision": 1,
        });
        let cursor_newer = serde_json::json!({
            "playedAtMs": 1_457_200_000_000_i64,
            "playId": play_id_of(999).to_string(),
        });
        let year_span_v = |plays: u64, rev: u64| {
            span_json(
                plays,
                1,
                rev,
                serde_json::json!([{
                    "period": "2016-03-04",
                    "plays": plays,
                    "days": 1,
                    "layers": []
                }]),
            )
        };

        // Part A: Past window (`newer_cursor` present) refreshes on Stats reload (so late plays
        // or removals in a past window appear immediately) while keeping an unchanged expanded
        // 260-play session intact at play 230 with zero extra gap RPCs.
        let replies_past = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open Day 2016-03-04 (with newer_cursor present):
            reply("history.span:day:year", year_span_v(260, 1)),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![first_200.clone()], None, Some(cursor_newer.clone()), 1),
            ),
            // Expand trailing gap -> plays 201..=260 arrive:
            reply("history.session", next_60_page.clone()),
            // Stats-only Library event -> stream + year span + past-window aroundPlayId refresh:
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply("history.span:day:year", year_span_v(260, 2)),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![first_200.clone()], None, Some(cursor_newer), 2),
            ),
        ];
        let (net, asked) = gated_hub(replies_past, None);
        let link = cx.update(crate::link::unlinked);
        let (page, vcx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        vcx.simulate_window_resize(vcx.window_handle(), size(px(1200.), px(700.)));
        link.update(vcx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(vcx, "initial", |cx| is_idle(&page, cx));

        page.update(vcx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(vcx, "day loaded", |cx| is_idle(&page, cx));
        let key = page.read_with(vcx, |p, _| p.feed.pages[0].sessions[0].key);
        page.update(vcx, |p, cx| p.expand_session(key, GapTarget::After, cx));
        wait_for(vcx, "expanded to 260", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(vcx, |p, _| p.feed.total_plays()), 260);

        let p230 = play_id_of(230);
        let top230 = page.read_with(vcx, |p, _| {
            p.feed.offset_of(&FeedAnchorKey::Play(p230)).unwrap() - 12.
        });
        let scroll = page.read_with(vcx, |p, _| p.scroll.clone());
        let content_h = page.read_with(vcx, |p, _| p.day_content_height());
        scroll.update(vcx, |s, _| s.set_top_with_height(top230, content_h));
        wait_for(vcx, "pre-stats scroll settled", |cx| is_idle(&page, cx));
        assert!(page.read_with(vcx, |p, _| p.feed.newer_cursor().is_some()));
        let before_stats = asked.lock().unwrap().len();
        link.update(vcx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(
                ritornel_contract::LibraryEvent {
                    catalog_revision: 0,
                    library_revision: 2,
                    changed: vec![LibraryChange::Stats],
                },
            )));
        });
        vcx.background_executor
            .advance_clock(SETTLE + Duration::from_millis(50));
        wait_for(vcx, "past stats reload settled", |cx| is_idle(&page, cx));
        let stats_around = asked.lock().unwrap()[before_stats..]
            .iter()
            .filter(|(m, p)| m == "history.sessions" && p.get("aroundPlayId").is_some())
            .count();
        assert_eq!(
            stats_around, 1,
            "Stats reload in a past window must refresh the loaded window (catching late plays)"
        );
        assert_eq!(
            asked.lock().unwrap()[before_stats..]
                .iter()
                .filter(|(m, _)| m == "history.session")
                .count(),
            0,
            "unchanged expanded session must stay intact without re-expanding its gap"
        );
        assert_eq!(page.read_with(vcx, |p, _| p.feed.total_plays()), 260);
        assert!((scroll.read_with(vcx, |s, _| s.top()) - top230).abs() < 0.5);

        // Part B: At newest end (newer_cursor == None), Stats reload refreshes in place,
        // keeps play 230 & opened gap, AND preserves a scroll made while refresh is in flight!
        let replies_newest = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", year_span_v(260, 1)),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![first_200.clone()], None, None, 1),
            ),
            reply("history.session", next_60_page),
            // In-place Stats refresh gated while user scrolls from play 230 to play 245:
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply("history.span:day:year", year_span_v(260, 2)),
            GatedReply {
                method: "history.sessions:refresh",
                outcome: Ok(sessions_page_json(vec![first_200], None, None, 2)),
                gate: Some(gate_refresh),
            },
        ];
        let (net2, _) = gated_hub(replies_newest, None);
        let link2 = cx.update(crate::link::unlinked);
        let (page2, vcx2) = cx.add_window_view(|_, cx| shown_page(&link2, cx));
        vcx2.simulate_window_resize(vcx2.window_handle(), size(px(1200.), px(700.)));
        link2.update(vcx2, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net2))));
        wait_for(vcx2, "initial2", |cx| is_idle(&page2, cx));

        page2.update(vcx2, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(vcx2, "day2 loaded", |cx| is_idle(&page2, cx));
        let key2 = page2.read_with(vcx2, |p, _| p.feed.pages[0].sessions[0].key);
        page2.update(vcx2, |p, cx| p.expand_session(key2, GapTarget::After, cx));
        wait_for(vcx2, "expanded2 to 260", |cx| is_idle(&page2, cx));

        let scroll2 = page2.read_with(vcx2, |p, _| p.scroll.clone());
        scroll2.update(vcx2, |s, cx| s.jump(top230 - s.top(), 700., cx));
        // Trigger Stats-only reload (gated in flight), then scroll to play 245 BEFORE arrival:
        page2.update(vcx2, |p, cx| p.load_all_with(ReloadKind::StatsOnly, cx));
        let p245 = play_id_of(245);
        let top245 = page2.read_with(vcx2, |p, _| {
            p.feed.offset_of(&FeedAnchorKey::Play(p245)).unwrap() - 8.
        });
        scroll2.update(vcx2, |s, cx| s.jump(top245 - s.top(), 700., cx));
        let _ = rel_refresh.send(());
        wait_for(vcx2, "in-place refresh settled", |cx| is_idle(&page2, cx));
        assert_eq!(
            page2.read_with(vcx2, |p, _| p.feed.total_plays()),
            260,
            "in-place refresh must never drop plays past the 200th or re-close opened gaps"
        );
        assert!(
            (scroll2.read_with(vcx2, |s, _| s.top()) - top245).abs() < 0.5,
            "anchor must be captured on arrival so scrolling during reload is never undone"
        );

        // Part C: Failed initial feed load clears pending_feed_anchor so a later reload doesn't
        // jump to a stale anchor.
        let replies_fail = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", year_span_v(5, 1)),
            err_reply("history.sessions:around", ErrorCode::Internal, "down"),
        ];
        let (net3, _) = gated_hub(replies_fail, None);
        let link3 = cx.update(crate::link::unlinked);
        let page3 = gpui::AppContext::new(cx, |cx| shown_page(&link3, cx));
        link3.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net3))));
        wait_for(cx, "initial3", |cx| is_idle(&page3, cx));
        let visit_with_anchor = HistoryVisit {
            what: HistoryWhat::All,
            when: ymd(2016, 3, 4),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 0.,
            feed_anchor: Some(FeedAnchor {
                key: FeedAnchorKey::Play(p230),
                session_key: Some(play_id_of(1)),
                play_ms: None,
                offset: 12.,
            }),
        };
        page3.update(cx, |p, cx| p.restore(&visit_with_anchor, cx));
        wait_for(cx, "failed initial settled", |cx| is_idle(&page3, cx));
        assert!(
            page3.read_with(cx, |p, _| p.pending_feed_anchor.is_none()),
            "failed initial feed read must clear pending_feed_anchor"
        );
    }

    #[gpui::test]
    fn back_to_play_past_200_seeks_session_gap_and_restores_exact_play(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let all_plays: Vec<Value> = (1..=260_u16)
            .map(|i| {
                test_play_json(
                    i,
                    "2016-03-04",
                    10 + u32::from(i / 60),
                    u32::from(i % 60),
                    i == 1,
                    1,
                )
            })
            .collect();
        let first_200 = test_session_json(all_plays[..200].to_vec(), Some(0), Some(60));
        let next_60_page = serde_json::json!({
            "sessionStartPlayId": play_id_of(1).to_string(),
            "playCount": 260,
            "omittedAfter": 0,
            "plays": all_plays[200..260],
            "libraryRevision": 1,
        });
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.span:day:year",
                span_json(
                    260,
                    1,
                    1,
                    serde_json::json!([{
                        "period": "2016-03-04",
                        "plays": 260,
                        "days": 1,
                        "layers": []
                    }]),
                ),
            ),
            // Unscoped aroundPlayId for play #230 returns capped [0..200] + omittedAfter: 60:
            reply(
                "history.sessions:around",
                sessions_page_json(vec![first_200], None, None, 1),
            ),
            // Client automatically follows trailing gap via history.session:
            reply("history.session", next_60_page),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        let p230 = play_id_of(230);
        let visit = HistoryVisit {
            what: HistoryWhat::All,
            when: ymd(2016, 3, 4),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 0.,
            feed_anchor: Some(FeedAnchor {
                key: FeedAnchorKey::Play(p230),
                session_key: Some(play_id_of(1)),
                play_ms: None,
                offset: 14.,
            }),
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        wait_for(cx, "restored via gap seek", |cx| is_idle(&page, cx));
        let expected_top = page.read_with(cx, |p, _| {
            p.feed.offset_of(&FeedAnchorKey::Play(p230)).unwrap() - 14.
        });
        let actual_top = page.read_with(cx, |p, cx| p.scroll.read(cx).top());
        assert!(
            (actual_top - expected_top).abs() < 0.5,
            "Back to play #230 must seek trailing gap and land at exact offset \
             ({actual_top} vs {expected_top})"
        );
    }

    #[gpui::test]
    fn day_header_facts_come_from_year_span_bucket_and_omit_when_missing_or_failed(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let first_ms = 1_457_085_600_000_i64;
        let last_ms = 1_457_125_200_000_i64;
        let partial_ses = test_session_json(
            vec![test_play_json(1, "2016-03-04", 10, 0, true, 1)],
            Some(0),
            Some(59),
        );
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Year span fails while session loads -> Day header facts MUST be None (no fallback):
            err_reply("history.span:day:year", ErrorCode::Internal, "span down"),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![partial_ses], None, None, 1),
            ),
            // Retry year span succeeds with authoritative bucket count + first/last instants:
            reply(
                "history.span:day:year",
                span_json(
                    60,
                    1,
                    1,
                    serde_json::json!([{
                        "period": "2016-03-04",
                        "plays": 60,
                        "days": 1,
                        "firstPlayedAtMs": first_ms,
                        "firstUtcOffsetMinutes": -300,
                        "lastPlayedAtMs": last_ms,
                        "lastUtcOffsetMinutes": 60,
                        "layers": []
                    }]),
                ),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, vcx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        vcx.simulate_window_resize(vcx.window_handle(), size(px(1200.), px(700.)));
        link.update(vcx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(vcx, "initial", |cx| is_idle(&page, cx));

        let d = CalendarDate::parse_ymd("2016-03-04").unwrap();
        page.update(vcx, |p, cx| p.choose_when(HistoryWhen::Day(d), cx));
        wait_for(vcx, "day loaded with failed year span", |cx| {
            is_idle(&page, cx)
        });
        assert!(vcx.refresh().is_ok());
        assert_eq!(
            page.read_with(vcx, |p, _| p.day_bucket_in_year_span(&HistoryWhat::All, d)),
            None,
            "missing/failed year span must yield no day facts rather than guessing \
             from loaded plays"
        );
        assert!(views::render_day_facts(&HistoryWhat::All, d, None, false, 1200.).is_none());
        assert!(
            vcx.debug_bounds("history-day-facts-time").is_none(),
            "day header time range must not render while year span is missing"
        );

        page.update(vcx, |p, cx| p.retry_year_span(cx));
        wait_for(vcx, "year span retry settled", |cx| is_idle(&page, cx));
        assert!(vcx.refresh().is_ok());
        let facts = page
            .read_with(vcx, |p, _| p.day_bucket_in_year_span(&HistoryWhat::All, d))
            .unwrap();
        assert_eq!(facts.plays, 60);
        assert_eq!(facts.first_played_at_ms, Some(first_ms));
        assert_eq!(facts.first_utc_offset_minutes, Some(-300));
        assert_eq!(facts.last_played_at_ms, Some(last_ms));
        assert_eq!(facts.last_utc_offset_minutes, Some(60));
        let range = views::day_facts_time_range(facts, false).unwrap();
        assert!(
            range.contains('–'),
            "distinct first/last instants must render a start–end time range, got {range:?}"
        );
        // Pin mixed UTC-5 (-300) and UTC+1 (+60) offsets on Day header facts regardless of host TZ.
        assert_eq!(
            views::day_facts_time_range(
                DayBucketFacts {
                    plays: 2,
                    first_played_at_ms: Some(1_710_080_100_000),
                    first_utc_offset_minutes: Some(-300),
                    last_played_at_ms: Some(1_710_106_800_000),
                    last_utc_offset_minutes: Some(60),
                },
                true,
            )
            .as_deref(),
            Some("9:15 am – 10:40 pm")
        );
        assert_eq!(
            views::day_facts_time_range(
                DayBucketFacts {
                    plays: 60,
                    first_played_at_ms: None,
                    first_utc_offset_minutes: None,
                    last_played_at_ms: None,
                    last_utc_offset_minutes: None,
                },
                false,
            ),
            None
        );
        assert!(
            vcx.debug_bounds("history-day-facts-time").is_some(),
            "day header must render the time range element from the year span bucket"
        );
    }

    #[gpui::test]
    fn day_strip_jump_cancels_older_edge_retry_and_clears_retrying_flag(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_retry, gate_retry) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let older_cur = serde_json::json!({
            "playedAtMs": 1_457_000_000_000_i64,
            "playId": play_id_of(10).to_string(),
        });
        let ses_d4 = dense_session(100, "2016-03-04", 10, 5);
        let ses_d5 = dense_session(200, "2016-03-05", 11, 5);
        let stale_d3 = dense_session(50, "2016-03-03", 9, 4);
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.span:day:year",
                span_json(
                    10,
                    2,
                    1,
                    serde_json::json!([
                        { "period": "2016-03-04", "plays": 5, "days": 1, "layers": [] },
                        { "period": "2016-03-05", "plays": 5, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            // Initial Day(2016-03-04) returns both Mar 4 and Mar 5 plus older cursor:
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses_d4, ses_d5], Some(older_cur), None, 1),
            ),
            // Automatic prefetch of older edge fails -> shows Try again:
            err_reply("history.sessions:before", ErrorCode::Internal, "older down"),
            // Manual retry of older edge is gated in flight:
            GatedReply {
                method: "history.sessions:before",
                outcome: Ok(sessions_page_json(vec![stale_d3], None, None, 1)),
                gate: Some(gate_retry),
            },
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "day loaded and older edge failed", |cx| {
            is_idle(&page, cx)
        });
        assert!(page.read_with(cx, |p, _| p.feed.older_read.has_problem()));

        // Click Try again -> retrying becomes true while older read is in flight:
        page.update(cx, |p, cx| p.retry_feed_edge(FeedDir::Older, cx));
        assert!(page.read_with(cx, |p, _| {
            let cur = p.feed.older_cursor().unwrap();
            p.feed.older_read.is_reading()
                && p.feed
                    .older_read
                    .problem_for(&cur)
                    .is_some_and(|pr| pr.retrying)
        }));

        // Jump to loaded Mar 5 in the strip -> cancels older read AND clears retrying:
        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 5), cx));
        assert!(page.read_with(cx, |p, _| {
            let cur = p.feed.older_cursor().unwrap();
            !p.feed.older_read.is_reading()
                && p.feed
                    .older_read
                    .problem_for(&cur)
                    .is_some_and(|pr| !pr.retrying)
        }));
        let _ = rel_retry.send(());
        cx.run_until_parked();
        assert_eq!(
            page.read_with(cx, |p, _| p.feed.total_plays()),
            10,
            "cancelled older edge answer must never be merged after in-window day jump"
        );
    }

    #[gpui::test]
    fn reload_at_day_keeps_strip_and_steppers_intact_until_refreshed(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_year, gate_year) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let span_v = |rev: u64| {
            span_json(
                15,
                3,
                rev,
                serde_json::json!([
                    { "period": "2016-03-03", "plays": 5, "days": 1, "layers": [] },
                    { "period": "2016-03-04", "plays": 5, "days": 1, "layers": [] },
                    { "period": "2016-03-05", "plays": 5, "days": 1, "layers": [] }
                ]),
            )
        };
        let ses = dense_session(100, "2016-03-04", 10, 5);
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", span_v(1)),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses.clone()], None, None, 1),
            ),
            // Reload with year span gated: strip and day steppers MUST remain intact!
            reply("history.span:all-month", two_year_gap_span_json(2)),
            GatedReply {
                method: "history.span:day:year",
                outcome: Ok(span_v(2)),
                gate: Some(gate_year),
            },
            reply(
                "history.sessions:refresh",
                sessions_page_json(vec![ses], None, None, 2),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.can_step(-1) && p.can_step(1)));

        page.update(cx, |p, cx| p.load_all(cx));
        assert!(
            page.read_with(cx, |p, _| {
                p.find_year_span(&HistoryWhat::All, 2016).is_some()
                    && p.can_step(-1)
                    && p.can_step(1)
            }),
            "reload at Day must keep #days strip data and steppers enabled until refreshed"
        );
        let _ = rel_year.send(());
        wait_for(cx, "reload settled", |cx| is_idle(&page, cx));
    }

    #[gpui::test]
    fn removed_subject_at_day_shows_recovery_notice_without_strip_placeholder(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open Day for a removed artist -> year span returns NotFound:
            err_reply("history.span", ErrorCode::NotFound, "artist removed"),
            err_reply(
                "history.span:day:year",
                ErrorCode::NotFound,
                "artist removed",
            ),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![dense_session(1, "2016-03-04", 10, 2)], None, None, 1),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        let gone_artist = ChosenMusic::new(
            HistorySubject::Artist {
                artist_id: Some(ritornel_contract::EntityId::from_bytes([9; 16])),
                key: None,
            },
            "Gone Artist".to_owned(),
            None,
            None,
        );
        let visit = HistoryVisit {
            what: HistoryWhat::Subject(Arc::new(gone_artist)),
            when: ymd(2016, 3, 4),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 0.,
            feed_anchor: None,
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        wait_for(cx, "not found settled", |cx| is_idle(&page, cx));
        assert!(cx.refresh().is_ok());
        assert!(
            cx.debug_bounds("history-subject-gone").is_some(),
            "removed subject at Day must render Show all music recovery notice"
        );
        assert!(
            cx.debug_bounds("history-month-strip-placeholder").is_none(),
            "removed subject at Day must not render pinned strip placeholder"
        );
        assert!(page.read_with(cx, |p, _| p.feed.is_empty()));
    }

    #[gpui::test]
    fn day_whose_only_plays_sit_in_capped_overnight_session_gap_seeks_and_lands_on_new_day(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        // 260-play overnight session: plays 1..=200 on 2016-03-04, plays 201..=260 on 2016-03-05.
        let mut plays = Vec::new();
        for i in 1..=200_u16 {
            plays.push(test_play_json(
                i,
                "2016-03-04",
                20 + u32::from(i / 60),
                u32::from(i % 60),
                i == 1,
                1,
            ));
        }
        for i in 201..=260_u16 {
            plays.push(test_play_json(
                i,
                "2016-03-05",
                u32::from((i - 201) / 60),
                u32::from((i - 201) % 60),
                false,
                1,
            ));
        }
        let capped_head = test_session_json(plays[..200].to_vec(), Some(0), Some(60));
        let trailing_mar5 = serde_json::json!({
            "sessionStartPlayId": play_id_of(1).to_string(),
            "playCount": 260,
            "omittedAfter": 0,
            "plays": plays[200..260],
            "libraryRevision": 1,
        });
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.span:day:year",
                span_json(
                    260,
                    2,
                    1,
                    serde_json::json!([
                        { "period": "2016-03-04", "plays": 200, "days": 1, "layers": [] },
                        { "period": "2016-03-05", "plays": 60, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            // Opening 2016-03-05 returns the capped Mar 4 overnight session with omittedAfter: 60:
            reply(
                "history.sessions:date",
                sessions_page_json(vec![capped_head], None, None, 1),
            ),
            // Automatic gap seek loads plays 201..=260 revealing 2016-03-05's midnight divider!
            reply("history.session", trailing_mar5),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        let mar5 = CalendarDate::parse_ymd("2016-03-05").unwrap();
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Day(mar5), cx));
        wait_for(cx, "overnight gap seek settled", |cx| is_idle(&page, cx));
        let top = page.read_with(cx, |p, cx| p.scroll.read(cx).top());
        let expected = page
            .read_with(cx, |p, _| p.feed.landing_offset_for_date(mar5))
            .unwrap();
        assert!((top - expected).abs() < 0.5);
        assert_eq!(
            page.read_with(cx, |p, _| p.feed.reading_state(top).0),
            Some(mar5),
            "reading state at landing must be 2016-03-05 so scrolling does not flip back to Mar 4"
        );
    }

    #[gpui::test]
    fn around_play_landing_in_different_year_syncs_new_year_span(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let ses_2018 = dense_session(300, "2018-06-12", 14, 4);
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Initial restore asks for fallback year 2016, but aroundPlayId resolves in 2018:
            reply(
                "history.span:day:year",
                span_json(1, 1, 1, serde_json::json!([])),
            ),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![ses_2018], None, None, 1),
            ),
            // Landing in 2018 MUST sync 2018's year span!
            reply(
                "history.span:day:year",
                span_json(
                    4,
                    1,
                    1,
                    serde_json::json!([{
                        "period": "2018-06-12",
                        "plays": 4,
                        "days": 1,
                        "layers": []
                    }]),
                ),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        let visit = HistoryVisit {
            what: HistoryWhat::All,
            when: ymd(2016, 3, 4),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 0.,
            feed_anchor: Some(FeedAnchor {
                key: FeedAnchorKey::Play(play_id_of(301)),
                session_key: None,
                play_ms: None,
                offset: 0.,
            }),
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        wait_for(cx, "landed in 2018 and synced 2018 span", |cx| {
            is_idle(&page, cx)
        });
        assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2018, 6, 12));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .find_year_span(&HistoryWhat::All, 2018)
                .map(|s| s.plays)),
            Some(4),
            "landing in another year via aroundPlayId must sync the new year's daily span"
        );
    }

    #[gpui::test]
    fn song_end_refresh_while_older_page_in_flight_or_failed_never_interleaves_older_below_newest(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_older, gate_older) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let ses_older = test_session_json(
            vec![test_play_json(10, "2016-03-03", 10, 0, true, 1)],
            Some(0),
            Some(0),
        );
        let ses_today_v1 = test_session_json(
            vec![test_play_json(20, "2016-03-04", 10, 0, true, 1)],
            Some(0),
            Some(0),
        );
        let ses_today_v2 = test_session_json(
            vec![
                test_play_json(20, "2016-03-04", 10, 0, true, 2),
                test_play_json(21, "2016-03-04", 10, 4, false, 2),
            ],
            Some(0),
            Some(0),
        );
        let older_cur = serde_json::json!({
            "playedAtMs": 1_457_085_600_000_i64,
            "playId": play_id_of(20).to_string(),
        });
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.span:day:year",
                span_json(
                    2,
                    2,
                    1,
                    serde_json::json!([
                        { "period": "2016-03-03", "plays": 1, "days": 1, "layers": [] },
                        { "period": "2016-03-04", "plays": 1, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            // Initial Day landing at newest end (older cursor present -> prefetches older page):
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses_today_v1], Some(older_cur.clone()), None, 1),
            ),
            // Older page held in flight while a new song ends!
            GatedReply {
                method: "history.sessions:before",
                outcome: Ok(sessions_page_json(vec![ses_older.clone()], None, None, 1)),
                gate: Some(gate_older),
            },
            // Song ends -> Stats reload refreshes newest end (returns both sessions in order):
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply(
                "history.span:day:year",
                span_json(
                    3,
                    2,
                    2,
                    serde_json::json!([
                        { "period": "2016-03-03", "plays": 1, "days": 1, "layers": [] },
                        { "period": "2016-03-04", "plays": 2, "days": 1, "layers": [] }
                    ]),
                ),
            ),
            reply(
                "history.sessions:refresh",
                sessions_page_json(vec![ses_older, ses_today_v2], None, None, 2),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "older edge read in flight", |cx| {
            page.read_with(cx, |p, _| p.feed.settled && p.feed.older_read.is_reading())
        });

        // Trigger Stats reload while older page is still in flight; then release stale older page.
        page.update(cx, |p, cx| p.load_all_with(ReloadKind::StatsOnly, cx));
        let _ = rel_older.send(());
        wait_for(cx, "refresh settled", |cx| is_idle(&page, cx));

        let keys: Vec<PlayId> = page.read_with(cx, |p, _| {
            p.feed
                .pages
                .iter()
                .flat_map(|pg| pg.sessions.iter())
                .map(|s| s.key)
                .collect()
        });
        assert_eq!(
            keys,
            vec![play_id_of(10), play_id_of(20)],
            "older session must sit strictly before newest session, never appended below it"
        );
        assert_eq!(
            page.read_with(cx, |p, _| p.feed.pages[0].sessions[1].session.plays.len()),
            2
        );
    }

    #[gpui::test]
    fn metadata_reload_in_past_window_refreshes_all_loaded_days_via_multi_page_walk(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let mut p_mar3_old = test_play_json(10, "2016-03-03", 10, 0, true, 1);
        p_mar3_old["track"]["title"] = serde_json::json!("Old Mar 3 Title");
        let mut p_mar4_old = test_play_json(20, "2016-03-04", 10, 0, true, 1);
        p_mar4_old["track"]["title"] = serde_json::json!("Old Mar 4 Title");
        let mut p_mar3_new = p_mar3_old.clone();
        p_mar3_new["track"]["title"] = serde_json::json!("Renamed Mar 3 Title");
        let mut p_mar4_new = p_mar4_old.clone();
        p_mar4_new["track"]["title"] = serde_json::json!("Renamed Mar 4 Title");

        let ses_mar3_old = test_session_json(vec![p_mar3_old], Some(0), Some(0));
        let ses_mar4_old = test_session_json(vec![p_mar4_old], Some(0), Some(0));
        let ses_mar3_new = test_session_json(vec![p_mar3_new], Some(0), Some(0));
        let ses_mar4_new = test_session_json(vec![p_mar4_new], Some(0), Some(0));
        let cur_mar4 = serde_json::json!({
            "playedAtMs": 1_457_085_600_000_i64,
            "playId": play_id_of(20).to_string(),
        });
        let cur_newer = serde_json::json!({
            "playedAtMs": 1_457_200_000_000_i64,
            "playId": play_id_of(99).to_string(),
        });
        let year_v = |rev: u64| {
            span_json(
                2,
                2,
                rev,
                serde_json::json!([
                    { "period": "2016-03-03", "plays": 1, "days": 1, "layers": [] },
                    { "period": "2016-03-04", "plays": 1, "days": 1, "layers": [] }
                ]),
            )
        };
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Open Day 2016-03-04 (past window with newer cursor); prefetches older Mar 3 page:
            reply("history.span:day:year", year_v(1)),
            reply(
                "history.sessions:date",
                sessions_page_json(
                    vec![ses_mar4_old],
                    Some(cur_mar4.clone()),
                    Some(cur_newer.clone()),
                    1,
                ),
            ),
            reply(
                "history.sessions:before",
                sessions_page_json(vec![ses_mar3_old], None, Some(cur_mar4.clone()), 1),
            ),
            // Metadata reload refreshes Mar 4 (around) AND walks before to refresh Mar 3 too:
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply("history.span:day:year", year_v(2)),
            reply(
                "history.sessions:around",
                sessions_page_json(
                    vec![ses_mar4_new],
                    Some(cur_mar4.clone()),
                    Some(cur_newer),
                    2,
                ),
            ),
            reply(
                "history.sessions:before",
                sessions_page_json(vec![ses_mar3_new], None, Some(cur_mar4), 2),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "both days loaded", |cx| {
            is_idle(&page, cx) && page.read_with(cx, |p, _| p.feed.total_plays() == 2)
        });

        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(
                ritornel_contract::LibraryEvent {
                    catalog_revision: 0,
                    library_revision: 2,
                    changed: vec![LibraryChange::Metadata],
                },
            )));
        });
        cx.background_executor
            .advance_clock(SETTLE + Duration::from_millis(50));
        wait_for(cx, "metadata multi-page refresh settled", |cx| {
            is_idle(&page, cx)
        });

        let titles: Vec<String> = page.read_with(cx, |p, _| {
            p.feed
                .pages
                .iter()
                .flat_map(|pg| pg.sessions.iter())
                .flat_map(|s| s.session.plays.iter())
                .map(|pl| pl.play.play.track.title.clone().unwrap_or_default())
                .collect()
        });
        assert_eq!(
            titles,
            vec!["Renamed Mar 3 Title", "Renamed Mar 4 Title"],
            "metadata reload in a past window must refresh every loaded neighbouring day"
        );
    }

    #[gpui::test]
    fn back_seek_only_probes_anchored_session_across_two_and_seven_sessions(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });

        let run_case = |cx: &mut gpui::TestAppContext, count: u16| {
            // Build `count` sessions on 2016-03-04, EVERY session having a trailing gap.
            // Target play sits in the LAST session (`count`).
            let mut sessions = Vec::new();
            for s in 1..=count {
                let first_id = s * 100;
                let p = test_play_json(first_id, "2016-03-04", u32::from(s) + 8, 0, true, 1);
                sessions.push(test_session_json(vec![p], Some(0), Some(20)));
            }
            let target_session_key = play_id_of(count * 100);
            let target_play_id = play_id_of(count * 100 + 15);
            let target_play = test_play_json(
                count * 100 + 15,
                "2016-03-04",
                u32::from(count) + 8,
                15,
                false,
                1,
            );
            let target_ms = target_play["playedAtMs"].as_i64().unwrap();
            let target_page = serde_json::json!({
                "sessionStartPlayId": target_session_key.to_string(),
                "playCount": 21,
                "omittedAfter": 0,
                "plays": [target_play],
                "libraryRevision": 1,
            });
            let replies = vec![
                reply("history.span:all-month", tall_span_json(1)),
                reply("history.artists", empty("artists")),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
                reply(
                    "history.span:day:year",
                    span_json(
                        u64::from(count) * 21,
                        1,
                        1,
                        serde_json::json!([{
                            "period": "2016-03-04",
                            "plays": u64::from(count) * 21,
                            "days": 1,
                            "layers": []
                        }]),
                    ),
                ),
                reply(
                    "history.sessions:around",
                    sessions_page_json(sessions, None, None, 1),
                ),
                reply("history.session", target_page),
            ];
            let (net, asked) = gated_hub(replies, None);
            let link = cx.update(crate::link::unlinked);
            let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
            link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
            wait_for(cx, "initial", |cx| is_idle(&page, cx));

            let visit = HistoryVisit {
                what: HistoryWhat::All,
                when: ymd(2016, 3, 4),
                sort: HistorySort::MostPlayed,
                expanded: ExpandedLists::default(),
                top: 0.,
                feed_anchor: Some(FeedAnchor {
                    key: FeedAnchorKey::Play(target_play_id),
                    session_key: Some(target_session_key),
                    play_ms: Some(target_ms),
                    offset: 10.,
                }),
            };
            page.update(cx, |p, cx| p.restore(&visit, cx));
            wait_for(cx, "targeted seek settled", |cx| is_idle(&page, cx));

            let session_calls: Vec<Value> = asked
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| m == "history.session")
                .map(|(_, p)| p.clone())
                .collect();
            assert_eq!(
                session_calls.len(),
                1,
                "seek with {count} sessions must make 1 history.session call, got {session_calls:?}"
            );
            assert_eq!(
                session_calls[0]["afterPlayId"].as_str(),
                Some(target_session_key.to_string().as_str()),
                "seek must open ONLY session {count}'s gap, never an earlier session's"
            );
            assert!(
                page.read_with(cx, |p, _| p
                    .feed
                    .offset_of(&FeedAnchorKey::Play(target_play_id))
                    .is_some()),
                "target play in session {count} must be restored"
            );
        };

        run_case(cx, 2);
        run_case(cx, 7);
    }

    #[gpui::test]
    fn dropped_connection_during_seek_restarts_and_settles_on_reconnect(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_seek, gate_seek) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let p1 = test_play_json(1, "2016-03-04", 10, 0, true, 1);
        let p230 = test_play_json(230, "2016-03-04", 12, 30, false, 1);
        let p230_ms = p230["playedAtMs"].as_i64().unwrap();
        let ses_capped = test_session_json(vec![p1], Some(0), Some(60));
        let gap_page = serde_json::json!({
            "sessionStartPlayId": play_id_of(1).to_string(),
            "playCount": 61,
            "omittedAfter": 0,
            "plays": [p230],
            "libraryRevision": 1,
        });
        let year_v = span_json(
            61,
            1,
            1,
            serde_json::json!([{
                "period": "2016-03-04",
                "plays": 61,
                "days": 1,
                "layers": []
            }]),
        );

        let replies1 = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", year_v.clone()),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![ses_capped.clone()], None, None, 1),
            ),
            GatedReply {
                method: "history.session",
                outcome: Ok(gap_page.clone()),
                gate: Some(gate_seek),
            },
        ];
        let replies2 = vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.span:day:year", year_v),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![ses_capped], None, None, 1),
            ),
            reply("history.session", gap_page),
        ];

        let (net1, _) = gated_hub(replies1, None);
        let (net2, _) = gated_hub(replies2, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net1))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        let visit = HistoryVisit {
            what: HistoryWhat::All,
            when: ymd(2016, 3, 4),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 0.,
            feed_anchor: Some(FeedAnchor {
                key: FeedAnchorKey::Play(play_id_of(230)),
                session_key: Some(play_id_of(1)),
                play_ms: Some(p230_ms),
                offset: 12.,
            }),
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        wait_for(cx, "seek in flight with loaded pages", |cx| {
            page.read_with(cx, |p, _| {
                !p.feed.pages.is_empty() && !p.feed.settled && p.feed.initial.is_reading()
            })
        });

        // Connection drops mid-seek -> cancels seek, leaves settled == false.
        link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
        drop(rel_seek);
        assert!(page.read_with(cx, |p, _| !p.feed.settled && !p.feed.initial.is_reading()));

        // Reconnect -> must restart initial + seek and settle cleanly (not freeze!).
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net2))));
        wait_for(cx, "reconnected seek settled", |cx| is_idle(&page, cx));
        assert!(
            page.read_with(cx, |p, _| p.feed.settled),
            "reconnecting after a mid-seek drop must restart and settle the feed"
        );
        assert!(
            page.read_with(cx, |p, _| p
                .feed
                .offset_of(&FeedAnchorKey::Play(play_id_of(230)))
                .is_some()),
            "target play must be restored after reconnect"
        );
    }

    #[gpui::test]
    fn failed_refresh_retries_once_then_leaves_content_quietly(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let ses_v1 = test_session_json(
            vec![test_play_json(10, "2016-03-04", 10, 0, true, 1)],
            Some(0),
            Some(0),
        );
        let ses_v2 = test_session_json(
            vec![
                test_play_json(10, "2016-03-04", 10, 0, true, 2),
                test_play_json(11, "2016-03-04", 10, 4, false, 2),
            ],
            Some(0),
            Some(0),
        );
        let year_v = |plays: u64, rev: u64| {
            span_json(
                plays,
                1,
                rev,
                serde_json::json!([{
                    "period": "2016-03-04",
                    "plays": plays,
                    "days": 1,
                    "layers": []
                }]),
            )
        };
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", year_v(1, 1)),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses_v1], None, None, 1),
            ),
            // Reload 1: first refresh fails, automatic single retry succeeds -> updates to 2 plays!
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply("history.span:day:year", year_v(2, 2)),
            err_reply("history.sessions:refresh", ErrorCode::Internal, "transient"),
            reply(
                "history.sessions:refresh",
                sessions_page_json(vec![ses_v2], None, None, 2),
            ),
            // Reload 2: both attempts fail -> stops after 2 calls, keeps 2 plays, no error notice!
            reply("history.span:all-month", two_year_gap_span_json(3)),
            reply("history.span:day:year", year_v(2, 3)),
            err_reply("history.sessions:refresh", ErrorCode::Internal, "down 1"),
            err_reply("history.sessions:refresh", ErrorCode::Internal, "down 2"),
        ];

        let (net, asked) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        let notices: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let notices_log = Arc::clone(&notices);
        let _sub = cx.update(|cx| {
            cx.subscribe(&page, move |_, ev: &HistoryEvent, _| {
                if let HistoryEvent::Notice(msg) = ev {
                    notices_log.lock().unwrap().push(*msg);
                }
            })
        });
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(cx, "day loaded", |cx| is_idle(&page, cx));

        // Reload 1: retries once and succeeds.
        let before1 = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.load_all_with(ReloadKind::StatsOnly, cx));
        wait_for(cx, "reload 1 settled", |cx| is_idle(&page, cx));
        assert_eq!(
            asked.lock().unwrap()[before1..]
                .iter()
                .filter(|(m, _)| m == "history.sessions")
                .count(),
            2
        );
        assert_eq!(page.read_with(cx, |p, _| p.feed.total_plays()), 2);

        // Reload 2: retries once then stops quietly, leaving 2 plays intact and no notice.
        let before2 = asked.lock().unwrap().len();
        page.update(cx, |p, cx| p.load_all_with(ReloadKind::StatsOnly, cx));
        wait_for(cx, "reload 2 settled", |cx| is_idle(&page, cx));
        assert_eq!(
            asked.lock().unwrap()[before2..]
                .iter()
                .filter(|(m, _)| m == "history.sessions")
                .count(),
            2
        );
        assert_eq!(page.read_with(cx, |p, _| p.feed.total_plays()), 2);
        assert!(
            page.read_with(cx, |p, _| !p.feed.initial.has_problem()
                && !p.feed.refresh_read.has_problem()),
            "failed refresh after retry must not leave an alarming error notice"
        );
        assert!(notices.lock().unwrap().is_empty());
    }

    #[gpui::test]
    fn failed_seek_emits_notice_and_stays_where_reader_was(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let all_plays: Vec<Value> = (1..=25_u16)
            .map(|i| test_play_json(i, "2016-03-04", 10, u32::from(i), i == 1, 1))
            .collect();
        let first_15_v1 = test_session_json(all_plays[..15].to_vec(), Some(0), Some(10));
        let gap_10 = serde_json::json!({
            "sessionStartPlayId": play_id_of(1).to_string(),
            "playCount": 25,
            "omittedAfter": 0,
            "plays": all_plays[15..25],
            "libraryRevision": 1,
        });
        // Session grows to 26 plays -> refresh replaces it with first 15 + gap 11, then seek fails!
        let first_15_v2 = test_session_json(all_plays[..15].to_vec(), Some(0), Some(11));
        let year_v = |plays: u64, rev: u64| {
            span_json(
                plays,
                1,
                rev,
                serde_json::json!([{
                    "period": "2016-03-04",
                    "plays": plays,
                    "days": 1,
                    "layers": []
                }]),
            )
        };
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply("history.span:day:year", year_v(25, 1)),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![first_15_v1], None, None, 1),
            ),
            reply("history.session", gap_10),
            // Stats reload replaces session (count grew 25 -> 26), then seek RPC fails:
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply("history.span:day:year", year_v(26, 2)),
            reply(
                "history.sessions:refresh",
                sessions_page_json(vec![first_15_v2], None, None, 2),
            ),
            err_reply("history.session", ErrorCode::Internal, "gap down"),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, vcx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        vcx.simulate_window_resize(vcx.window_handle(), size(px(1200.), px(400.)));
        let notices: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let notices_log = Arc::clone(&notices);
        let _sub = vcx.update(|_, cx| {
            cx.subscribe(&page, move |_, ev: &HistoryEvent, _| {
                if let HistoryEvent::Notice(msg) = ev {
                    notices_log.lock().unwrap().push(*msg);
                }
            })
        });
        link.update(vcx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(vcx, "initial", |cx| is_idle(&page, cx));

        page.update(vcx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
        wait_for(vcx, "day loaded", |cx| is_idle(&page, cx));
        let sk = page.read_with(vcx, |p, _| p.feed.pages[0].sessions[0].key);
        page.update(vcx, |p, cx| p.expand_session(sk, GapTarget::After, cx));
        wait_for(vcx, "expanded to 25", |cx| is_idle(&page, cx));

        // Scroll down to play 20 (well below top of day).
        let p20_top = page.read_with(vcx, |p, _| {
            p.feed
                .offset_of(&FeedAnchorKey::Play(play_id_of(20)))
                .unwrap()
                - 10.
        });
        let scroll = page.read_with(vcx, |p, _| p.scroll.clone());
        scroll.update(vcx, |s, cx| s.jump(p20_top - s.top(), 400., cx));
        assert!(scroll.read_with(vcx, |s, _| s.top()) > 200.);

        // Refresh replaces session and triggers seek for play 20, which fails:
        page.update(vcx, |p, cx| p.load_all_with(ReloadKind::StatsOnly, cx));
        wait_for(vcx, "failed post-refresh seek settled", |cx| {
            is_idle(&page, cx)
        });

        assert_eq!(
            notices.lock().unwrap().as_slice(),
            &[SEEK_FAILED_NOTICE],
            "failed seek must notify the listener that the play could not be reached"
        );
        assert!(
            scroll.read_with(vcx, |s, _| s.top()) > 100.,
            "failed post-refresh seek must stay near where the reader was instead of jumping to 0"
        );
    }

    #[gpui::test]
    fn subject_day_stats_reload_keeps_opened_gap_and_clearing_music_at_play_230_restores_play_230(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let sub = HistorySubject::Artist {
            artist_id: Some(ritornel_contract::EntityId::from_bytes([7; 16])),
            key: None,
        };
        let artist = ChosenMusic::new(sub, "Alder".to_owned(), None, None);

        // 260-play session on 2016-03-04: plays 1..=260; matches at 10 and 230.
        let all_plays: Vec<Value> = (1..=260_u16)
            .map(|i| {
                test_play_json(
                    i,
                    "2016-03-04",
                    10 + u32::from(i / 60),
                    u32::from(i % 60),
                    i == 1,
                    1,
                )
            })
            .collect();
        let mut p10 = all_plays[9].clone();
        p10["matched"] = Value::Bool(true);
        let mut p230 = all_plays[229].clone();
        p230["matched"] = Value::Bool(true);
        p230["omittedBefore"] = Value::from(219);
        let mut scoped_ses = test_session_json(vec![p10, p230], Some(9), Some(30));
        scoped_ses["sessionStartPlayId"] = Value::String(play_id_of(1).to_string());
        scoped_ses["playCount"] = Value::from(260);
        scoped_ses["matchedCount"] = Value::from(2);

        let mid_page = serde_json::json!({
            "sessionStartPlayId": play_id_of(1).to_string(),
            "playCount": 260,
            "matchedCount": 2,
            "omittedAfter": 0,
            "plays": all_plays[10..229],
            "libraryRevision": 1,
        });
        let unscoped_first_200 = test_session_json(all_plays[..200].to_vec(), Some(0), Some(60));
        let unscoped_next_60 = serde_json::json!({
            "sessionStartPlayId": play_id_of(1).to_string(),
            "playCount": 260,
            "omittedAfter": 0,
            "plays": all_plays[200..260],
            "libraryRevision": 2,
        });
        let year_span_v = |plays: u64, rev: u64| {
            span_json(
                plays,
                1,
                rev,
                serde_json::json!([{
                    "period": "2016-03-04",
                    "plays": plays,
                    "days": 1,
                    "layers": []
                }]),
            )
        };

        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Restore chosen artist at Day 2016-03-04 (newest end):
            reply("history.span:month", month_span_json(2, 1, "2016-03", 1)),
            reply("history.span:day:year", year_span_v(2, 1)),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![scoped_ses.clone()], None, None, 1),
            ),
            // Expand middle gap between play 10 and play 230:
            reply("history.session", mid_page),
            // Stats reload while at newest end -> refreshes in place, MUST keep middle gap open!
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply(
                "history.span:sub-month",
                month_span_json(2, 1, "2016-03", 2),
            ),
            reply("history.span:day:year", year_span_v(2, 2)),
            reply(
                "history.sessions:refresh",
                sessions_page_json(vec![scoped_ses], None, None, 2),
            ),
            // Clear music while anchored at play 230 -> unscoped aroundPlayId returns capped
            // [0..200] + omittedAfter: 60 -> client automatically seeks trailing gap to play 230!
            reply("history.span:day:year", year_span_v(260, 2)),
            reply(
                "history.sessions:around",
                sessions_page_json(vec![unscoped_first_200], None, None, 2),
            ),
            reply("history.session", unscoped_next_60),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let (page, vcx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
        vcx.simulate_window_resize(vcx.window_handle(), size(px(1200.), px(700.)));
        link.update(vcx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(vcx, "initial", |cx| is_idle(&page, cx));

        let visit = HistoryVisit {
            what: HistoryWhat::Subject(Arc::new(artist)),
            when: ymd(2016, 3, 4),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 0.,
            feed_anchor: None,
        };
        page.update(vcx, |p, cx| p.restore(&visit, cx));
        wait_for(vcx, "scoped day loaded", |cx| is_idle(&page, cx));

        let key = page.read_with(vcx, |p, _| p.feed.pages[0].sessions[0].key);
        let mid_gap = GapTarget::Middle {
            left: play_id_of(10),
            right: play_id_of(230),
            side: feed::MiddleSide::AfterLeft,
        };
        page.update(vcx, |p, cx| p.expand_session(key, mid_gap, cx));
        wait_for(vcx, "middle gap expanded", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(vcx, |p, _| p.feed.total_plays()), 221);

        // Scroll to play 230 inside the expanded session, then trigger a Stats reload:
        assert!(vcx.refresh().is_ok());
        let id230 = play_id_of(230);
        let top230 = page.read_with(vcx, |p, _| {
            p.feed.offset_of(&FeedAnchorKey::Play(id230)).unwrap() - 60.
        });
        let scroll = page.read_with(vcx, |p, _| p.scroll.clone());
        let content_h = page.read_with(vcx, |p, _| p.day_content_height());
        scroll.update(vcx, |s, _| s.set_top_with_height(top230, content_h));

        link.update(vcx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(
                ritornel_contract::LibraryEvent {
                    catalog_revision: 0,
                    library_revision: 2,
                    changed: vec![LibraryChange::Stats],
                },
            )));
        });
        vcx.background_executor
            .advance_clock(SETTLE + Duration::from_millis(50));
        wait_for(vcx, "stats reload settled", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(vcx, |p, _| p.feed.total_plays()),
            221,
            "Stats reload must never re-close an opened middle gap"
        );
        assert!(
            (scroll.read_with(vcx, |s, _| s.top()) - top230).abs() < 0.5,
            "Stats reload must keep play 230 anchored"
        );

        // Now clear music (All) while standing on play 230:
        page.update(vcx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
        wait_for(vcx, "cleared music settled via gap seek", |cx| {
            is_idle(&page, cx)
        });
        assert_eq!(page.read_with(vcx, |p, _| p.feed.total_plays()), 260);
        let expected_top = page.read_with(vcx, |p, _| {
            p.feed.offset_of(&FeedAnchorKey::Play(id230)).unwrap() - 60.
        });
        let actual_top = scroll.read_with(vcx, |s, _| s.top());
        assert!(
            (actual_top - expected_top).abs() < 40.,
            "clearing music at play 230 must seek into trailing gap and anchor on play 230"
        );
    }

    #[gpui::test]
    fn latest_plays_recovers_on_reload_and_stays_visible_while_refreshing(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (rel_refresh, gate_refresh) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let ses_v1 = dense_session(10, "2016-03-04", 10, 3);
        let ses_v2 = dense_session(20, "2016-03-05", 11, 4);
        let replies = vec![
            // Initial AllTime load: Latest plays FAILS!
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            err_reply("history.sessions:latest", ErrorCode::Internal, "rail down"),
            // Reload 1 -> MUST retry the failed rail and succeed with 3 plays!
            reply("history.span:all-month", tall_span_json(2)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            reply(
                "history.sessions:latest",
                sessions_page_json(vec![ses_v1], None, None, 2),
            ),
            // Reload 2 (gated) -> old rail stays visible while fresh rail is in flight!
            reply("history.span:all-month", tall_span_json(3)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            GatedReply {
                method: "history.sessions:latest",
                outcome: Ok(sessions_page_json(vec![ses_v2], None, None, 3)),
                gate: Some(gate_refresh),
            },
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial with failed rail", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.latest_problem().is_some()));

        // Reload 1 recovers the failed rail without manual click:
        page.update(cx, |p, cx| p.load_all(cx));
        wait_for(cx, "reload 1 recovered rail", |cx| is_idle(&page, cx));
        assert!(page.read_with(cx, |p, _| p.latest_problem().is_none()));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .latest_for_current()
                .map(|s| s.sessions[0].plays.len())),
            Some(3)
        );

        // Reload 2 keeps existing rail visible until refreshed data arrives:
        page.update(cx, |p, cx| p.load_all(cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .latest_for_current()
                .map(|s| s.sessions[0].plays.len())),
            Some(3),
            "reload must keep Latest plays rail visible while refreshing"
        );
        let _ = rel_refresh.send(());
        wait_for(cx, "reload 2 replaced rail", |cx| is_idle(&page, cx));
        assert_eq!(
            page.read_with(cx, |p, _| p
                .latest_for_current()
                .map(|s| s.sessions[0].plays.len())),
            Some(4)
        );
    }

    #[gpui::test]
    fn leaving_all_time_cancels_inflight_latest_plays_read(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let (rel_latest, gate_latest) = oneshot::channel();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            GatedReply {
                method: "history.sessions:latest",
                outcome: Ok(sessions_page_json(
                    vec![dense_session(1, "2016-03-04", 10, 2)],
                    None,
                    None,
                    1,
                )),
                gate: Some(gate_latest),
            },
            // Year(2018) view:
            reply(
                "history.span:day:year",
                span_json(5, 1, 1, serde_json::json!([])),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "latest read in flight", |cx| {
            page.read_with(cx, |p, _| p.latest_reads.is_reading())
        });

        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
        assert!(
            page.read_with(cx, |p, _| !p.latest_reads.is_reading()),
            "leaving All time must cancel in-flight Latest plays read immediately"
        );
        let _ = rel_latest.send(());
        wait_for(cx, "year settled", |cx| is_idle(&page, cx));
        assert!(
            page.read_with(cx, |p, _| p.latest_for_current().is_none()),
            "late answer from cancelled Latest plays read must be dropped"
        );
    }

    #[gpui::test]
    fn scoped_day_stats_reload_adds_trailing_and_middle_gap_as_other_music_and_artist_play(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let sub = HistorySubject::Artist {
            artist_id: Some(ritornel_contract::EntityId::from_bytes([7; 16])),
            key: None,
        };
        let artist = ChosenMusic::new(sub, "Alder".to_owned(), None, None);

        // 5 artist plays -> +6 other plays -> +3 artist plays (14 total plays in one session).
        let mk_artist = |i: u16, min: u32, start: bool| {
            let mut p = test_play_json(i, "2016-03-04", 10, min, start, 1);
            p["matched"] = Value::Bool(true);
            p
        };
        let p1_5: Vec<Value> = (1..=5_u16)
            .map(|i| mk_artist(i, u32::from(i), i == 1))
            .collect();
        let mut ses_v1 = test_session_json(p1_5.clone(), Some(0), Some(0));
        ses_v1["playCount"] = Value::from(5);
        ses_v1["matchedCount"] = Value::from(5);

        // Step 2: 6 plays of other music follow -> header 11 plays, 5 rows, "6 more plays" at end.
        let mut ses_v2 = test_session_json(p1_5.clone(), Some(0), Some(6));
        ses_v2["playCount"] = Value::from(11);
        ses_v2["matchedCount"] = Value::from(5);
        ses_v2["endedAtMs"] = Value::from(1_457_086_260_000_i64);

        // Step 3: artist returns (+3 plays) -> header 14 plays, 8 rows, "6 more plays" middle gap.
        let mut p12_14: Vec<Value> = (12..=14_u16)
            .map(|i| mk_artist(i, u32::from(i), false))
            .collect();
        p12_14[0]["omittedBefore"] = Value::from(6);
        let mut plays_v3 = p1_5;
        plays_v3.extend(p12_14);
        let mut ses_v3 = test_session_json(plays_v3, Some(0), Some(0));
        ses_v3["playCount"] = Value::from(14);
        ses_v3["matchedCount"] = Value::from(8);
        ses_v3["endedAtMs"] = Value::from(1_457_086_440_000_i64);

        let year_v = |plays: u64, rev: u64| {
            span_json(
                plays,
                1,
                rev,
                serde_json::json!([{
                    "period": "2016-03-04",
                    "plays": plays,
                    "days": 1,
                    "layers": []
                }]),
            )
        };
        let replies = vec![
            reply("history.span:all-month", tall_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Initial restore of chosen artist at Day 2016-03-04:
            reply("history.span:month", month_span_json(5, 1, "2016-03", 1)),
            reply("history.span:day:year", year_v(5, 1)),
            reply(
                "history.sessions:date",
                sessions_page_json(vec![ses_v1], None, None, 1),
            ),
            // Real Stats event #1 (6 plays of other music follow):
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply(
                "history.span:sub-month",
                month_span_json(5, 1, "2016-03", 2),
            ),
            reply("history.span:day:year", year_v(5, 2)),
            reply(
                "history.sessions:refresh",
                sessions_page_json(vec![ses_v2], None, None, 2),
            ),
            // Real Stats event #2 (artist comes back with 3 plays):
            reply("history.span:all-month", two_year_gap_span_json(3)),
            reply(
                "history.span:sub-month",
                month_span_json(8, 1, "2016-03", 3),
            ),
            reply("history.span:day:year", year_v(8, 3)),
            reply(
                "history.sessions:refresh",
                sessions_page_json(vec![ses_v3], None, None, 3),
            ),
        ];

        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial", |cx| is_idle(&page, cx));

        let visit = HistoryVisit {
            what: HistoryWhat::Subject(Arc::new(artist)),
            when: ymd(2016, 3, 4),
            sort: HistorySort::MostPlayed,
            expanded: ExpandedLists::default(),
            top: 0.,
            feed_anchor: None,
        };
        page.update(cx, |p, cx| p.restore(&visit, cx));
        wait_for(cx, "scoped day loaded", |cx| is_idle(&page, cx));
        assert_eq!(page.read_with(cx, |p, _| p.feed.total_plays()), 5);

        // Event 1: 6 plays of other music follow -> header 11 plays, 5 rows, "6 more plays" tail.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(
                ritornel_contract::LibraryEvent {
                    catalog_revision: 0,
                    library_revision: 2,
                    changed: vec![LibraryChange::Stats],
                },
            )));
        });
        cx.background_executor
            .advance_clock(SETTLE + Duration::from_millis(50));
        wait_for(cx, "stats reload 1 settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            let fs = &p.feed.pages[0].sessions[0];
            assert_eq!(fs.session.play_count, Some(11));
            assert_eq!(fs.session.plays.len(), 5);
            assert_eq!(fs.session.omitted_after, Some(6));
            assert!(p.feed.items.iter().any(|it| matches!(
                it,
                FeedItem::SessionHeader {
                    count: Some(c),
                    ..
                } if c == "11 plays"
            )));
            assert!(p.feed.items.iter().any(|it| matches!(
                it,
                FeedItem::MoreRow {
                    target: GapTarget::After,
                    omitted: Some(6),
                    ..
                }
            )));
        });

        // Event 2: artist returns (+3 plays) -> header 14 plays, 8 rows, "6 more plays" middle gap.
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(
                ritornel_contract::LibraryEvent {
                    catalog_revision: 0,
                    library_revision: 3,
                    changed: vec![LibraryChange::Stats],
                },
            )));
        });
        cx.background_executor
            .advance_clock(SETTLE + Duration::from_millis(50));
        wait_for(cx, "stats reload 2 settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            let fs = &p.feed.pages[0].sessions[0];
            assert_eq!(fs.session.play_count, Some(14));
            assert_eq!(fs.session.plays.len(), 8);
            assert_eq!(fs.session.omitted_after, Some(0));
            assert_eq!(fs.middle_gaps, vec![(play_id_of(12), Some(6))]);
            assert!(p.feed.items.iter().any(|it| matches!(
                it,
                FeedItem::SessionHeader {
                    count: Some(c),
                    ..
                } if c == "14 plays"
            )));
            assert!(p.feed.items.iter().any(|it| matches!(
                it,
                FeedItem::MoreRow {
                    target: GapTarget::Middle {
                        left,
                        right,
                        ..
                    },
                    omitted: Some(6),
                    ..
                } if *left == play_id_of(5) && *right == play_id_of(12)
            )));
        });
    }

    #[gpui::test]
    fn back_to_context_play_with_music_chosen_seeks_only_target_session_middle_gap(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
        let sub = HistorySubject::Artist {
            artist_id: Some(ritornel_contract::EntityId::from_bytes([7; 16])),
            key: None,
        };
        let artist = ChosenMusic::new(sub, "Alder".to_owned(), None, None);

        for session_count in [2_usize, 7_usize] {
            let mut sessions = Vec::with_capacity(session_count);
            for s in 0..session_count {
                let base_id = (s as u16 + 1) * 50;
                let hour = 8 + s as u32;
                let mut left_p = test_play_json(base_id + 5, "2016-03-04", hour, 5, false, 1);
                left_p["matched"] = Value::Bool(true);
                let mut right_p = test_play_json(base_id + 20, "2016-03-04", hour, 20, false, 1);
                right_p["matched"] = Value::Bool(true);
                right_p["omittedBefore"] = Value::from(14);
                let mut ses = test_session_json(vec![left_p, right_p], Some(4), Some(5));
                ses["sessionStartPlayId"] = Value::String(play_id_of(base_id + 1).to_string());
                ses["playCount"] = Value::from(25);
                ses["matchedCount"] = Value::from(2);
                sessions.push(ses);
            }
            let last_base = (session_count as u16) * 50;
            let last_hour = 8 + (session_count - 1) as u32;
            let last_sk = play_id_of(last_base + 1);
            let p_left = play_id_of(last_base + 5);
            let p_right = play_id_of(last_base + 20);
            let target_id = play_id_of(last_base + 16);
            // Context plays 6..=19 inside the last session's middle gap; #16 is nearer right.
            let mid_plays: Vec<Value> = (6..=19_u16)
                .map(|k| {
                    let mut p = test_play_json(
                        last_base + k,
                        "2016-03-04",
                        last_hour,
                        u32::from(k),
                        false,
                        1,
                    );
                    p["matched"] = Value::Bool(false);
                    p
                })
                .collect();
            let target_ms = day_ms("2016-03-04", last_hour as i8, 16);
            let mid_page = serde_json::json!({
                "sessionStartPlayId": last_sk.to_string(),
                "playCount": 25,
                "matchedCount": 2,
                "omittedBefore": 0,
                "plays": mid_plays,
                "libraryRevision": 1,
            });
            let replies = vec![
                reply("history.span:all-month", tall_span_json(1)),
                reply("history.artists", empty("artists")),
                reply("history.albums", empty("albums")),
                reply("history.songs", empty("songs")),
                reply("history.span:month", month_span_json(14, 1, "2016-03", 1)),
                reply(
                    "history.span:day:year",
                    span_json(
                        14,
                        1,
                        1,
                        serde_json::json!([{
                            "period": "2016-03-04",
                            "plays": 14,
                            "days": 1,
                            "layers": []
                        }]),
                    ),
                ),
                reply(
                    "history.sessions:around",
                    sessions_page_json(sessions, None, None, 1),
                ),
                reply("history.session", mid_page),
            ];

            let (net, asked) = gated_hub(replies, None);
            let link = cx.update(crate::link::unlinked);
            let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
            link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
            wait_for(cx, "initial", |cx| is_idle(&page, cx));

            let visit = HistoryVisit {
                what: HistoryWhat::Subject(Arc::new(artist.clone())),
                when: ymd(2016, 3, 4),
                sort: HistorySort::MostPlayed,
                expanded: ExpandedLists::default(),
                top: 0.,
                feed_anchor: Some(FeedAnchor {
                    key: FeedAnchorKey::Play(target_id),
                    session_key: Some(last_sk),
                    play_ms: Some(target_ms),
                    offset: 16.,
                }),
            };
            page.update(cx, |p, cx| p.restore(&visit, cx));
            wait_for(cx, "restored context play via middle gap seek", |cx| {
                is_idle(&page, cx)
            });

            let session_calls: Vec<Value> = asked
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| m == "history.session")
                .map(|(_, p)| p.clone())
                .collect();
            assert_eq!(
                session_calls.len(),
                1,
                "Back to context play across {session_count} scoped sessions must make exactly 1 \
                 history.session call, got {session_calls:?}"
            );
            assert_eq!(
                session_calls[0].get("beforePlayId").and_then(Value::as_str),
                Some(p_right.to_string().as_str()),
                "must seek from nearer side (BeforeRight) of the target session's middle gap"
            );
            assert_eq!(
                session_calls[0].get("untilPlayId").and_then(Value::as_str),
                Some(p_left.to_string().as_str()),
                "must bound middle-gap seek with untilPlayId"
            );
            let expected_top = page.read_with(cx, |p, _| {
                p.feed.offset_of(&FeedAnchorKey::Play(target_id)).unwrap() - 16.
            });
            let actual_top = page.read_with(cx, |p, cx| p.scroll.read(cx).top());
            assert!((actual_top - expected_top).abs() < 0.5);
        }
    }
}
