//! History: listening across time ("History tab and Lean back" in
//! docs/internals/desktop.md).
//!
//! [`HistoryPage`] holds what the page shows and reads: the level of time and the
//! music chosen, the spans, lists, neighbours and latest plays of the levels above
//! the day, and the Day scroll. It decides when each is read, read again after a
//! change, and tried again after a failure, and it keeps the reader's place through
//! all of it. The other modules draw the page, lay out the river and the Day
//! scroll, and hold the finder and the one way a request leaves for the hub.

mod feed;
mod finder;
pub(crate) mod flow;
mod hub;
mod latest;
mod river;
mod views;

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext, Bounds, Context, Entity, EventEmitter, FocusHandle, InteractiveElement,
    IntoElement, Keystroke, ParentElement, Pixels, Render, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, div, px,
};
use ritornel_contract::methods::{
    HistoryAlbums, HistoryArtists, HistoryNeighbors, HistorySessionCall, HistorySessionsCall,
    HistorySongs, HistorySpanCall,
};
use ritornel_contract::{
    DominantColor, Event, HeardAlbum, HeardArtist, HeardFilter, HeardListParams, HeardOrder,
    HeardSong, HistoryNeighborsParams, HistoryScope, HistorySessionPage, HistorySessionParams,
    HistorySessions, HistorySessionsParams, HistorySpan, HistorySpanParams, HistorySubject,
    ImageId, LibraryChange, NeighborDirection, NeighborSong, PlayId, SpanGranularity, SpanLayers,
    SpanSeries, SubjectSummary,
};
use ritornel_ui::{ScrollState, ScrollView};

use self::feed::{
    AROUND_PLAYS, ApplyOutcome, DayFeed, Displaced, Excerpt, FEED_PAGE_SESSIONS, FeedDir, FeedItem,
    FeedSession, FeedTarget, GapTarget, PREFETCH_MARGIN, PageCursor, RefreshQuery,
};
pub(crate) use self::feed::{FeedAnchor, FeedAnchorKey};
use self::finder::MusicFinder;
pub(crate) use self::flow::{CalendarDate, Month};
use self::flow::{CalendarStream, Feel, RiverPalette, Spring, year_active_dates};
use self::hub::{Hub, RpcFailure};
use self::river::{RiverCache, RiverHover, river, river_cache};
use self::views::{
    DayBucketFacts, DayFeedLayout, MonthStripCtx, NARROW_CHIPS, PINNED_STRIP_HEIGHT, TERMS_TWO_ROWS,
};
use crate::covers::ImageCache;
use crate::library_header::{COLLAPSE, Header, STRIP, TERMS, header_height};
use crate::link::{Link, LinkEvent};
use crate::net::Net;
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
/// Maximum cached `(what, when, lens)` view snapshots kept for instant Back/Forward restoration.
const MAX_CACHED_VIEWS: usize = 16;
/// Maximum `history.session` pages followed automatically when landing on a day
/// whose first play sits in an overnight session's trailing gap.
const MAX_SEEK_PAGES: usize = 6;
/// Sessions requested for the All-time Latest plays rail.
const LATEST_SESSIONS: u32 = 8;
/// Maximum subjects cached for the All-time Latest plays rail.
const MAX_LATEST_CACHE: usize = 24;
/// Maximum song subjects cached for All-time Played next / Played before lists.
const MAX_NEIGHBORS_CACHE: usize = 24;

/// Kind of music currently chosen on History.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WhatKind {
    All,
    Artist,
    Album,
    Song,
}

impl WhatKind {
    pub(super) fn heard_kinds(self) -> &'static [ListKind] {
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

    pub(super) fn from_neighbor_song(song: &NeighborSong) -> Self {
        let mut chosen = Self::new(
            song.subject.clone(),
            song.title.clone(),
            song.image_id,
            song.dominant_color,
        );
        chosen.artist = SubjectCrumb::artist_of(song.artist_subject.as_ref(), &song.artist_name);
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

/// Lens controlling how the History music lists are ordered or filtered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum HistoryLens {
    #[default]
    MostPlayed,
    MostDays,
    New,
    CameBack,
    OnlyThen,
    GoneQuiet,
}

impl HistoryLens {
    pub(super) fn heard_order(self) -> HeardOrder {
        match self {
            Self::MostDays => HeardOrder::Days,
            Self::MostPlayed | Self::New | Self::CameBack | Self::OnlyThen | Self::GoneQuiet => {
                HeardOrder::Plays
            }
        }
    }

    pub(super) fn filter(self) -> Option<HeardFilter> {
        match self {
            Self::MostPlayed | Self::MostDays => None,
            Self::New => Some(HeardFilter::New),
            Self::CameBack => Some(HeardFilter::CameBack),
            Self::OnlyThen => Some(HeardFilter::OnlyThen),
            Self::GoneQuiet => Some(HeardFilter::GoneQuiet),
        }
    }

    /// Whether this lens can be offered at `when` (and without time-of-week narrowing).
    pub(super) fn available_for(self, when: HistoryWhen, has_when_narrowing: bool) -> bool {
        match self {
            Self::MostPlayed | Self::MostDays => !matches!(when, HistoryWhen::Day(_)),
            Self::New | Self::OnlyThen => {
                matches!(when, HistoryWhen::Year(_) | HistoryWhen::Month(_, _))
            }
            Self::CameBack => {
                matches!(when, HistoryWhen::Year(_) | HistoryWhen::Month(_, _))
                    && !has_when_narrowing
            }
            Self::GoneQuiet => matches!(when, HistoryWhen::AllTime),
        }
    }

    /// Keeps this lens when it remains available at `when`, otherwise resets to `MostPlayed`.
    pub(crate) fn clamp_for(self, when: HistoryWhen) -> Self {
        if self.available_for(when, false) {
            self
        } else {
            Self::MostPlayed
        }
    }

    /// Lenses offered in the bar at `when`.
    pub(super) fn for_when(when: HistoryWhen, has_when_narrowing: bool) -> &'static [Self] {
        match when {
            HistoryWhen::AllTime => &[Self::MostPlayed, Self::MostDays, Self::GoneQuiet],
            HistoryWhen::Year(_) | HistoryWhen::Month(_, _) if has_when_narrowing => {
                &[Self::MostPlayed, Self::MostDays, Self::New, Self::OnlyThen]
            }
            HistoryWhen::Year(_) | HistoryWhen::Month(_, _) => &[
                Self::MostPlayed,
                Self::MostDays,
                Self::New,
                Self::CameBack,
                Self::OnlyThen,
            ],
            HistoryWhen::Day(_) => &[],
        }
    }

    pub(super) fn id(self) -> &'static str {
        match self {
            Self::MostPlayed => "history-lens-plays",
            Self::MostDays => "history-lens-days",
            Self::New => "history-lens-new",
            Self::CameBack => "history-lens-back",
            Self::OnlyThen => "history-lens-only",
            Self::GoneQuiet => "history-lens-quiet",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::MostPlayed => "Most played",
            Self::MostDays => "Most days",
            Self::New => "New",
            Self::CameBack => "Came back",
            Self::OnlyThen => "Only then",
            Self::GoneQuiet => "Gone quiet",
        }
    }

    pub(super) fn tooltip(self) -> Option<&'static str> {
        match self {
            Self::MostPlayed => None,
            Self::MostDays => Some("Played on the most separate days"),
            Self::New => Some("First played in this time"),
            Self::CameBack => Some("Played again here after a year or more away"),
            Self::OnlyThen => Some("At least three plays, all in this period"),
            Self::GoneQuiet => Some("Not played in five years or more"),
        }
    }
}

/// Which music or neighbour lists are expanded to up to 60 rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExpandedLists {
    pub artists: bool,
    pub albums: bool,
    pub songs: bool,
    pub played_next: bool,
    pub played_before: bool,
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

    pub(super) fn get_neighbor(self, dir: NeighborDirection) -> bool {
        match dir {
            NeighborDirection::Next => self.played_next,
            NeighborDirection::Previous => self.played_before,
        }
    }

    fn set_neighbor(&mut self, dir: NeighborDirection, value: bool) {
        match dir {
            NeighborDirection::Next => self.played_next = value,
            NeighborDirection::Previous => self.played_before = value,
        }
    }

    fn toggle_neighbor(&mut self, dir: NeighborDirection) -> bool {
        let slot = match dir {
            NeighborDirection::Next => &mut self.played_next,
            NeighborDirection::Previous => &mut self.played_before,
        };
        *slot = !*slot;
        *slot
    }

    fn limit_neighbor(self, dir: NeighborDirection) -> u32 {
        if self.get_neighbor(dir) {
            EXPANDED_LIMIT
        } else {
            COLLAPSED_LIMIT
        }
    }

    pub(super) fn get_section(self, section: SectionList) -> bool {
        match section {
            SectionList::Heard(kind) => self.get(kind),
            SectionList::Neighbor(dir) => self.get_neighbor(dir),
        }
    }
}

/// Which ranked heard-music list on History is being expanded or updated.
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

    fn method(self) -> &'static str {
        match self {
            Self::Artists => "history.artists",
            Self::Albums => "history.albums",
            Self::Songs => "history.songs",
        }
    }
}

/// Any expandable music or song-neighbour section rendered in the History body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SectionList {
    Heard(ListKind),
    Neighbor(NeighborDirection),
}

impl SectionList {
    pub(super) fn noun(self) -> &'static str {
        match self {
            Self::Heard(kind) => kind.noun(),
            Self::Neighbor(NeighborDirection::Next) => "played-next",
            Self::Neighbor(NeighborDirection::Previous) => "played-before",
        }
    }

    pub(super) fn error_label(self) -> &'static str {
        match self {
            Self::Heard(ListKind::Artists) => "artists",
            Self::Heard(ListKind::Albums) => "albums",
            Self::Heard(ListKind::Songs) => "songs",
            Self::Neighbor(NeighborDirection::Next) => "songs played next",
            Self::Neighbor(NeighborDirection::Previous) => "songs played before",
        }
    }
}

/// One navigable visit inside History, kept on Shell's Back/Forward stack.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HistoryVisit {
    pub what: HistoryWhat,
    pub when: HistoryWhen,
    pub lens: HistoryLens,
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

/// One slice of a ranked History music list.
#[derive(Clone)]
pub(super) struct ListSlice<T> {
    pub items: Vec<T>,
    pub total: u64,
    pub loaded_limit: u32,
}

impl<T> ListSlice<T> {
    fn of(items: Vec<T>, total: u64, loaded_limit: u32) -> Self {
        Self {
            items,
            total,
            loaded_limit,
        }
    }
}

/// Loaded all-music monthly span (`by: month`, `layers: artist_first_played_year`),
/// feeding both the river and All time's header facts and Years list.
struct AllMusicSpan {
    span: HistorySpan,
    generation: u64,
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

/// Failure state for one History heard-music list read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ListError {
    /// Transport, timeout, or server error: retryable.
    Failed,
    /// Server refused this filtered lens combination (`ErrorCode::Invalid`).
    NotAvailable,
}

/// Loaded totals, heard-music lists, and time buckets for one `(what, when, lens)`.
#[derive(Clone)]
pub(super) struct ViewSnapshot {
    pub what: HistoryWhat,
    pub when: HistoryWhen,
    pub lens: HistoryLens,
    pub span: Slot<HistorySpan, SpanError>,
    pub artists: Slot<ListSlice<HeardArtist>, ListError>,
    pub albums: Slot<ListSlice<HeardAlbum>, ListError>,
    pub songs: Slot<ListSlice<HeardSong>, ListError>,
}

impl ViewSnapshot {
    fn loading(what: HistoryWhat, when: HistoryWhen, lens: HistoryLens) -> Self {
        Self {
            what,
            when,
            lens,
            span: Slot::Loading,
            artists: Slot::Loading,
            albums: Slot::Loading,
            songs: Slot::Loading,
        }
    }

    pub(super) fn matches(&self, what: &HistoryWhat, when: HistoryWhen, lens: HistoryLens) -> bool {
        self.what == *what && self.when == when && self.lens == lens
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
                .heard_kinds()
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

    fn list_failed(&self, kind: ListKind) -> bool {
        let failed = |error: Option<&ListError>| matches!(error, Some(ListError::Failed));
        match kind {
            ListKind::Artists => failed(self.artists.failed()),
            ListKind::Albums => failed(self.albums.failed()),
            ListKind::Songs => failed(self.songs.failed()),
        }
    }

    fn list_meta(&self, kind: ListKind) -> Option<(u64, u32)> {
        match kind {
            ListKind::Artists => self.artists.ready().map(|s| (s.total, s.loaded_limit)),
            ListKind::Albums => self.albums.ready().map(|s| (s.total, s.loaded_limit)),
            ListKind::Songs => self.songs.ready().map(|s| (s.total, s.loaded_limit)),
        }
    }
}

/// Lens-independent Played next / Played before lists for one song subject at All time.
#[derive(Clone)]
pub(super) struct NeighborsSnapshot {
    pub subject: HistorySubject,
    pub next: Slot<ListSlice<NeighborSong>, ()>,
    pub before: Slot<ListSlice<NeighborSong>, ()>,
}

impl NeighborsSnapshot {
    fn loading(subject: HistorySubject) -> Self {
        Self {
            subject,
            next: Slot::Loading,
            before: Slot::Loading,
        }
    }

    pub(super) fn slot(&self, dir: NeighborDirection) -> &Slot<ListSlice<NeighborSong>, ()> {
        match dir {
            NeighborDirection::Next => &self.next,
            NeighborDirection::Previous => &self.before,
        }
    }

    fn slot_mut(&mut self, dir: NeighborDirection) -> &mut Slot<ListSlice<NeighborSong>, ()> {
        match dir {
            NeighborDirection::Next => &mut self.next,
            NeighborDirection::Previous => &mut self.before,
        }
    }

    fn is_complete(&self) -> bool {
        self.next.is_ready() && self.before.is_ready()
    }

    fn meta(&self, dir: NeighborDirection) -> Option<(u64, u32)> {
        self.slot(dir).ready().map(|s| (s.total, s.loaded_limit))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadKind {
    Refresh(u32),
    Expand,
}

struct TaskSlots<const N: usize> {
    slots: [Option<(Task<()>, ReadKind)>; N],
}

impl<const N: usize> Default for TaskSlots<N> {
    fn default() -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
        }
    }
}

trait SlotKey {
    fn slot_index(self) -> usize;
}

impl SlotKey for ListKind {
    fn slot_index(self) -> usize {
        match self {
            Self::Artists => 0,
            Self::Albums => 1,
            Self::Songs => 2,
        }
    }
}

impl SlotKey for NeighborDirection {
    fn slot_index(self) -> usize {
        match self {
            Self::Next => 0,
            Self::Previous => 1,
        }
    }
}

impl<const N: usize> TaskSlots<N> {
    fn slot(&self, key: impl SlotKey) -> Option<&(Task<()>, ReadKind)> {
        self.slots.get(key.slot_index()).and_then(Option::as_ref)
    }

    fn set(&mut self, key: impl SlotKey, value: Option<(Task<()>, ReadKind)>) {
        if let Some(slot) = self.slots.get_mut(key.slot_index()) {
            *slot = value;
        }
    }

    fn cancel_expand(&mut self, key: impl SlotKey) {
        if let Some(slot) = self.slots.get_mut(key.slot_index())
            && slot.as_ref().is_some_and(|(_, k)| *k == ReadKind::Expand)
        {
            *slot = None;
        }
    }

    fn is_refresh(&self, key: impl SlotKey) -> bool {
        self.slot(key)
            .is_some_and(|(_, k)| matches!(k, ReadKind::Refresh(_)))
    }

    fn clear(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
    }

    fn any_running(&self) -> bool {
        self.slots.iter().any(Option::is_some)
    }
}

fn expand_toggle_read(
    is_refresh: bool,
    loaded_limit: Option<u32>,
    any_running: bool,
) -> Option<ReadKind> {
    if is_refresh {
        Some(ReadKind::Refresh(EXPANDED_LIMIT))
    } else if let Some(limit) = loaded_limit {
        (limit < EXPANDED_LIMIT).then_some(ReadKind::Expand)
    } else if any_running {
        Some(ReadKind::Refresh(EXPANDED_LIMIT))
    } else {
        None
    }
}

fn missing_expand_read(in_flight: Option<ReadKind>, loaded_limit: Option<u32>) -> Option<ReadKind> {
    match in_flight {
        Some(ReadKind::Refresh(limit)) if limit < EXPANDED_LIMIT => {
            Some(ReadKind::Refresh(EXPANDED_LIMIT))
        }
        None if loaded_limit.is_some_and(|limit| limit < EXPANDED_LIMIT) => Some(ReadKind::Expand),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProblemSource {
    AllSpan,
    SubjectSpan,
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
    lens: HistoryLens,
}

enum ListResult {
    Artists(ListSlice<HeardArtist>),
    Albums(ListSlice<HeardAlbum>),
    Songs(ListSlice<HeardSong>),
}

/// Loading, cancellation, and error state for one keyed async read (all-music span,
/// subject lifetime span, parent-year daily span, or a day-feed edge cursor).
pub(super) struct RiverFeed<K = ()> {
    epoch: u64,
    reading: Option<(K, Task<()>)>,
    /// Whether a change was announced while this was being read, so that it is to
    /// be read once more.
    outdated: bool,
    problem: Option<(K, Problem)>,
}

impl<K> Default for RiverFeed<K> {
    fn default() -> Self {
        Self {
            epoch: 0,
            reading: None,
            outdated: false,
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
        self.outdated = false;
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
        self.outdated = false;
        (self.epoch, notified)
    }

    pub(super) fn start(&mut self, key: K, task: Task<()>) {
        self.reading = Some((key, task));
    }

    pub(super) fn finish(&mut self, epoch: u64) -> bool {
        self.epoch == epoch && self.reading.take().is_some()
    }

    /// Marks what is being read as from before a change. Returns whether anything
    /// is: if not, it can be read again at once.
    fn outdate(&mut self) -> bool {
        self.outdated = self.is_reading();
        self.outdated
    }

    /// Whether what was just read is from before a change.
    fn is_due(&self) -> bool {
        self.outdated && !self.is_reading()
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
    older: Option<PageCursor>,
    newer: Option<PageCursor>,
    anchor_ms: Option<i64>,
) -> Option<(PageCursor, bool)> {
    match (older, newer) {
        (Some(o), Some(n)) => {
            let pick_older = match (anchor_ms, o.wire().played_at_ms, n.wire().played_at_ms) {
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
    warm: Option<Task<()>>,
    /// All-music timeline kept even while viewing a subject so `all_year_bounds()`
    /// anchors the subject's river to the full listening history.
    all_span: Option<AllMusicSpan>,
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
    neighbors: Option<Arc<NeighborsSnapshot>>,
    neighbors_cache: Vec<Arc<NeighborsSnapshot>>,
    neighbors_epoch: u64,
    neighbors_tasks: TaskSlots<2>,
    expand_failed: ExpandedLists,
    unheld: bool,
    /// Newest library revision announced this session. Every newer one reloads
    /// the page: what one read returned says nothing about the rest of it.
    announced: u64,
    /// Whether a change has been announced that the lists or the Day scroll have not
    /// begun to be read again for, because they were still being read. Set until
    /// they are, so changes that come faster than the hub answers never keep the
    /// page from showing anything.
    reload_due: bool,
    reload_gen: u64,
    span_epoch: u64,
    view_epoch: u64,
    freshness: crate::stage::Freshness,
    reading_span: Option<((HistoryWhat, HistoryWhen), Task<()>)>,
    reading_lists: TaskSlots<3>,
    quiet: Option<Task<()>>,
    pub(super) what: HistoryWhat,
    pub(super) when: HistoryWhen,
    pub(super) lens: HistoryLens,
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
    _subs: [Subscription; 3],
}

/// Whether a library change can show in listening history: its plays, what the
/// music in it is called, or its covers.
fn concerns_history(changes: &[LibraryChange]) -> bool {
    changes.iter().any(|change| {
        matches!(
            change,
            LibraryChange::Membership
                | LibraryChange::Metadata
                | LibraryChange::Stats
                | LibraryChange::Artwork
        )
    })
}

struct SeekStep {
    target: FeedTarget,
    session_key: PlayId,
    sent_anchor: Option<PlayId>,
    step: usize,
}

/// One answer of a refresh: its sessions, and the cursors on either side.
type RefreshPage = (Vec<FeedSession>, Option<PageCursor>, Option<PageCursor>);

#[derive(Clone, Debug)]
struct RefreshState {
    query: RefreshQuery,
    walk_older: Option<PageCursor>,
    walk_newer: Option<PageCursor>,
    steps: usize,
    retried: bool,
    /// The last answer, not shown while the play it would take off the page is
    /// looked up.
    held: Option<RefreshPage>,
    /// The last play looked up, and what the hub said of it.
    found: Option<(PlayId, Found)>,
    /// The play whose session the last answer was asked for, once every loaded
    /// page has been refreshed.
    closing: Option<PlayId>,
}

/// A play looked up by its ID, first what comes before it and then the play
/// itself with what follows.
struct Find {
    play: PlayId,
    before: Option<HistorySessionPage>,
    then: Finding,
}

/// What looking a play up told.
#[derive(Clone, Debug)]
enum Found {
    Amid(Excerpt),
    /// Its session changed while it was being read.
    Changed,
    Gone,
}

/// What a play is looked up for.
enum Finding {
    Landing(FeedTarget),
    Refresh(Box<RefreshState>),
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
                    page.invalidate_neighbors_reads();
                    page.quiet = None;
                    page.finder.on_away();
                    page.thumbs.drain(None, cx);
                    page.set_span_retrying(false);
                    cx.notify();
                }
                LinkEvent::Server(Event::Library(event))
                    if event.library_revision > page.announced =>
                {
                    page.announced = event.library_revision;
                    if crate::covers::have_changed(event) {
                        page.thumbs.retry_missing();
                    }
                    if concerns_history(&event.changed) && page.freshness.heard(true).is_some() {
                        page.quiet = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(SETTLE).await;
                            this.update(cx, |page, cx| {
                                page.quiet = None;
                                if page.freshness.heard(true).is_some() {
                                    page.reload_due = true;
                                    page.reload_if_due(cx);
                                }
                            })
                            .ok();
                        }));
                    }
                }
                _ => {}
            },
        );
        let scroll = cx.new(|_| ScrollState::new());
        // The reader can leave a reload's reads behind by going almost anywhere.
        let changed = cx.observe_self(Self::reload_if_due);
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
                page.feed.reader_at(scroll.read(cx).top());
                page.follow_feed_scroll(cx);
            }
            cx.notify();
        });
        let mut freshness = crate::stage::Freshness::default();
        freshness.shown(false);
        let _ = freshness.heard(false);
        let net = link.read(cx).net();
        let mut page = Self {
            net,
            warm: None,
            all_span: None,
            all_river: RiverFeed::default(),
            subject_spans: Vec::new(),
            subject_calendar: None,
            subject_river: RiverFeed::default(),
            year_spans: Vec::new(),
            year_river: RiverFeed::default(),
            view: None,
            cache: Vec::new(),
            neighbors: None,
            neighbors_cache: Vec::new(),
            neighbors_epoch: 0,
            neighbors_tasks: TaskSlots::default(),
            expand_failed: ExpandedLists::default(),
            unheld: false,
            announced: 0,
            reload_due: false,
            reload_gen: 0,
            span_epoch: 0,
            view_epoch: 0,
            freshness,
            reading_span: None,
            reading_lists: TaskSlots::default(),
            quiet: None,
            what: HistoryWhat::All,
            when: HistoryWhen::AllTime,
            lens: HistoryLens::MostPlayed,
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
            _subs: [followed, changed, scrolled],
        };
        if page.hub().is_some() {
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

    /// The hub to read from, if one is connected and answers History's reads.
    fn hub(&self) -> Option<Hub> {
        Hub::of(self.net.as_ref()?)
    }

    fn hub_too_old(&self) -> bool {
        self.net.is_some() && self.hub().is_none()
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
        self.announced = 0;
        self.reload_due = false;
        self.cache.clear();
        self.neighbors_cache.clear();
        if restated {
            self.thumbs.reset_retries();
        } else {
            self.subject_spans.clear();
            self.year_spans.clear();
            self.latest_cache.clear();
            self.thumbs.reset_session();
        }
        self.all_river.cancel();
        self.subject_river.cancel();
        self.year_river.cancel();
        self.latest_reads.cancel();
        self.quiet = None;
        self.warm = None;
        self.invalidate_view_reads();
        self.invalidate_neighbors_reads();
        self.finder.retry_open(self.hub(), cx);
        if self.freshness.heard(false).is_some() {
            self.load_all(cx);
        } else {
            self.schedule_warm(cx);
        }
    }

    fn can_warm(&self) -> bool {
        !self.freshness.is_shown()
            && self.hub().is_some()
            && !self.unheld
            && self.what == HistoryWhat::All
            && self.when == HistoryWhen::AllTime
            && self.all_span.is_none()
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

    /// Drops what an older hub cannot answer for.
    fn update_support(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old() {
            self.finder.withdraw(cx);
            self.all_span = None;
            self.all_river.reset();
            self.year_river.reset();
            self.latest_reads.reset();
            self.neighbors = None;
            self.invalidate_neighbors_reads();
            self.feed.reset();
            self.pending_feed_anchor = None;
            if self.when != HistoryWhen::AllTime || self.what != HistoryWhat::All {
                self.what = HistoryWhat::All;
                self.when = HistoryWhen::AllTime;
                self.lens = self.lens.clamp_for(self.when);
                self.widen_on_empty = false;
                self.subject_calendar = None;
                self.subject_river.reset();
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
                self.load_all(cx);
            } else if self.reload_due {
                self.reload_if_due(cx);
            } else {
                self.retry_failed(cx);
            }
        }
    }

    /// Tries again, once, every read that failed and that would show if it came:
    /// spans, lists, and at Day the scroll with its two ends and the gaps opened in
    /// it. A list that could not be shown whole is collapsed again, with nothing
    /// missing from it, and waits for its button.
    fn retry_failed(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old() {
            return;
        }
        if self.all_river.has_problem() && !self.all_river.is_reading() {
            self.load_all_span(cx);
        }
        if let Some(sub) = self.what.subject().cloned()
            && self.subject_river.problem_for(&sub).is_some()
            && !self.subject_river.is_reading_key(&sub)
        {
            self.load_subject_span(sub, cx);
        }
        if let Some(key) = self.current_year_key()
            && self.year_river.problem_for(&key).is_some()
            && !self.year_river.is_reading_key(&key)
        {
            self.load_year_span(key, cx);
        }
        if matches!(self.when, HistoryWhen::Month(_, _))
            && self.span_problem().is_some()
            && self.reading_span.is_none()
        {
            self.retry_span(cx);
        }
        for &kind in self.what.kind().heard_kinds() {
            let failed = self
                .view
                .as_ref()
                .is_some_and(|view| view.list_failed(kind));
            if failed && self.reading_lists.slot(kind).is_none() {
                self.retry_list(kind, cx);
            }
        }
        for dir in [NeighborDirection::Next, NeighborDirection::Previous] {
            let shown = self.neighbors_for_current();
            let failed = shown.is_some_and(|shown| shown.slot(dir).is_failed());
            if failed && self.neighbors_tasks.slot(dir).is_none() {
                self.retry_neighbor(dir, cx);
            }
        }
        if self.when == HistoryWhen::AllTime
            && self.latest_reads.problem_for(&self.what).is_some()
            && !self.latest_reads.is_reading_key(&self.what)
        {
            self.load_latest(self.what.clone(), cx);
        }
        self.retry_failed_day(cx);
    }

    fn retry_failed_day(&mut self, cx: &mut Context<Self>) {
        let HistoryWhen::Day(date) = self.when else {
            return;
        };
        if self.feed.initial.is_reading() {
            return;
        }
        if self.feed.initial.has_problem() {
            self.retry_feed_initial(cx);
            return;
        }
        if !self.feed.settled || self.feed.is_empty() {
            let anchor = self.pending_feed_anchor.clone();
            let mark = self.feed.marked_play;
            let target = self
                .feed
                .target
                .clone()
                .filter(|_| !self.feed.settled && self.feed.what == self.what)
                .unwrap_or_else(|| target_from_anchor(anchor.as_ref(), date));
            self.start_feed(target, anchor, mark, cx);
            return;
        }
        let top = self.scroll.read(cx).top();
        let anchor = self.feed.capture_anchor(top);
        let failed = self.feed.forget_failures();
        if failed {
            self.rebuild_feed_layout();
        }
        let top = self.preserve_feed_anchor(anchor, top, cx);
        self.retry_refresh(cx);
        // A refresh reads both when it is complete.
        if failed && !self.feed.refresh_read.is_reading() {
            self.maybe_prefetch_feed(top, self.last_viewport, cx);
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.hub_too_old()
            || self.view.is_some()
            || self.all_span.is_some()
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

    fn reading_view_parts(&self) -> bool {
        self.reading_current_span() || self.reading_lists.any_running()
    }

    fn reading_any_view(&self) -> bool {
        self.reading_view_parts() || self.neighbors_tasks.any_running()
    }

    fn span_problem(&self) -> Option<&Problem> {
        self.view
            .as_deref()
            .filter(|v| v.matches(&self.what, self.when, self.lens))
            .and_then(|v| v.span.failed())
            .and_then(SpanError::problem)
    }

    fn set_span_retrying(&mut self, retrying: bool) {
        if let Some(current) = self.view.as_ref()
            && current.matches(&self.what, self.when, self.lens)
            && let Slot::Failed(SpanError::Problem(problem)) = &current.span
        {
            let mut next = (**current).clone();
            let mut updated = problem.clone();
            updated.retrying = retrying;
            next.span = Slot::Failed(SpanError::Problem(updated));
            self.view = Some(Arc::new(next));
        }
    }

    pub(super) fn has_river_problem(&self) -> bool {
        self.river_problem().is_some()
    }

    fn river_problem(&self) -> Option<(&Problem, ProblemSource)> {
        match &self.what {
            HistoryWhat::All => self
                .all_river
                .problem_for(&())
                .map(|p| (p, ProblemSource::AllSpan)),
            HistoryWhat::Subject(chosen) => self
                .subject_river
                .problem_for(&chosen.subject)
                .map(|p| (p, ProblemSource::SubjectSpan)),
        }
    }

    fn active_problem(&self) -> Option<(&Problem, ProblemSource)> {
        if let Some(found) = self.river_problem() {
            Some(found)
        } else if let Some(p) = self.span_problem() {
            Some((p, ProblemSource::Span))
        } else {
            None
        }
    }

    pub(super) fn retry_problem(&mut self, source: ProblemSource, cx: &mut Context<Self>) {
        match source {
            ProblemSource::AllSpan => {
                self.load_all_span(cx);
                if !self.hub_too_old()
                    && self.when != HistoryWhen::AllTime
                    && self.span_problem().is_some()
                {
                    self.retry_span(cx);
                }
                if !self.hub_too_old()
                    && matches!(self.when, HistoryWhen::Month(_, _) | HistoryWhen::Day(_))
                    && self.year_span_problem().is_some()
                {
                    self.retry_year_span(cx);
                }
                if !self.hub_too_old()
                    && self.when == HistoryWhen::AllTime
                    && self.latest_problem().is_some()
                {
                    self.retry_latest(cx);
                }
            }
            ProblemSource::SubjectSpan => {
                if !self.hub_too_old() {
                    if let Some(sub) = self.what.subject().cloned() {
                        self.load_subject_span(sub, cx);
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
                if !self.hub_too_old() {
                    self.retry_span(cx);
                }
            }
        }
    }

    pub(super) fn retry_span(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old() {
            return;
        }
        if self.when == HistoryWhen::AllTime
            && let Some(sub) = self.what.subject().cloned()
        {
            self.load_subject_span(sub, cx);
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
            self.load_all_span(cx);
        } else {
            self.load_month_span(cx);
            self.sync_year_span(cx);
        }
        cx.notify();
    }

    pub(super) fn retry_year_span(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old() {
            return;
        }
        if let Some(key) = self.current_year_key() {
            self.load_year_span(key, cx);
            cx.notify();
        }
    }

    /// Snapshots the current History visit state (including live scroll position).
    pub(crate) fn visit(&self, cx: &gpui::App) -> HistoryVisit {
        let feed_anchor = if let HistoryWhen::Day(date) = self.when {
            let top = self.scroll.read(cx).top();
            self.pending_feed_anchor
                .clone()
                .or_else(|| self.feed.empty_day_anchor(date, top))
                .or_else(|| self.feed.reading_anchor(top))
        } else {
            None
        };
        HistoryVisit {
            what: self.what.clone(),
            when: self.when,
            lens: self.lens,
            expanded: self.expanded,
            top: self
                .pending_scroll
                .map_or_else(|| self.scroll.read(cx).top(), PendingScroll::target),
            feed_anchor,
        }
    }

    /// Clears loaded data when switching to a different library or hub.
    pub(crate) fn reset(&mut self, cx: &mut Context<Self>) {
        self.warm = None;
        self.all_span = None;
        self.all_river.reset();
        self.subject_spans.clear();
        self.subject_calendar = None;
        self.subject_river.reset();
        self.year_spans.clear();
        self.year_river.reset();
        self.view = None;
        self.cache.clear();
        self.neighbors = None;
        self.neighbors_cache.clear();
        self.expand_failed = ExpandedLists::default();
        self.unheld = false;
        self.announced = 0;
        self.reload_due = false;
        self.invalidate_view_reads();
        self.invalidate_neighbors_reads();
        self.quiet = None;
        self.what = HistoryWhat::All;
        self.when = HistoryWhen::AllTime;
        self.lens = HistoryLens::MostPlayed;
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
        let dropped = self.hub_too_old()
            && (visit.when != HistoryWhen::AllTime || visit.what != HistoryWhat::All);
        self.what = if self.hub_too_old() {
            HistoryWhat::All
        } else {
            visit.what.clone()
        };
        self.when = if self.hub_too_old() {
            HistoryWhen::AllTime
        } else {
            visit.when
        };
        self.lens = visit.lens.clamp_for(self.when);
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
                    self.land_feed_at(target_top, cx);
                    self.maybe_prefetch_feed(target_top, self.last_viewport, cx);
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
        if self.hub_too_old() {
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
        if self.hub_too_old() {
            return;
        }
        let prev = self.visit(cx);
        self.when = HistoryWhen::Day(date);
        self.lens = self.lens.clamp_for(self.when);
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
                self.find_cached(&self.what, self.when, self.lens)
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
        self.finder.ask(self.hub(), text, asked, cx);
        cx.notify();
    }

    pub(super) fn finder_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(chosen) = self.finder.enter(self.hub(), window, cx) {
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
        if self.hub_too_old() && next_when != HistoryWhen::AllTime {
            return;
        }
        if self.when == next_when {
            cx.notify();
            return;
        }
        let prev = self.visit(cx);
        let was_day = matches!(self.when, HistoryWhen::Day(_));
        self.when = next_when;
        self.lens = self.lens.clamp_for(self.when);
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
                // Edge reads belong to the position just left, and so does any
                // empty-day placeholder. A refresh under way goes on: it applies a
                // change already announced, around wherever the reader is by then.
                let mut layout_dirty =
                    self.feed.older_read.is_reading() || self.feed.newer_read.is_reading();
                self.feed.older_read.cancel();
                self.feed.newer_read.cancel();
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
                    self.land_feed_at(target_top, cx);
                    self.retry_refresh(cx);
                    self.maybe_prefetch_feed(target_top, self.last_viewport, cx);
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
        lens: HistoryLens,
    ) -> Option<u64> {
        self.find_cached(what, when, lens)
            .and_then(|v| v.span_ready().map(|s| s.plays))
            .or_else(|| match when {
                HistoryWhen::Year(year) => self.find_fresh_year_span(what, year).map(|s| s.plays),
                HistoryWhen::AllTime | HistoryWhen::Month(_, _) | HistoryWhen::Day(_) => None,
            })
    }

    /// Widens `self.when` one step at a time while cached spans confirm zero plays.
    fn widen_cached(&mut self) {
        while self.widen_on_empty {
            let Some(plays) = self.cached_span_plays(&self.what, self.when, self.lens) else {
                break;
            };
            if plays == 0
                && let Some(wider) = self.when.wider()
            {
                self.when = wider;
                self.lens = self.lens.clamp_for(self.when);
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

    pub(super) fn set_lens(&mut self, lens: HistoryLens, cx: &mut Context<Self>) {
        if !lens.available_for(self.when, false) || self.lens == lens {
            return;
        }
        self.lens = lens;
        self.pending_scroll = None;
        cx.emit(HistoryEvent::Sync(self.visit(cx)));
        self.sync_view(cx);
        cx.notify();
    }

    pub(super) fn toggle_expand_section(&mut self, section: SectionList, cx: &mut Context<Self>) {
        match section {
            SectionList::Heard(kind) => self.toggle_expand(kind, cx),
            SectionList::Neighbor(dir) => self.toggle_expand_neighbor(dir, cx),
        }
    }

    pub(super) fn retry_section(&mut self, section: SectionList, cx: &mut Context<Self>) {
        match section {
            SectionList::Heard(kind) => self.retry_list(kind, cx),
            SectionList::Neighbor(dir) => self.retry_neighbor(dir, cx),
        }
    }

    pub(super) fn toggle_expand(&mut self, kind: ListKind, cx: &mut Context<Self>) {
        let now_expanded = self.expanded.toggle(kind);
        self.expand_failed.set(kind, false);
        cx.emit(HistoryEvent::Sync(self.visit(cx)));
        if !now_expanded {
            self.reading_lists.cancel_expand(kind);
        } else if !self.hub_too_old() {
            let loaded_limit = self
                .view
                .as_ref()
                .filter(|v| v.matches(&self.what, self.when, self.lens))
                .and_then(|v| v.list_meta(kind))
                .map(|(_, limit)| limit);
            if let Some(read) = expand_toggle_read(
                self.reading_lists.is_refresh(kind),
                loaded_limit,
                self.reading_view_parts(),
            ) {
                self.load_heard_list(kind, EXPANDED_LIMIT, read, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn retry_list(&mut self, kind: ListKind, cx: &mut Context<Self>) {
        if self.hub_too_old() {
            return;
        }
        if let Some(current) = self.view.as_ref()
            && current.matches(&self.what, self.when, self.lens)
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
        self.load_heard_list(kind, limit, ReadKind::Refresh(limit), cx);
        cx.notify();
    }

    pub(super) fn toggle_expand_neighbor(
        &mut self,
        dir: NeighborDirection,
        cx: &mut Context<Self>,
    ) {
        let now_expanded = self.expanded.toggle_neighbor(dir);
        self.expand_failed.set_neighbor(dir, false);
        cx.emit(HistoryEvent::Sync(self.visit(cx)));
        if !now_expanded {
            self.neighbors_tasks.cancel_expand(dir);
        } else if !self.hub_too_old()
            && let Some(subject) = self.current_neighbor_song()
        {
            let loaded_limit = self
                .neighbors
                .as_ref()
                .filter(|n| n.subject == subject)
                .and_then(|n| n.meta(dir))
                .map(|(_, limit)| limit);
            if let Some(read) = expand_toggle_read(
                self.neighbors_tasks.is_refresh(dir),
                loaded_limit,
                self.neighbors_tasks.any_running(),
            ) {
                self.load_neighbors(subject, dir, EXPANDED_LIMIT, read, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn retry_neighbor(&mut self, dir: NeighborDirection, cx: &mut Context<Self>) {
        if self.hub_too_old() {
            return;
        }
        let Some(subject) = self.current_neighbor_song() else {
            return;
        };
        if let Some(current) = self.neighbors.as_ref()
            && current.subject == subject
        {
            let mut next = (**current).clone();
            *next.slot_mut(dir) = Slot::Loading;
            self.neighbors = Some(Arc::new(next));
        }
        let limit = self.expanded.limit_neighbor(dir);
        self.load_neighbors(subject, dir, limit, ReadKind::Refresh(limit), cx);
        cx.notify();
    }

    pub(super) fn expand_failed(&self, kind: ListKind) -> bool {
        self.expand_failed.get(kind)
    }

    pub(super) fn neighbor_expand_failed(&self, dir: NeighborDirection) -> bool {
        self.expand_failed.get_neighbor(dir)
    }

    pub(super) fn known_list_total(&self, kind: ListKind) -> Option<u64> {
        let filtered = self.lens.filter().is_some();
        self.view
            .iter()
            .chain(self.cache.iter().rev())
            .filter(|v| {
                v.what == self.what && v.when == self.when && (!filtered || v.lens == self.lens)
            })
            .find_map(|v| v.list_meta(kind).map(|(total, _)| total))
    }

    pub(super) fn known_section_total(&self, section: SectionList) -> Option<u64> {
        match section {
            SectionList::Heard(kind) => self.known_list_total(kind),
            SectionList::Neighbor(dir) => {
                let subject = self.current_neighbor_song()?;
                self.neighbors
                    .iter()
                    .chain(self.neighbors_cache.iter().rev())
                    .filter(|n| n.subject == subject)
                    .find_map(|n| n.meta(dir).map(|(total, _)| total))
            }
        }
    }

    pub(super) fn unfiltered_list_total(&self, kind: ListKind) -> Option<u64> {
        self.lens.filter()?;
        self.cache
            .iter()
            .rev()
            .filter(|v| v.what == self.what && v.when == self.when && v.lens.filter().is_none())
            .find_map(|v| v.list_meta(kind).map(|(total, _)| total))
    }

    fn invalidate_span_read(&mut self) {
        self.span_epoch = self.span_epoch.wrapping_add(1);
        self.reading_span = None;
    }

    fn invalidate_list_reads(&mut self) {
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.reading_lists.clear();
        self.expand_failed.artists = false;
        self.expand_failed.albums = false;
        self.expand_failed.songs = false;
    }

    fn invalidate_neighbors_reads(&mut self) {
        self.neighbors_epoch = self.neighbors_epoch.wrapping_add(1);
        self.neighbors_tasks.clear();
        self.expand_failed.played_next = false;
        self.expand_failed.played_before = false;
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
        for &kind in self.what.kind().heard_kinds() {
            if !self.expanded.get(kind) {
                continue;
            }
            let in_flight = self.reading_lists.slot(kind).map(|(_, k)| *k);
            let loaded_limit = view.list_meta(kind).map(|(_, limit)| limit);
            if let Some(read) = missing_expand_read(in_flight, loaded_limit) {
                self.load_heard_list(kind, EXPANDED_LIMIT, read, cx);
                started = true;
            }
        }
        started
    }

    /// Reconciles all active reads (subject river, year span, neighbours, view,
    /// latest rail) with the current state.
    fn resync(&mut self, cx: &mut Context<Self>) {
        self.sync_subject_span(cx);
        self.sync_year_span(cx);
        self.sync_neighbors(cx);
        self.sync_view(cx);
        self.sync_latest(false, cx);
    }

    /// Reconciles the view with the current `(what, when, lens, expanded)`.
    /// Keeps in-flight reads that already target this view; otherwise
    /// invalidates stale view reads before applying a cache hit or loading.
    fn sync_view(&mut self, cx: &mut Context<Self>) {
        self.sync_view_with(false, cx);
    }

    fn sync_view_with(&mut self, refresh_span: bool, cx: &mut Context<Self>) {
        if self.hub_too_old() {
            self.invalidate_view_reads();
            self.view = None;
            self.pending_scroll = None;
            return;
        }
        if matches!(self.when, HistoryWhen::Day(_)) {
            // The level left may be half read, and changes heard here pass it by.
            // Going back finds it in the cache if it is still whole and current.
            self.invalidate_view_reads();
            self.view = None;
            return;
        }
        if !refresh_span
            && !self.freshness.is_stale()
            && self.reading_view_parts()
            && let Some(view) = self
                .view
                .as_ref()
                .filter(|v| v.matches(&self.what, self.when, self.lens))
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
        if !refresh_span && let Some(cached) = self.find_cached(&self.what, self.when, self.lens) {
            self.invalidate_span_read();
            let expanding = self.start_missing_expansions(&cached, cx);
            self.view = Some(cached);
            if !expanding && !self.reading_any_view() {
                self.promote_pending_scroll(cx);
            }
        } else if !self.unheld && !self.freshness.is_stale() {
            self.load_view(refresh_span, cx);
        }
    }

    fn all_calendar(&self) -> Option<&Arc<CalendarStream>> {
        self.all_span.as_ref()?.calendar.as_ref()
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

    /// The generation of an answer to `read`: the one before, if a change came
    /// while it was out.
    fn generation_of<K>(&self, read: &RiverFeed<K>) -> u64 {
        self.reload_gen.wrapping_sub(u64::from(read.outdated))
    }

    fn find_subject_span(&self, subject: &HistorySubject) -> Option<Arc<HistorySpan>> {
        find_cached_span(&self.subject_spans, subject)
    }

    fn find_fresh_subject_span(&self, subject: &HistorySubject) -> Option<Arc<HistorySpan>> {
        find_fresh_cached_span(&self.subject_spans, subject, self.reload_gen)
    }

    fn store_subject_span(&mut self, subject: HistorySubject, span: Arc<HistorySpan>) {
        let generation = self.generation_of(&self.subject_river);
        store_cached_span(
            &mut self.subject_spans,
            subject,
            span,
            generation,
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
    fn sync_subject_span(&mut self, cx: &mut Context<Self>) {
        let Some(subject) = self.what.subject().cloned() else {
            self.subject_river.reset();
            return;
        };
        if self.hub_too_old() || self.unheld || self.freshness.is_stale() {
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
        self.load_subject_span(subject, cx);
    }

    fn load_subject_span(&mut self, subject: HistorySubject, cx: &mut Context<Self>) {
        let Some(hub) = self.hub() else { return };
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
        let sub_key = subject.clone();
        let task = hub.ask::<HistorySpanCall>(params, cx, move |page, answer, cx| {
            page.finish_subject_span(epoch, subject, answer, cx);
        });
        self.subject_river.start(sub_key, task);
    }

    fn finish_subject_span(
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
            Err(RpcFailure::Invalid(detail) | RpcFailure::Other(detail)) => {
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
        let generation = self.generation_of(&self.year_river);
        store_cached_span(
            &mut self.year_spans,
            key,
            span,
            generation,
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
        if self.hub_too_old() || self.unheld || self.freshness.is_stale() {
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
        let Some(hub) = self.hub() else { return };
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
        let read_key = key.clone();
        let task = hub.ask::<HistorySpanCall>(params, cx, move |page, answer, cx| {
            page.finish_year_span(epoch, key, answer, cx);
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
                            self.lens = self.lens.clamp_for(self.when);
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
                    // Refresh day heading counts in place. The loading row of an edge
                    // read cancelled since the last layout may go with this one.
                    let old_top = self.scroll.read(cx).top();
                    let anchor = self.feed.capture_anchor(old_top);
                    self.rebuild_feed_layout();
                    self.preserve_feed_anchor(anchor, old_top, cx);
                }
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::NotFound) => {
                if self.current_year_key().as_ref() == Some(&key) {
                    let dead = self.what.clone();
                    self.handle_subject_not_found(&dead);
                }
            }
            Err(RpcFailure::Invalid(detail) | RpcFailure::Other(detail)) => {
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
        lens: HistoryLens,
    ) -> Option<Arc<ViewSnapshot>> {
        self.cache
            .iter()
            .find(|v| v.matches(what, when, lens))
            .cloned()
    }

    /// Whether the river's span that the view on screen shows is from after the last
    /// change. A month's own span is read with its lists.
    fn river_span_is_current(&self) -> bool {
        match (self.when, self.what.subject()) {
            (HistoryWhen::AllTime, None) => {
                let all = self.all_span.as_ref();
                all.is_some_and(|all| all.generation == self.reload_gen)
            }
            (HistoryWhen::AllTime, Some(subject)) => {
                self.find_fresh_subject_span(subject).is_some()
            }
            (HistoryWhen::Year(year), _) => self.find_fresh_year_span(&self.what, year).is_some(),
            (HistoryWhen::Month(_, _) | HistoryWhen::Day(_), _) => true,
        }
    }

    /// Keeps the view on screen for going back to it, if all it shows is in and
    /// current. The lists are, once none is being read: they are all read again
    /// together, and that forgets every view kept.
    fn store_cached(&mut self, snapshot: Arc<ViewSnapshot>) {
        if self.reading_view_parts() || !self.river_span_is_current() || !snapshot.is_complete() {
            return;
        }
        self.cache
            .retain(|v| !v.matches(&snapshot.what, snapshot.when, snapshot.lens));
        self.cache.push(snapshot);
        if self.cache.len() > MAX_CACHED_VIEWS {
            self.cache.remove(0);
        }
    }

    /// Whether a reload has to wait: for the lists of the level on screen or for the
    /// Day scroll. The spans and the latest plays each wait for themselves alone.
    fn is_reading(&self) -> bool {
        self.reading_span.is_some()
            || self.reading_lists.any_running()
            || self.neighbors_tasks.any_running()
            || self.feed.is_reading()
    }

    /// Takes up what waited for an answer.
    fn after_answer(&mut self, answered: bool, cx: &mut Context<Self>) {
        if self.all_river.is_due() {
            self.load_all_span(cx);
        }
        if self.subject_river.is_due() {
            self.sync_subject_span(cx);
        }
        if self.year_river.is_due() {
            self.sync_year_span(cx);
        }
        if self.latest_reads.is_due() {
            self.sync_latest(true, cx);
        }
        if self.reload_due {
            self.reload_if_due(cx);
        } else if answered {
            self.retry_refresh(cx);
        }
    }

    /// Reloads for changes announced since the last reload began, once that has
    /// read all it asked for, or the reader has gone where it is not wanted.
    fn reload_if_due(&mut self, cx: &mut Context<Self>) {
        if self.reload_due && self.net.is_some() && self.freshness.is_shown() && !self.is_reading()
        {
            self.load_all(cx);
        }
    }

    fn load_all(&mut self, cx: &mut Context<Self>) {
        self.reload_due = false;
        self.update_support(cx);
        if self.net.is_none() {
            return;
        }
        // Drop pre-reload cached snapshots and in-flight list reads directly on
        // reload; keep `self.view`, `self.neighbors`, `self.subject_spans`,
        // `self.year_spans`, `self.latest_cache`, `self.subject_calendar`, and
        // populated Day pages visible until refreshed parts arrive.
        self.unheld = false;
        self.reload_gen = self.reload_gen.wrapping_add(1);
        self.cache.clear();
        self.neighbors_cache.clear();
        self.invalidate_view_reads();
        self.invalidate_neighbors_reads();
        // One of these still being read is read once more when it has come, so a
        // slow one neither starts over nor holds back the rest.
        if !self.all_river.outdate() {
            self.load_all_span(cx);
        }
        if !self.subject_river.outdate() {
            self.sync_subject_span(cx);
        }
        if !self.year_river.outdate() {
            self.sync_year_span(cx);
        }
        if !self.latest_reads.outdate() {
            self.sync_latest(true, cx);
        }
        self.sync_neighbors(cx);
        self.sync_view_with(true, cx);
        if let HistoryWhen::Day(date) = self.when
            && !self.hub_too_old()
        {
            if self.feed.settled && !self.feed.pages.is_empty() && self.feed.what == self.what {
                self.refresh_feed_in_place(date, cx);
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

    fn load_all_span(&mut self, cx: &mut Context<Self>) {
        let Some(hub) = self.hub() else { return };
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
        let task = hub.ask::<HistorySpanCall>(params, cx, move |page, answer, cx| {
            if !page.all_river.finish(epoch) {
                return;
            }
            match answer {
                Ok(span) => {
                    let calendar = CalendarStream::from_all_music_span(&span).map(Arc::new);
                    let empty = calendar.is_none();
                    page.all_span = Some(AllMusicSpan {
                        span: span.clone(),
                        generation: page.generation_of(&page.all_river),
                        calendar,
                    });
                    page.unheld = false;
                    page.all_river.clear_problem(&());
                    if empty && page.what == HistoryWhat::All && page.when != HistoryWhen::AllTime {
                        page.when = HistoryWhen::AllTime;
                        page.lens = page.lens.clamp_for(page.when);
                        page.year_river.reset();
                        cx.emit(HistoryEvent::Sync(page.visit(cx)));
                        page.sync_view(cx);
                    } else if page.what == HistoryWhat::All
                        && page.when == HistoryWhen::AllTime
                        && !page.hub_too_old()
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
                Err(RpcFailure::NotFound | RpcFailure::Invalid(_) | RpcFailure::Other(_)) => {
                    let detail = match answer {
                        Err(RpcFailure::Invalid(d) | RpcFailure::Other(d)) => d,
                        _ => "Not found".to_owned(),
                    };
                    let now = crate::away::now_ms();
                    let problem = page.all_river.fail((), detail, now);
                    if page.what == HistoryWhat::All
                        && page.when == HistoryWhen::AllTime
                        && !page.hub_too_old()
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
        });
        self.all_river.start((), task);
    }

    fn handle_no_library(&mut self) {
        self.all_span = None;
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
        self.neighbors = None;
        self.neighbors_cache.clear();
        self.unheld = true;
        self.pending_scroll = None;
        self.invalidate_view_reads();
        self.invalidate_neighbors_reads();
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
        self.invalidate_neighbors_reads();
        self.subject_river.reset();
        self.year_river.reset();
        self.latest_reads.reset();
        self.latest_cache.retain(|(w, _, _)| w != what);
        if let Some(sub) = what.subject() {
            self.subject_spans.retain(|(s, _, _)| s != sub);
            self.year_spans
                .retain(|(k, _, _)| k.subject.as_ref() != Some(sub));
            self.neighbors_cache.retain(|n| n.subject != *sub);
            if self.neighbors.as_ref().is_some_and(|n| n.subject == *sub) {
                self.neighbors = None;
            }
        }
        self.subject_calendar = None;
        let mut snap = ViewSnapshot::loading(what.clone(), self.when, self.lens);
        snap.span = Slot::Failed(SpanError::NotFound);
        self.view = Some(Arc::new(snap));
    }

    fn load_view(&mut self, refresh_span: bool, cx: &mut Context<Self>) {
        if self.hub().is_none() {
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
            && current.matches(&self.what, self.when, self.lens)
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
            ViewSnapshot::loading(self.what.clone(), self.when, self.lens)
        };
        if let Some(span) = &display_river_span {
            next.span = Slot::Ready((**span).clone());
        } else if all_time && subject_all_time.is_none() {
            if !refresh_span {
                if let Some(all) = &self.all_span {
                    next.span = Slot::Ready(all.span.clone());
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
                    self.load_subject_span(sub, cx);
                }
            } else if (refresh_span || (!next.span.is_ready() && !self.all_river.has_problem()))
                && !self.all_river.is_reading()
            {
                self.load_all_span(cx);
            }
        } else if let Some(key) = year_key {
            self.invalidate_span_read();
            if fresh_river_span.is_none() && !self.year_river.is_reading_key(&key) {
                self.load_year_span(key, cx);
            }
        } else if need_span {
            self.load_month_span(cx);
        }
        for &kind in self.what.kind().heard_kinds() {
            let limit = self.expanded.limit(kind);
            self.load_heard_list(kind, limit, ReadKind::Refresh(limit), cx);
        }
        if !self.reading_view_parts() {
            self.store_cached(next);
            if !self.reading_any_view() {
                self.promote_pending_scroll(cx);
            }
        }
    }

    fn current_scope(&self) -> ReadScope {
        ReadScope {
            epoch: self.view_epoch,
            what: self.what.clone(),
            when: self.when,
            lens: self.lens,
        }
    }

    /// Reads the span of the month on screen. Every other level draws its facts
    /// from a river's span.
    fn load_month_span(&mut self, cx: &mut Context<Self>) {
        let Some(hub) = self.hub() else { return };
        self.span_epoch = self.span_epoch.wrapping_add(1);
        let epoch = self.span_epoch;
        let what = self.what.clone();
        let when = self.when;
        let layers = match what.subject() {
            None => Some(SpanLayers::ArtistFirstPlayedYear),
            Some(HistorySubject::Artist { .. }) => Some(SpanLayers::Albums),
            Some(HistorySubject::Album { .. } | HistorySubject::Song { .. }) => None,
        };
        let params = HistorySpanParams {
            scope: when.scope(what.subject()),
            by: SpanGranularity::DayHour,
            top: None,
            layers,
        };
        let key = (what.clone(), when);
        let task = hub.ask::<HistorySpanCall>(params, cx, move |page, answer, cx| {
            page.finish_span_read(epoch, what, when, answer, cx);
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
            lens: self.lens,
        };
        match answer {
            Ok(span) => {
                if let (Some(sub), Some(about)) = (req.what.subject(), &span.about) {
                    self.apply_about(sub, about);
                }
                if self.widen_on_empty
                    && req.what.subject().is_some()
                    && span.plays == 0
                    && let Some(wider) = req.when.wider()
                {
                    self.when = wider;
                    self.lens = self.lens.clamp_for(self.when);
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
            Err(RpcFailure::Invalid(detail) | RpcFailure::Other(detail)) => {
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

    fn load_heard_list(
        &mut self,
        kind: ListKind,
        limit: u32,
        read: ReadKind,
        cx: &mut Context<Self>,
    ) {
        let Some(hub) = self.hub() else { return };
        self.expand_failed.set(kind, false);
        let req = self.current_scope();
        let params = HeardListParams {
            order: Some(req.lens.heard_order()),
            limit: Some(limit),
            offset: None,
            scope: req.when.scope(req.what.subject()),
            filter: req.lens.filter(),
            series_by: None,
        };
        let task = match kind {
            ListKind::Artists => hub.ask::<HistoryArtists>(params, cx, move |page, answer, cx| {
                let list =
                    answer.map(|r| ListResult::Artists(ListSlice::of(r.artists, r.total, limit)));
                page.finish_heard_list(req, kind, read, list, cx);
            }),
            ListKind::Albums => hub.ask::<HistoryAlbums>(params, cx, move |page, answer, cx| {
                let list =
                    answer.map(|r| ListResult::Albums(ListSlice::of(r.albums, r.total, limit)));
                page.finish_heard_list(req, kind, read, list, cx);
            }),
            ListKind::Songs => hub.ask::<HistorySongs>(params, cx, move |page, answer, cx| {
                let list =
                    answer.map(|r| ListResult::Songs(ListSlice::of(r.songs, r.total, limit)));
                page.finish_heard_list(req, kind, read, list, cx);
            }),
        };
        self.reading_lists.set(kind, Some((task, read)));
    }

    fn finish_heard_list(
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
        self.reading_lists.set(kind, None);
        if self.what != req.what || self.when != req.when || self.lens != req.lens {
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
            Err(RpcFailure::Invalid(detail)) => {
                crate::logs::event(
                    "warn",
                    "history invalid response",
                    serde_json::json!({
                        "method": kind.method(),
                        "lens": req.lens.id(),
                        "detail": detail,
                    }),
                );
                if read_kind == ReadKind::Expand {
                    self.expanded.set(kind, false);
                    self.expand_failed.set(kind, req.lens.filter().is_none());
                    cx.emit(HistoryEvent::Sync(self.visit(cx)));
                } else {
                    self.expand_failed.set(kind, false);
                    let err = if req.lens.filter().is_some() {
                        ListError::NotAvailable
                    } else {
                        ListError::Failed
                    };
                    let mut next = self.editable_view(&req);
                    match kind {
                        ListKind::Artists => next.artists = Slot::Failed(err),
                        ListKind::Albums => next.albums = Slot::Failed(err),
                        ListKind::Songs => next.songs = Slot::Failed(err),
                    }
                    self.view = Some(Arc::new(next));
                }
                if !self.reading_any_view() {
                    self.promote_pending_scroll(cx);
                }
            }
            Err(RpcFailure::Other(_)) => {
                if read_kind == ReadKind::Expand {
                    self.expanded.set(kind, false);
                    self.expand_failed.set(kind, true);
                    cx.emit(HistoryEvent::Sync(self.visit(cx)));
                } else {
                    let mut next = self.editable_view(&req);
                    match kind {
                        ListKind::Artists => next.artists = Slot::Failed(ListError::Failed),
                        ListKind::Albums => next.albums = Slot::Failed(ListError::Failed),
                        ListKind::Songs => next.songs = Slot::Failed(ListError::Failed),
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

    fn current_neighbor_song(&self) -> Option<HistorySubject> {
        (self.when == HistoryWhen::AllTime && self.what.kind() == WhatKind::Song)
            .then(|| self.what.subject().cloned())
            .flatten()
    }

    pub(super) fn neighbors_for_current(&self) -> Option<&Arc<NeighborsSnapshot>> {
        let subject = self.current_neighbor_song()?;
        self.neighbors.as_ref().filter(|n| n.subject == subject)
    }

    fn find_cached_neighbors(&self, subject: &HistorySubject) -> Option<Arc<NeighborsSnapshot>> {
        self.neighbors_cache
            .iter()
            .rev()
            .find(|n| n.subject == *subject)
            .cloned()
    }

    fn store_cached_neighbors(&mut self, snapshot: Arc<NeighborsSnapshot>) {
        if self.neighbors_tasks.any_running() || !snapshot.is_complete() {
            return;
        }
        self.neighbors_cache
            .retain(|n| n.subject != snapshot.subject);
        self.neighbors_cache.push(snapshot);
        if self.neighbors_cache.len() > MAX_NEIGHBORS_CACHE {
            self.neighbors_cache.remove(0);
        }
    }

    fn start_missing_neighbor_expansions(
        &mut self,
        snap: &NeighborsSnapshot,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut started = false;
        for dir in [NeighborDirection::Next, NeighborDirection::Previous] {
            if !self.expanded.get_neighbor(dir) {
                continue;
            }
            let in_flight = self.neighbors_tasks.slot(dir).map(|(_, k)| *k);
            let loaded_limit = snap.meta(dir).map(|(_, limit)| limit);
            if let Some(read) = missing_expand_read(in_flight, loaded_limit) {
                self.load_neighbors(snap.subject.clone(), dir, EXPANDED_LIMIT, read, cx);
                started = true;
            }
        }
        started
    }

    /// Keeps lens-independent Played next / Played before lists ready for a
    /// chosen song at All time, caching by song subject alone.
    fn sync_neighbors(&mut self, cx: &mut Context<Self>) {
        let Some(subject) = self.current_neighbor_song() else {
            self.invalidate_neighbors_reads();
            return;
        };
        if self.hub_too_old() {
            self.invalidate_neighbors_reads();
            self.neighbors = None;
            return;
        }
        if !self.freshness.is_stale()
            && self.neighbors_tasks.any_running()
            && let Some(snap) = self
                .neighbors
                .as_ref()
                .filter(|n| n.subject == subject)
                .cloned()
        {
            self.start_missing_neighbor_expansions(&snap, cx);
            return;
        }
        self.invalidate_neighbors_reads();
        if let Some(cached) = self.find_cached_neighbors(&subject) {
            let expanding = self.start_missing_neighbor_expansions(&cached, cx);
            self.neighbors = Some(cached);
            if !expanding && !self.reading_any_view() {
                self.promote_pending_scroll(cx);
            }
        } else if !self.unheld && !self.freshness.is_stale() && self.net.is_some() {
            let next = if let Some(current) = self.neighbors.as_ref()
                && current.subject == subject
            {
                let mut next = (**current).clone();
                next.next.clear_failed();
                next.before.clear_failed();
                next
            } else {
                NeighborsSnapshot::loading(subject.clone())
            };
            self.neighbors = Some(Arc::new(next));
            for dir in [NeighborDirection::Next, NeighborDirection::Previous] {
                let limit = self.expanded.limit_neighbor(dir);
                self.load_neighbors(subject.clone(), dir, limit, ReadKind::Refresh(limit), cx);
            }
        }
    }

    fn load_neighbors(
        &mut self,
        subject: HistorySubject,
        dir: NeighborDirection,
        limit: u32,
        read: ReadKind,
        cx: &mut Context<Self>,
    ) {
        let Some(hub) = self.hub() else { return };
        self.expand_failed.set_neighbor(dir, false);
        let epoch = self.neighbors_epoch;
        let params = HistoryNeighborsParams {
            scope: HistoryScope {
                subject: Some(subject.clone()),
                ..HistoryScope::default()
            },
            direction: dir,
            order: None,
            limit: Some(limit),
            offset: None,
        };
        let task = hub.ask::<HistoryNeighbors>(params, cx, move |page, answer, cx| {
            let list = answer.map(|r| ListSlice::of(r.songs, r.total, limit));
            page.finish_neighbors(epoch, subject, dir, read, list, cx);
        });
        self.neighbors_tasks.set(dir, Some((task, read)));
    }

    fn finish_neighbors(
        &mut self,
        epoch: u64,
        subject: HistorySubject,
        dir: NeighborDirection,
        read_kind: ReadKind,
        answer: Result<ListSlice<NeighborSong>, RpcFailure>,
        cx: &mut Context<Self>,
    ) {
        if self.neighbors_epoch != epoch {
            return;
        }
        self.neighbors_tasks.set(dir, None);
        if self.current_neighbor_song().as_ref() != Some(&subject) {
            return;
        }
        match answer {
            Ok(slice) => {
                let mut next = self
                    .neighbors
                    .as_ref()
                    .filter(|n| n.subject == subject)
                    .map_or_else(
                        || NeighborsSnapshot::loading(subject.clone()),
                        |n| (**n).clone(),
                    );
                *next.slot_mut(dir) = Slot::Ready(slice);
                let next = Arc::new(next);
                self.expand_failed.set_neighbor(dir, false);
                self.store_cached_neighbors(Arc::clone(&next));
                self.neighbors = Some(next);
                if !self.reading_any_view() {
                    self.promote_pending_scroll(cx);
                }
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::NotFound) => {
                let dead = self.what.clone();
                self.handle_subject_not_found(&dead);
            }
            Err(RpcFailure::Invalid(detail)) => {
                crate::logs::event(
                    "warn",
                    "history invalid response",
                    serde_json::json!({
                        "method": "history.neighbors",
                        "detail": detail,
                    }),
                );
                self.fail_neighbors_read(&subject, dir, read_kind, cx);
            }
            Err(RpcFailure::Other(_)) => {
                self.fail_neighbors_read(&subject, dir, read_kind, cx);
            }
        }
        cx.notify();
    }

    fn fail_neighbors_read(
        &mut self,
        subject: &HistorySubject,
        dir: NeighborDirection,
        read_kind: ReadKind,
        cx: &mut Context<Self>,
    ) {
        if read_kind == ReadKind::Expand {
            self.expanded.set_neighbor(dir, false);
            self.expand_failed.set_neighbor(dir, true);
            cx.emit(HistoryEvent::Sync(self.visit(cx)));
        } else {
            let mut next = self
                .neighbors
                .as_ref()
                .filter(|n| n.subject == *subject)
                .map_or_else(
                    || NeighborsSnapshot::loading(subject.clone()),
                    |n| (**n).clone(),
                );
            *next.slot_mut(dir) = Slot::Failed(());
            self.neighbors = Some(Arc::new(next));
        }
        if !self.reading_any_view() {
            self.promote_pending_scroll(cx);
        }
    }

    fn editable_view(&self, req: &ReadScope) -> ViewSnapshot {
        self.view
            .as_ref()
            .filter(|v| v.matches(&req.what, req.when, req.lens))
            .map_or_else(
                || ViewSnapshot::loading(req.what.clone(), req.when, req.lens),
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
        let top = self.scroll.read(cx).top();
        if let Some(place) = &mut self.feed.displaced {
            place.left_at = top;
        }
        top
    }

    /// Lands the feed at `top` on purpose, so a play an earlier refresh
    /// displaced is no longer where to return to.
    fn land_feed_at(&mut self, top: f32, cx: &mut Context<Self>) {
        self.feed.displaced = None;
        let content_h = self.day_content_height();
        self.scroll
            .update(cx, |s, _| s.set_top_with_height(top, content_h));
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
        let generation = self.generation_of(&self.latest_reads);
        store_cached_span(
            &mut self.latest_cache,
            what,
            sessions,
            generation,
            MAX_LATEST_CACHE,
        );
    }

    fn sync_latest(&mut self, retry_failed: bool, cx: &mut Context<Self>) {
        if self.when != HistoryWhen::AllTime || self.hub_too_old() {
            // Going back reads them again, as it does the lists.
            self.latest_reads.reset();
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
        let Some(hub) = self.hub() else { return };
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
        let req_what = what.clone();
        let task = hub.ask::<HistorySessionsCall>(params, cx, move |page, answer, cx| {
            page.finish_latest(epoch, req_what, answer, cx);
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
                        library_revision: self.announced,
                    }),
                );
            }
            Err(RpcFailure::Invalid(detail) | RpcFailure::Other(detail)) => {
                let now = crate::away::now_ms();
                self.latest_reads.fail(what, detail, now);
            }
        }
        cx.notify();
    }

    pub(super) fn retry_latest(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old() || self.when != HistoryWhen::AllTime {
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
        if self.hub().is_some() && !self.unheld && !self.freshness.is_stale() {
            self.load_feed_initial(target, cx);
        }
    }

    fn load_feed_initial(&mut self, target: FeedTarget, cx: &mut Context<Self>) {
        let Some(hub) = self.hub() else { return };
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
                before: (*older).then_some(cursor.wire()),
                after: (!*older).then_some(cursor.wire()),
                limit: Some(FEED_PAGE_SESSIONS),
            },
        };
        let task = hub.ask::<HistorySessionsCall>(params, cx, move |page, answer, cx| {
            page.finish_feed_initial(feed_epoch, read_epoch, target, answer, cx);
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
                self.unheld = false;
                self.feed.initial.clear_problem(&());
                let (older, newer) = PageCursor::of(&resp);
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
                    && let Some((cursor, older)) = pick_nearest_cursor(older, newer, anchor_ms)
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
                    .set_initial_page(target.clone(), sessions, older, newer);
                self.rebuild_feed_layout();
                match &target {
                    FeedTarget::AroundPlay { play_id, .. } if !self.feed.shows(*play_id) => {
                        let find = Find {
                            play: *play_id,
                            before: None,
                            then: Finding::Landing(target),
                        };
                        self.find_play(find, cx);
                        return;
                    }
                    FeedTarget::Date { date, .. }
                        if !self.feed.pages.is_empty()
                            && self.feed.landing_offset_for_date(*date).is_none() =>
                    {
                        self.seek_date(target, 0, cx);
                        return;
                    }
                    _ => {}
                }
                self.settle_feed_initial(target, nearest_date, cx);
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
            Err(RpcFailure::Invalid(detail) | RpcFailure::Other(detail)) => {
                let now = crate::away::now_ms();
                self.feed.initial.fail((), detail, now);
                if !self.feed.is_empty() {
                    self.feed.settled = true;
                }
            }
        }
        cx.notify();
    }

    /// Follows the trailing gap of the session `target`'s day may start in, a
    /// page at a time, and lands there or as near as it got.
    fn seek_date(&mut self, target: FeedTarget, step: usize, cx: &mut Context<Self>) {
        let session_key = self.feed.gap_before_date(target.date());
        let subject = self.what.subject().cloned();
        let asked = session_key
            .filter(|_| step < MAX_SEEK_PAGES)
            .and_then(|key| Some((key, self.feed.session(key)?)))
            .and_then(|(key, fs)| {
                let params = fs.expand_params(GapTarget::After, subject, self.feed.expand_limit)?;
                Some((key, params, self.hub()?))
            });
        let Some((session_key, (params, sent_anchor), hub)) = asked else {
            self.settle_feed_initial(target, None, cx);
            cx.notify();
            return;
        };
        self.feed.mark_opened(session_key, GapTarget::After);
        let feed_epoch = self.feed.epoch;
        let (read_epoch, _) = self.feed.initial.begin(&());
        let seek = SeekStep {
            target,
            session_key,
            sent_anchor,
            step,
        };
        let task = hub.ask::<HistorySessionCall>(params, cx, move |page, answer, cx| {
            page.finish_seek_date(feed_epoch, read_epoch, seek, answer, cx);
        });
        self.feed.initial.start((), task);
    }

    fn finish_seek_date(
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
                let (key, after) = (seek.session_key, GapTarget::After);
                let applied = self.feed.apply_gap_page(key, after, seek.sent_anchor, page);
                self.rebuild_feed_layout();
                let date = seek.target.date();
                if applied == Some(ApplyOutcome::Applied)
                    && self.feed.landing_offset_for_date(date).is_none()
                {
                    self.seek_date(seek.target, seek.step + 1, cx);
                    return;
                }
                self.settle_feed_initial(seek.target, None, cx);
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(_) => self.settle_feed_initial(seek.target, None, cx),
        }
        cx.notify();
    }

    /// Looks a play up by its ID, wherever in its session it is.
    fn find_play(&mut self, find: Find, cx: &mut Context<Self>) {
        let Some(hub) = self.hub() else { return };
        // Nothing before it makes it the first of its session, which is where the
        // hub opens one.
        let last_before = find.before.as_ref().map(|page| page.plays.last());
        let params = HistorySessionParams {
            play_id: matches!(last_before, Some(None)).then_some(find.play),
            subject: self.what.subject().cloned(),
            before_play_id: last_before.is_none().then_some(find.play),
            after_play_id: last_before.flatten().map(|p| p.play.play.play_id),
            until_play_id: None,
            limit: Some(AROUND_PLAYS),
        };
        let feed_epoch = self.feed.epoch;
        let read = match find.then {
            Finding::Landing(_) => &mut self.feed.initial,
            Finding::Refresh(_) => &mut self.feed.refresh_read,
        };
        let (read_epoch, _) = read.begin(&());
        let landing = matches!(find.then, Finding::Landing(_));
        let task = hub.ask::<HistorySessionCall>(params, cx, move |page, answer, cx| {
            page.finish_find_play(feed_epoch, read_epoch, find, answer, cx);
        });
        if landing {
            self.feed.initial.start((), task);
        } else {
            self.feed.refresh_read.start((), task);
        }
    }

    fn finish_find_play(
        &mut self,
        feed_epoch: u64,
        read_epoch: u64,
        mut find: Find,
        answer: Result<HistorySessionPage, RpcFailure>,
        cx: &mut Context<Self>,
    ) {
        let read = match find.then {
            Finding::Landing(_) => &mut self.feed.initial,
            Finding::Refresh(_) => &mut self.feed.refresh_read,
        };
        if !read.finish(read_epoch) || self.feed.epoch != feed_epoch {
            return;
        }
        if !matches!(self.when, HistoryWhen::Day(_)) {
            return;
        }
        // `Err` when the hub did not say.
        let found = match (find.before.take(), answer) {
            (None, Ok(page)) => {
                find.before = Some(page);
                self.find_play(find, cx);
                return;
            }
            (Some(before), Ok(from)) => {
                let excerpt = Excerpt::around(find.play, before, from);
                Ok(excerpt.map_or(Found::Changed, Found::Amid))
            }
            (None, Err(RpcFailure::NotFound)) => Ok(Found::Gone),
            (Some(_), Err(RpcFailure::NotFound)) => Ok(Found::Changed),
            (_, Err(RpcFailure::NoLibrary)) => {
                self.handle_no_library();
                cx.notify();
                return;
            }
            (_, Err(_)) => Err(()),
        };
        match find.then {
            Finding::Landing(target) => {
                let shown = match &found {
                    Ok(Found::Amid(excerpt)) => self.feed.show_excerpt(excerpt),
                    _ => false,
                };
                if shown {
                    self.rebuild_feed_layout();
                }
                let place = self.pending_feed_anchor.clone();
                self.settle_feed_initial(target, None, cx);
                if !shown && !matches!(found, Ok(Found::Gone)) {
                    // Nothing says the play is gone, so a refresh looks again.
                    self.feed.displaced = place.map(|place| Displaced {
                        anchors: [place].into(),
                        left_at: self.scroll.read(cx).top(),
                    });
                    self.feed.refresh_due = true;
                }
                if matches!(found, Ok(Found::Gone) | Err(())) {
                    cx.emit(HistoryEvent::Notice(SEEK_FAILED_NOTICE));
                } else {
                    // The library changed on the way.
                    self.retry_refresh(cx);
                }
            }
            Finding::Refresh(state) => {
                let mut state = *state;
                let known = found.is_ok();
                state.found = found.ok().map(|found| (find.play, found));
                if let Some(page) = state.held.take() {
                    self.apply_refresh(state, page, cx);
                } else if known {
                    self.close_refresh(state, cx);
                } else {
                    cx.emit(HistoryEvent::Notice(SEEK_FAILED_NOTICE));
                }
            }
        }
        cx.notify();
    }

    fn settle_feed_initial(
        &mut self,
        target: FeedTarget,
        nearest_date: Option<CalendarDate>,
        cx: &mut Context<Self>,
    ) {
        let anchor = self.pending_feed_anchor.take();
        let fallback_session = match &target {
            FeedTarget::AroundPlay { session_key, .. } => *session_key,
            FeedTarget::Date { .. } | FeedTarget::Nearest { .. } => None,
        };
        let land_date = nearest_date.unwrap_or_else(|| target.date());
        let compute_top = |feed: &DayFeed| {
            anchor
                .as_ref()
                .and_then(|a| feed.offset_of(&a.key).map(|y| (y - a.offset).max(0.)))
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
        self.land_feed_at(target_top, cx);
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
        self.maybe_prefetch_feed(target_top, self.last_viewport, cx);
    }

    fn refresh_feed_in_place(&mut self, date: CalendarDate, cx: &mut Context<Self>) {
        if self.hub().is_none() {
            return;
        }
        // Cancel any in-flight edge reads so older/newer pages from before the
        // refresh can never race or interleave with refreshed pages.
        self.feed.older_read.cancel();
        self.feed.newer_read.cancel();
        self.feed.refresh_due = true;
        let query = if self.feed.newer_cursor().is_none() {
            RefreshQuery::Newest
        } else {
            let reading = self.feed.reading_anchor(self.scroll.read(cx).top());
            match reading.as_ref().map(|a| &a.key) {
                Some(FeedAnchorKey::Play(pid) | FeedAnchorKey::Session(pid)) => {
                    RefreshQuery::AroundPlay(*pid)
                }
                _ => RefreshQuery::Date(date),
            }
        };
        let state = RefreshState {
            query,
            walk_older: None,
            walk_newer: None,
            steps: 0,
            retried: false,
            held: None,
            found: None,
            closing: None,
        };
        self.send_feed_refresh(state, cx);
    }

    /// Tries again a refresh that failed and is still due: when the tab is
    /// shown, a loaded day is clicked, or the hub answers anything else.
    fn retry_refresh(&mut self, cx: &mut Context<Self>) {
        if let HistoryWhen::Day(date) = self.when
            && self.feed.refresh_due
            && self.feed.settled
            && !self.feed.refresh_read.is_reading()
        {
            self.refresh_feed_in_place(date, cx);
        }
    }

    fn send_feed_refresh(&mut self, state: RefreshState, cx: &mut Context<Self>) {
        let Some(hub) = self.hub() else { return };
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
            RefreshQuery::Before(c) => params.before = Some(c.wire()),
            RefreshQuery::After(c) => params.after = Some(c.wire()),
        }
        let task = hub.ask::<HistorySessionsCall>(params, cx, move |page, answer, cx| {
            page.finish_feed_refresh(feed_epoch, read_epoch, state, answer, cx);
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
        let HistoryWhen::Day(date) = self.when else {
            return;
        };
        match answer {
            Ok(resp) => {
                self.unheld = false;
                self.feed.refresh_read.clear_problem(&());
                let (older, newer) = PageCursor::of(&resp);
                let sessions: Vec<FeedSession> = resp
                    .sessions
                    .into_iter()
                    .filter_map(FeedSession::from_wire)
                    .collect();
                // Looked up before this is shown, the play being read need never
                // leave the screen.
                let top = self.scroll.read(cx).top();
                self.feed.reader_at(top);
                let reading = self.feed.reading_anchor(top);
                if let Some(FeedAnchorKey::Play(play)) = reading.map(|a| a.key)
                    && state.found.as_ref().is_none_or(|(known, _)| *known != play)
                    && self
                        .feed
                        .would_hide(play, state.query, &sessions, older, newer)
                {
                    state.held = Some((sessions, older, newer));
                    let find = Find {
                        play,
                        before: None,
                        then: Finding::Refresh(Box::new(state)),
                    };
                    self.find_play(find, cx);
                } else {
                    self.apply_refresh(state, (sessions, older, newer), cx);
                }
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::NotFound) => {
                if let Some(play) = state.closing {
                    state.found = Some((play, Found::Gone));
                    self.close_refresh(state, cx);
                } else if matches!(state.query, RefreshQuery::AroundPlay(_)) {
                    state.query = RefreshQuery::Date(date);
                    state.retried = false;
                    self.send_feed_refresh(state, cx);
                } else if self.what.subject().is_some() {
                    let dead = self.what.clone();
                    self.handle_subject_not_found(&dead);
                }
            }
            Err(RpcFailure::Invalid(_)) => {}
            Err(RpcFailure::Other(_)) => {
                // After one retry the page stays as it is and the refresh due, for
                // `retry_refresh`.
                if !state.retried {
                    state.retried = true;
                    self.send_feed_refresh(state, cx);
                } else if state.closing.is_some() {
                    cx.emit(HistoryEvent::Notice(SEEK_FAILED_NOTICE));
                }
            }
        }
        cx.notify();
    }

    /// Shows one answer of a refresh, and reads the next or brings the refresh to its
    /// close.
    fn apply_refresh(
        &mut self,
        mut state: RefreshState,
        (sessions, older, newer): RefreshPage,
        cx: &mut Context<Self>,
    ) {
        let HistoryWhen::Day(date) = self.when else {
            return;
        };
        // Capture the live anchor on arrival so scrolling while the
        // reload was in flight is never undone.
        let old_top = self.scroll.read(cx).top();
        self.feed.reader_at(old_top);
        let live = self.feed.capture_reading(old_top);
        let outcome = self
            .feed
            .apply_refresh_page(state.query, sessions, older, newer, date);
        if outcome.disjoint {
            let reading = self.feed.reading_anchor(old_top).or(live.front().cloned());
            let target = target_from_anchor(reading.as_ref(), date);
            let mark = self.feed.marked_play;
            self.start_feed(target, reading, mark, cx);
            cx.notify();
            return;
        }
        let on = self.feed.displaced.as_ref().map_or(&live, |d| &d.anchors);
        if let Some((play, Found::Amid(excerpt))) = &state.found
            && on
                .front()
                .is_some_and(|a| a.key == FeedAnchorKey::Play(*play))
            && !self.feed.shows(*play)
        {
            self.feed.show_excerpt(excerpt);
        }
        self.rebuild_feed_layout();
        let current_top = self.keep_reading(live, old_top, cx);

        state.steps += 1;
        state.retried = false;
        if state.closing.is_some() {
            self.close_refresh(state, cx);
            cx.notify();
            return;
        }
        let max_steps = self.feed.max_pages.saturating_add(2);
        match state.query {
            RefreshQuery::Newest | RefreshQuery::AroundPlay(_) | RefreshQuery::Date(_) => {
                state.walk_older = outcome.has_before.then_some(older).flatten();
                state.walk_newer = outcome.has_after.then_some(newer).flatten();
            }
            RefreshQuery::Before(_) => {
                state.walk_older = outcome.has_before.then_some(older).flatten();
            }
            RefreshQuery::After(_) => {
                state.walk_newer = outcome.has_after.then_some(newer).flatten();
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

        let live = self.feed.capture_anchor(current_top);
        if self.feed.trim_distant(current_top, self.last_viewport) {
            self.rebuild_feed_layout();
        }
        self.preserve_feed_anchor(live, current_top, cx);
        self.close_refresh(state, cx);
        cx.notify();
    }

    /// Keeps the reader in place over content one refresh answer changed: on
    /// the play they are reading, the nearest one to it still shown if the answer
    /// took it off the page, or else whatever is on screen.
    fn keep_reading(
        &mut self,
        live: VecDeque<FeedAnchor>,
        old_top: f32,
        cx: &mut Context<Self>,
    ) -> f32 {
        let feed = &mut self.feed;
        let hidden = |feed: &DayFeed, anchors: &VecDeque<FeedAnchor>| {
            anchors.front().is_some_and(|a| {
                matches!(a.key, FeedAnchorKey::Play(_)) && feed.offset_of(&a.key).is_none()
            })
        };
        let anchors = match feed.displaced.take() {
            Some(place) => {
                let mut anchors = place.anchors.clone();
                if hidden(feed, &anchors) {
                    feed.displaced = Some(place);
                    anchors.extend(live);
                }
                anchors
            }
            None => {
                if hidden(feed, &live) {
                    feed.displaced = Some(Displaced {
                        anchors: live.clone(),
                        left_at: old_top,
                    });
                }
                live
            }
        };
        let shown = anchors
            .into_iter()
            .find(|a| feed.offset_of(&a.key).is_some());
        self.preserve_feed_anchor(shown, old_top, cx)
    }

    /// Completes a refresh whose every page is in, once the reader is back on the
    /// play it displaced, or on the nearest one left if that play has gone. This
    /// alone says that a refresh is no longer due.
    fn close_refresh(&mut self, mut state: RefreshState, cx: &mut Context<Self>) {
        while let Some(place) = &self.feed.displaced {
            let Some(FeedAnchorKey::Play(play)) = place.anchors.front().map(|a| a.key.clone())
            else {
                self.feed.displaced = None;
                break;
            };
            if self.feed.shows(play) {
                let top = self.scroll.read(cx).top();
                self.keep_reading(VecDeque::new(), top, cx);
                break;
            }
            let found = state
                .found
                .as_ref()
                .filter(|(looked_up, _)| *looked_up == play);
            let Some((_, found)) = found else {
                let find = Find {
                    play,
                    before: None,
                    then: Finding::Refresh(Box::new(state)),
                };
                self.find_play(find, cx);
                return;
            };
            match found {
                Found::Gone => {
                    if let Some(place) = &mut self.feed.displaced {
                        place.anchors.pop_front();
                    }
                }
                Found::Amid(excerpt) if self.feed.show_excerpt(excerpt) => {
                    self.rebuild_feed_layout();
                }
                Found::Amid(_) | Found::Changed if state.closing != Some(play) => {
                    // Its session is not loaded, or has changed since: read that,
                    // and look the play up again in it.
                    state.closing = Some(play);
                    state.found = None;
                    state.query = RefreshQuery::AroundPlay(play);
                    self.send_feed_refresh(state, cx);
                    return;
                }
                // Changed again. The refresh that brings goes on from here.
                Found::Amid(_) | Found::Changed => {
                    if !self.reload_due {
                        cx.emit(HistoryEvent::Notice(SEEK_FAILED_NOTICE));
                    }
                    break;
                }
            }
        }
        self.feed.refresh_due = false;
        let top = self.scroll.read(cx).top();
        self.maybe_prefetch_feed(top, self.last_viewport, cx);
    }

    pub(super) fn retry_feed_initial(&mut self, cx: &mut Context<Self>) {
        if self.hub_too_old() {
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
        if self.hub_too_old() || self.unheld || self.freshness.is_stale() {
            return;
        }
        let Some(hub) = self.hub() else { return };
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
            before: (dir == FeedDir::Older).then_some(cursor.wire()),
            after: (dir == FeedDir::Newer).then_some(cursor.wire()),
            limit: Some(FEED_PAGE_SESSIONS),
        };
        let task = hub.ask::<HistorySessionsCall>(params, cx, move |page, answer, cx| {
            page.finish_feed_edge(feed_epoch, read_epoch, dir, cursor, answer, cx);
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
        cursor: PageCursor,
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
        let edge = match dir {
            FeedDir::Older => self.feed.older_cursor(),
            FeedDir::Newer => self.feed.newer_cursor(),
        };
        if edge != Some(cursor) {
            // A refresh moved this edge meanwhile, so the answer would not join on.
            self.rebuild_feed_layout();
            let top = self.preserve_feed_anchor(anchor, old_top, cx);
            self.maybe_prefetch_feed(top, self.last_viewport, cx);
            cx.notify();
            return;
        }
        match answer {
            Ok(resp) => {
                match dir {
                    FeedDir::Older => self.feed.older_read.clear_problem(&cursor),
                    FeedDir::Newer => self.feed.newer_read.clear_problem(&cursor),
                }
                let (older, newer) = PageCursor::of(&resp);
                let sessions: Vec<FeedSession> = resp
                    .sessions
                    .into_iter()
                    .filter_map(FeedSession::from_wire)
                    .collect();
                self.feed.insert_edge_page(dir, sessions, older, newer);
                self.rebuild_feed_layout();
                let mid_top = anchor
                    .as_ref()
                    .and_then(|a| self.feed.offset_of(&a.key).map(|y| (y - a.offset).max(0.)))
                    .unwrap_or(old_top);
                if self.feed.trim_distant(mid_top, self.last_viewport) {
                    self.rebuild_feed_layout();
                }
                let final_top = self.preserve_feed_anchor(anchor, old_top, cx);
                self.maybe_prefetch_feed(final_top, self.last_viewport, cx);
            }
            Err(RpcFailure::NoLibrary) => self.handle_no_library(),
            Err(RpcFailure::Invalid(detail) | RpcFailure::Other(detail)) => {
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
        if self.hub_too_old() {
            return;
        }
        self.feed.displaced = None;
        self.load_feed_edge(dir, cx);
        cx.notify();
    }

    fn maybe_prefetch_feed(&mut self, scroll_top: f32, viewport: f32, cx: &mut Context<Self>) {
        if !self.feed.settled || self.hub_too_old() || self.unheld || self.freshness.is_stale() {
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
                (bottom >= lo && top <= hi && self.feed.is_opened(session_key, target))
                    .then_some((session_key, target))
            })
            .collect();
        for (key, target) in to_expand {
            self.expand_session(key, target, cx);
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
        self.maybe_prefetch_feed(scroll_top, self.last_viewport, cx);
    }

    /// Opens a gap the reader chose, which is now what they are reading.
    fn open_gap(&mut self, session_key: PlayId, target: GapTarget, cx: &mut Context<Self>) {
        self.feed.displaced = None;
        self.expand_session(session_key, target, cx);
    }

    fn expand_session(&mut self, session_key: PlayId, target: GapTarget, cx: &mut Context<Self>) {
        if self.hub_too_old() || self.unheld || self.freshness.is_stale() {
            return;
        }
        let Some(hub) = self.hub() else { return };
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
        self.feed.mark_opened(session_key, target);
        if let Some(fs) = self.feed.session_mut(session_key) {
            fs.set_expand_retrying(target, true);
        }
        let feed_epoch = self.feed.epoch;
        let task = hub.ask::<HistorySessionCall>(params, cx, move |page, answer, cx| {
            page.finish_expand_session(feed_epoch, session_key, target, sent_anchor, answer, cx);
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
                match self
                    .feed
                    .apply_gap_page(session_key, target, sent_anchor, page)
                {
                    Some(ApplyOutcome::Applied) | None => {}
                    Some(ApplyOutcome::Stale) => {
                        self.rebuild_feed_layout();
                        self.preserve_feed_anchor(anchor, old_top, cx);
                        cx.notify();
                        return;
                    }
                    Some(ApplyOutcome::NoProgress) => {
                        let now = crate::away::now_ms();
                        if let Some(fs) = self.feed.session_mut(session_key) {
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
            Err(err @ (RpcFailure::Invalid(_) | RpcFailure::Other(_) | RpcFailure::NotFound)) => {
                let detail = match err {
                    RpcFailure::Invalid(d) | RpcFailure::Other(d) => d,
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
            ["lens", "plays"] => self.set_lens(HistoryLens::MostPlayed, cx),
            ["lens", "days"] => self.set_lens(HistoryLens::MostDays, cx),
            ["lens", "new"] => self.set_lens(HistoryLens::New, cx),
            ["lens", "back"] => self.set_lens(HistoryLens::CameBack, cx),
            ["lens", "only"] => self.set_lens(HistoryLens::OnlyThen, cx),
            ["lens", "quiet"] => self.set_lens(HistoryLens::GoneQuiet, cx),
            ["expand", "artists"] => self.toggle_expand(ListKind::Artists, cx),
            ["expand", "albums"] => self.toggle_expand(ListKind::Albums, cx),
            ["expand", "songs"] => self.toggle_expand(ListKind::Songs, cx),
            ["expand", "next"] => self.toggle_expand_neighbor(NeighborDirection::Next, cx),
            ["expand", "before"] => self.toggle_expand_neighbor(NeighborDirection::Previous, cx),
            ["pick", kind, idx] => {
                let Ok(i) = idx.parse::<usize>() else { return };
                let chosen = match *kind {
                    "artist" => self
                        .view
                        .as_ref()
                        .and_then(|v| v.artists.ready())
                        .and_then(|s| s.items.get(i))
                        .and_then(ChosenMusic::from_artist),
                    "album" => self
                        .view
                        .as_ref()
                        .and_then(|v| v.albums.ready())
                        .and_then(|s| s.items.get(i))
                        .and_then(ChosenMusic::from_album),
                    "song" => {
                        let cur_al = self
                            .what
                            .chosen()
                            .filter(|c| c.kind() == WhatKind::Album)
                            .cloned();
                        self.view
                            .as_ref()
                            .and_then(|v| v.songs.ready())
                            .and_then(|s| s.items.get(i))
                            .map(|s| ChosenMusic::from_song(s, cur_al.as_deref()))
                    }
                    "next" => self
                        .neighbors_for_current()
                        .and_then(|n| n.next.ready())
                        .and_then(|s| s.items.get(i))
                        .map(ChosenMusic::from_neighbor_song),
                    "before" => self
                        .neighbors_for_current()
                        .and_then(|n| n.before.ready())
                        .and_then(|s| s.items.get(i))
                        .map(ChosenMusic::from_neighbor_song),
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
                    self.open_gap(key, target, cx);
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
                    self.open_gap(key, target, cx);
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
                self.finder.script_search(self.hub(), query, window, cx);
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
        self.finder.return_focus(window, cx);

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
        if let Some(place) = &mut self.feed.displaced {
            place.left_at = frame.top;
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
                && self.all_span.is_some()
                && all_cal.is_none()
                && (self.hub_too_old()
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
        let facts = if self.hub_too_old() || day_gone {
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
            !self.hub_too_old() && (has_data || is_subject || self.when != HistoryWhen::AllTime);
        let finder_open = self.finder.is_open();
        let panel = if show_panel {
            let narrow = width < NARROW_CHIPS;
            let finder_chip = self.finder.render_chip(is_subject, narrow, cx);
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
                } else if let Some((problem, source)) = self.river_problem() {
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

        if is_day && !self.hub_too_old() {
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
                if !self.hub_too_old() && !gone {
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
                        && !self.has_river_problem()
                    {
                        body = body.child(views::render_month_strip_failed(
                            problem, None, gutter, false, cx,
                        ));
                    } else if self.span_problem().is_none() && !self.has_river_problem() {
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
                if !self.hub_too_old() {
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
                && !self.hub_too_old()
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
            if let Some((problem, source)) = self.river_problem() {
                body = body.child(
                    div()
                        .debug_selector(|| "history-river-notice".into())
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

            if self.hub_too_old() {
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

        let scroll_content = if is_day && !self.hub_too_old() {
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
pub(crate) mod tests;
