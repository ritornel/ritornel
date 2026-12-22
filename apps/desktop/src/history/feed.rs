//! Two-ended virtualized day feed state machine and layout projection for the
//! History Day level ("History tab and Lean back" in docs/internals/desktop.md).
//!
//! Each `history.sessions` page is kept as a [`FeedPage`] carrying the server's
//! own `older` and `newer` cursors, so distant pages can be evicted from either
//! end without ever hand-building a cursor and scrolling back re-reads cleanly.

use std::collections::{HashSet, VecDeque};
use std::ops::Range;

use gpui::Task;
use ritornel_contract::{
    HistorySession, HistorySessionPage, HistorySessionPlay, PlayCursor, PlayId,
};

use super::flow::{CalendarDate, format_local_time, local_date_from_ms, local_minute_fraction};
use super::{HistoryWhat, RiverFeed};
use crate::problem::Problem;
use crate::words::plural;

/// Sessions requested per `history.sessions` page.
pub(super) const FEED_PAGE_SESSIONS: u32 = 15;
/// Plays requested per `history.session` expansion page.
pub(super) const SESSION_EXPAND_LIMIT: u32 = 500;
/// Maximum pages retained in the sliding window before trimming the distant end.
pub(super) const MAX_FEED_PAGES: usize = 12;
/// Maximum plays retained in the sliding window before trimming the distant end.
pub(super) const MAX_FEED_PLAYS: usize = 6_000;
/// Distance from either end of the loaded feed at which the next page starts loading.
pub(super) const PREFETCH_MARGIN: f32 = 1_200.;
/// Minimum distance outside the viewport a page must sit before it may be evicted.
const TRIM_GUARD: f32 = 2_400.;
/// Reading-line offset below the pinned header/strip for day-tracking and playhead.
pub(super) const READING_LINE_OFFSET: f32 = 40.;
/// Overscan above and below the viewport rendered by the virtualized day scroll.
pub(super) const FEED_OVERSCAN: f32 = 400.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FeedDir {
    Older,
    Newer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MoreSide {
    Before,
    After,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FeedTarget {
    Date(CalendarDate),
    AroundPlay {
        play_id: PlayId,
        fallback_date: CalendarDate,
        session_key: Option<PlayId>,
        anchor_ms: Option<i64>,
    },
}

/// Chronological sort key matching the server's `PlayKey::sort_key`
/// (`(dated, played_at_ms, play_id)`), with undated plays sorting before dated.
type ChronKey = (bool, Option<i64>, [u8; 16]);

fn chron_key(at_ms: Option<i64>, play_id: PlayId) -> ChronKey {
    (at_ms.is_some(), at_ms, *play_id.as_bytes())
}

/// Query shape for one page of a server-truth Day feed refresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RefreshQuery {
    Newest,
    AroundPlay(PlayId),
    Date(CalendarDate),
    Before(PlayCursor),
    After(PlayCursor),
}

/// Result of applying one server-truth refresh page onto [`DayFeed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RefreshOutcome {
    pub disjoint: bool,
    pub has_before: bool,
    pub has_after: bool,
}

impl FeedTarget {
    pub(super) fn date(&self) -> CalendarDate {
        match *self {
            Self::Date(date)
            | Self::AroundPlay {
                fallback_date: date,
                ..
            } => date,
        }
    }
}

/// Stable semantic anchor inside the day scroll so prepends, appends, session
/// expansions, window trims, resizes, and Back/Forward restores preserve the
/// exact reading position without relying on a raw pixel offset from the top.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FeedAnchorKey {
    Play(PlayId),
    Session(PlayId),
    Day(CalendarDate),
    EmptyDay(CalendarDate),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FeedAnchor {
    pub key: FeedAnchorKey,
    /// Session holding `key` when anchored on a play or session, so Back or
    /// refresh seeks probe only that session and never open unrelated gaps.
    pub session_key: Option<PlayId>,
    /// Timestamp of the anchored play when known, directing seeks to the
    /// exact gap containing it.
    pub play_ms: Option<i64>,
    /// Distance in points from the bottom of the pinned header/strip to the top
    /// of the anchored item (`item_offset - scroll_top`).
    pub offset: f32,
}

#[derive(Clone, Debug)]
pub(super) struct FeedSession {
    pub key: PlayId,
    pub session: HistorySession,
    /// Cached true session start date once known from `started_date` or a
    /// `session_start` / `omitted_before == Some(0)` play so evicting leading
    /// plays preserves it.
    pub start_date: Option<CalendarDate>,
    /// Server-issued `olderPlayId` anchor for the next older page in this session.
    pub older_play_id: Option<PlayId>,
    /// Server-issued `newerPlayId` anchor for the next newer page in this session.
    pub newer_play_id: Option<PlayId>,
    /// Whether the listener has opened expansion on each side, enabling
    /// prefetch as scrolling approaches the remaining `MoreRow`.
    pub opened_before: bool,
    pub opened_after: bool,
    pub expand_before_error: Option<Problem>,
    pub expand_after_error: Option<Problem>,
}

/// Outcome of applying one `history.session` page to a [`FeedSession`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApplyOutcome {
    Applied,
    /// Boundary changed (e.g. via trim or eviction) while the read was in flight.
    Stale,
    /// Non-terminal server page added no new plays or repeated the sent anchor.
    NoProgress,
}

impl FeedSession {
    pub(super) fn from_wire(session: HistorySession) -> Option<Self> {
        let key = session
            .session_start_play_id
            .or_else(|| session.plays.first().map(|p| p.play.play.play_id))?;
        let start_date = session
            .started_date
            .as_deref()
            .and_then(CalendarDate::parse_ymd)
            .or_else(|| {
                (session.omitted_before == Some(0)
                    || session.plays.first().is_some_and(|p| p.play.session_start))
                .then(|| {
                    session
                        .plays
                        .first()
                        .and_then(|p| p.play.play.local_date.as_deref())
                        .and_then(CalendarDate::parse_ymd)
                })
                .flatten()
            });
        Some(Self {
            key,
            session,
            start_date,
            older_play_id: None,
            newer_play_id: None,
            opened_before: false,
            opened_after: false,
            expand_before_error: None,
            expand_after_error: None,
        })
    }

    pub(super) fn same_identity(&self, other: &Self) -> bool {
        self.key == other.key
            || (self.session.session_start_play_id.is_some()
                && self.session.session_start_play_id == other.session.session_start_play_id)
            || self.session.session_start_play_id == Some(other.key)
            || other.session.session_start_play_id == Some(self.key)
    }

    fn start_chron_key(&self) -> ChronKey {
        let first = self.session.plays.first().map(|p| &p.play.play);
        let at_ms = self.session.started_at_ms.or_else(|| first?.played_at_ms);
        let id = self
            .session
            .session_start_play_id
            .or_else(|| first.map(|p| p.play_id))
            .unwrap_or(self.key);
        chron_key(at_ms, id)
    }

    fn end_chron_key(&self) -> ChronKey {
        let last = self.session.plays.last().map(|p| &p.play.play);
        let at_ms = self
            .session
            .ended_at_ms
            .or_else(|| last?.played_at_ms)
            .or(self.session.started_at_ms);
        chron_key(at_ms, last.map_or(self.key, |p| p.play_id))
    }

    fn edge_cursor(&self, last: bool) -> Option<PlayCursor> {
        let p = if last {
            self.session.plays.last()?
        } else {
            self.session.plays.first()?
        };
        Some(PlayCursor {
            played_at_ms: p.play.play.played_at_ms,
            play_id: p.play.play.play_id,
        })
    }

    fn shares_play_with(&self, other: &Self) -> bool {
        self.same_identity(other)
            || other.session.plays.iter().any(|inc| {
                self.session
                    .plays
                    .iter()
                    .any(|p| p.play.play.play_id == inc.play.play.play_id)
            })
    }

    /// True only when `incoming` describes this session identically (same start,
    /// known play count, bounds, and overlapping plays) and `self` holds
    /// expanded plays or opened gaps worth preserving.
    fn matches_refresh(&self, incoming: &Self, metadata_changed: bool) -> bool {
        if metadata_changed
            || !self.same_identity(incoming)
            || self.session.play_count.is_none()
            || self.session.play_count != incoming.session.play_count
            || self.session.started_at_ms != incoming.session.started_at_ms
            || self.session.ended_at_ms != incoming.session.ended_at_ms
            || self.session.started_date != incoming.session.started_date
            || self.session.started_utc_offset_minutes
                != incoming.session.started_utc_offset_minutes
            || !(self.session.plays.len() > incoming.session.plays.len()
                || self.opened_before
                || self.opened_after)
        {
            return false;
        }
        let (Some(first), Some(last)) = (self.session.plays.first(), self.session.plays.last())
        else {
            return false;
        };
        let lo = chron_key(first.play.play.played_at_ms, first.play.play.play_id);
        let hi = chron_key(last.play.play.played_at_ms, last.play.play.play_id);
        let mut idx = 0usize;
        for inc in &incoming.session.plays {
            let k = chron_key(inc.play.play.played_at_ms, inc.play.play.play_id);
            if k < lo || k > hi {
                continue;
            }
            let Some(rel) = self.session.plays.get(idx..).and_then(|s| {
                s.iter().position(|p| {
                    p.play.play.play_id == inc.play.play.play_id
                        && p.play.play.played_at_ms == inc.play.play.played_at_ms
                })
            }) else {
                return false;
            };
            idx += rel + 1;
        }
        true
    }

    /// Date this session is filed under: the server's `started_date` whenever
    /// supplied, else `plays[0]` when `omitted_before == Some(0)`, else
    /// `started_at_ms` with `started_utc_offset_minutes`, falling back to the
    /// first returned play's local date when the start is beyond `MAX_SESSION_WALK`.
    pub(super) fn filed_date(&self) -> Option<CalendarDate> {
        if let Some(d) = self.start_date {
            return Some(d);
        }
        if let Some(d) = self
            .session
            .started_date
            .as_deref()
            .and_then(CalendarDate::parse_ymd)
        {
            return Some(d);
        }
        let first = self.session.plays.first().map(|p| &p.play.play);
        let first_date = first
            .and_then(|p| p.local_date.as_deref())
            .and_then(CalendarDate::parse_ymd);
        let start_off = self
            .session
            .started_utc_offset_minutes
            .or_else(|| first.and_then(|p| p.utc_offset_minutes));
        if self.session.omitted_before == Some(0) {
            return first_date.or_else(|| {
                let ms = self.session.started_at_ms?;
                local_date_from_ms(ms, start_off)
            });
        }
        if let Some(ms) = self.session.started_at_ms
            && let Some(d) = local_date_from_ms(ms, start_off)
        {
            return Some(d);
        }
        first_date
    }

    pub(super) fn last_date(&self) -> Option<CalendarDate> {
        let last = self.session.plays.last().map(|p| &p.play.play);
        let last_date = last
            .and_then(|p| p.local_date.as_deref())
            .and_then(CalendarDate::parse_ymd);
        if self.session.omitted_after == Some(0) {
            return last_date.or_else(|| {
                let ms = self.session.ended_at_ms?;
                local_date_from_ms(ms, last.and_then(|p| p.utc_offset_minutes))
            });
        }
        if let Some(ms) = self.session.ended_at_ms
            && let Some(d) = local_date_from_ms(ms, last.and_then(|p| p.utc_offset_minutes))
        {
            return Some(d);
        }
        last_date
    }

    pub(super) fn expand_anchor_play_id(&self) -> Option<PlayId> {
        self.session
            .session_start_play_id
            .or_else(|| self.session.plays.first().map(|p| p.play.play.play_id))
    }

    /// Exclusive boundary `PlayId` to pass as `beforePlayId` / `afterPlayId`
    /// when expanding `side`: prefers the server's `olderPlayId`/`newerPlayId`
    /// continuation anchor and otherwise uses the loaded edge play's ID.
    pub(super) fn expand_play_id(&self, side: MoreSide) -> Option<PlayId> {
        match side {
            MoreSide::Before => self
                .older_play_id
                .or_else(|| self.session.plays.first().map(|p| p.play.play.play_id)),
            MoreSide::After => self
                .newer_play_id
                .or_else(|| self.session.plays.last().map(|p| p.play.play.play_id)),
        }
    }

    pub(super) fn has_more(&self, side: MoreSide) -> bool {
        match side {
            MoreSide::Before => self.session.omitted_before != Some(0),
            MoreSide::After => self.session.omitted_after != Some(0),
        }
    }

    pub(super) fn is_opened(&self, side: MoreSide) -> bool {
        match side {
            MoreSide::Before => self.opened_before,
            MoreSide::After => self.opened_after,
        }
    }

    pub(super) fn expand_error_mut(&mut self, side: MoreSide) -> &mut Option<Problem> {
        match side {
            MoreSide::Before => &mut self.expand_before_error,
            MoreSide::After => &mut self.expand_after_error,
        }
    }

    /// Merges one server `history.session` page on `side`, adopting the
    /// server's own `olderPlayId`/`newerPlayId` and `omittedBefore`/`omittedAfter`
    /// directly. Drops late answers whose `sent_anchor` no longer matches the
    /// session's current boundary (e.g. after a trim) without mutating state.
    pub(super) fn apply_page(
        &mut self,
        side: MoreSide,
        sent_anchor: Option<PlayId>,
        page: HistorySessionPage,
    ) -> ApplyOutcome {
        if !self.has_more(side) || self.expand_play_id(side) != sent_anchor {
            return ApplyOutcome::Stale;
        }
        let returned_anchor = match side {
            MoreSide::Before => page.older_play_id,
            MoreSide::After => page.newer_play_id,
        };
        let existing: HashSet<PlayId> = self
            .session
            .plays
            .iter()
            .map(|p| p.play.play.play_id)
            .collect();
        let fresh: Vec<HistorySessionPlay> = page
            .plays
            .into_iter()
            .filter(|p| !existing.contains(&p.play.play.play_id))
            .collect();
        if returned_anchor.is_some() && (fresh.is_empty() || returned_anchor == sent_anchor) {
            return ApplyOutcome::NoProgress;
        }

        *self.expand_error_mut(side) = None;
        self.session.session_start_play_id = page
            .session_start_play_id
            .or(self.session.session_start_play_id);
        self.session.started_at_ms = page.started_at_ms.or(self.session.started_at_ms);
        self.session.started_date = page
            .started_date
            .or_else(|| self.session.started_date.take());
        self.session.started_utc_offset_minutes = page
            .started_utc_offset_minutes
            .or(self.session.started_utc_offset_minutes);
        if let Some(d) = self
            .session
            .started_date
            .as_deref()
            .and_then(CalendarDate::parse_ymd)
        {
            self.start_date = Some(d);
        }
        self.session.ended_at_ms = page.ended_at_ms.or(self.session.ended_at_ms);
        self.session.play_count = page.play_count.or(self.session.play_count);

        match side {
            MoreSide::Before => {
                if !fresh.is_empty() {
                    let mut combined = Vec::with_capacity(fresh.len() + self.session.plays.len());
                    combined.extend(fresh);
                    combined.append(&mut self.session.plays);
                    self.session.plays = combined;
                }
                self.older_play_id = page.older_play_id;
                self.session.omitted_before = if page.older_play_id.is_none() {
                    Some(0)
                } else {
                    page.omitted_before
                };
                if self.session.omitted_before == Some(0)
                    && let Some(first) = self.session.plays.first()
                {
                    self.start_date = self.start_date.or_else(|| {
                        first
                            .play
                            .play
                            .local_date
                            .as_deref()
                            .and_then(CalendarDate::parse_ymd)
                    });
                    self.session.started_at_ms =
                        self.session.started_at_ms.or(first.play.play.played_at_ms);
                }
            }
            MoreSide::After => {
                if !fresh.is_empty() {
                    self.session.plays.extend(fresh);
                }
                self.newer_play_id = page.newer_play_id;
                self.session.omitted_after = if page.newer_play_id.is_none() {
                    Some(0)
                } else {
                    page.omitted_after
                };
                if self.session.omitted_after == Some(0)
                    && let Some(last) = self.session.plays.last()
                {
                    self.session.ended_at_ms =
                        self.session.ended_at_ms.or(last.play.play.played_at_ms);
                }
            }
        }
        ApplyOutcome::Applied
    }

    pub(super) fn trim_front(&mut self, drop_count: usize) {
        if drop_count == 0 || drop_count >= self.session.plays.len() {
            return;
        }
        // Preserve the true session start date before evicting the first play.
        if self.start_date.is_none() && self.session.omitted_before == Some(0) {
            self.start_date = self.filed_date();
        }
        self.session.plays.drain(..drop_count);
        self.session.omitted_before = self
            .session
            .omitted_before
            .map(|n| n.saturating_add(drop_count as u64));
        self.older_play_id = None;
        self.opened_before = true;
    }

    pub(super) fn trim_back(&mut self, drop_count: usize) {
        if drop_count == 0 || drop_count >= self.session.plays.len() {
            return;
        }
        let keep = self.session.plays.len() - drop_count;
        self.session.plays.truncate(keep);
        self.session.omitted_after = self
            .session
            .omitted_after
            .map(|n| n.saturating_add(drop_count as u64));
        self.newer_play_id = None;
        self.opened_after = true;
    }

    pub(super) fn header_labels(&self, hour12: bool) -> (String, Option<String>) {
        let first_play = self.session.plays.first().map(|p| &p.play.play);
        let last_play = self.session.plays.last().map(|p| &p.play.play);
        let first_date = self.filed_date();
        let last_date = self.last_date();
        let overnight = first_date.is_some() && last_date.is_some() && first_date != last_date;

        let start_ms = self.session.started_at_ms.or_else(|| {
            (self.session.omitted_before == Some(0))
                .then(|| first_play.and_then(|p| p.played_at_ms))
                .flatten()
        });
        let end_ms = self.session.ended_at_ms.or_else(|| {
            (self.session.omitted_after == Some(0))
                .then(|| last_play.and_then(|p| p.played_at_ms))
                .flatten()
        });
        let start_off = self
            .session
            .started_utc_offset_minutes
            .or_else(|| first_play.and_then(|p| p.utc_offset_minutes));
        let end_off = last_play.and_then(|p| p.utc_offset_minutes);

        let fmt = |ms: i64, off: Option<i32>, date: Option<CalendarDate>| {
            let clock = format_local_time(ms, off, hour12)?;
            if overnight && let Some(d) = date {
                Some(format!("{}, {clock}", d.short_month_day()))
            } else {
                Some(clock)
            }
        };

        let start_s = start_ms.and_then(|ms| fmt(ms, start_off, first_date));
        let end_s = end_ms.and_then(|ms| fmt(ms, end_off, last_date));
        let times = match (start_s, end_s) {
            (Some(a), Some(b)) if a == b => a,
            (Some(a), Some(b)) => format!("{a} – {b}"),
            (Some(a), None) => format!("{a} – …"),
            (None, Some(b)) => format!("… – {b}"),
            (None, None) => "Undated".to_owned(),
        };
        let count = self.session.play_count.map(|n| plural(n, "play"));
        (times, count)
    }
}

#[derive(Clone, Debug)]
pub(super) struct FeedPage {
    pub sessions: Vec<FeedSession>,
    pub older: Option<PlayCursor>,
    pub newer: Option<PlayCursor>,
}

impl FeedPage {
    pub(super) fn play_count(&self) -> usize {
        self.sessions.iter().map(|s| s.session.plays.len()).sum()
    }
}

#[derive(Clone, Debug)]
pub(super) enum FeedItem {
    EdgeTopLoading,
    EdgeTopFailed(Problem),
    EdgeTopBeginning,
    DayHeading {
        date: CalendarDate,
        plays: Option<u64>,
        first_in_feed: bool,
    },
    EmptyDayNotice {
        date: CalendarDate,
    },
    SessionHeader {
        session_key: PlayId,
        date: Option<CalendarDate>,
        label: String,
        count: Option<String>,
    },
    MidnightDivider {
        date: CalendarDate,
    },
    MoreRow {
        session_key: PlayId,
        side: MoreSide,
        date: Option<CalendarDate>,
        omitted: Option<u64>,
        loading: bool,
        error: Option<Problem>,
    },
    PlayRow {
        loc: (usize, usize, usize),
        play_id: PlayId,
        date: Option<CalendarDate>,
        minute_fraction: Option<f32>,
    },
    EdgeBottomLoading,
    EdgeBottomFailed(Problem),
}

impl FeedItem {
    /// Deterministic pre-paint height in logical points for `narrow_chips` (`width < 535pt`).
    pub(super) fn height(&self, narrow_chips: bool) -> f32 {
        match self {
            Self::EdgeTopLoading | Self::EdgeBottomLoading => 48.,
            Self::EdgeTopFailed(_) | Self::EdgeBottomFailed(_) => 68.,
            Self::EdgeTopBeginning => 44.,
            Self::DayHeading { first_in_feed, .. } => {
                let top_gap = if *first_in_feed { 24. } else { 42. };
                let heading = if narrow_chips { 26. } else { 30. };
                top_gap + heading + 10.
            }
            Self::EmptyDayNotice { .. } => 52.,
            Self::SessionHeader { .. } => 48.,
            Self::MidnightDivider { .. } => 34.,
            Self::MoreRow { .. } => 38.,
            Self::PlayRow { .. } => 44.,
        }
    }

    pub(super) fn date(&self) -> Option<CalendarDate> {
        match *self {
            Self::DayHeading { date, .. }
            | Self::EmptyDayNotice { date }
            | Self::MidnightDivider { date } => Some(date),
            Self::SessionHeader { date, .. }
            | Self::MoreRow { date, .. }
            | Self::PlayRow { date, .. } => date,
            Self::EdgeTopLoading
            | Self::EdgeTopFailed(_)
            | Self::EdgeTopBeginning
            | Self::EdgeBottomLoading
            | Self::EdgeBottomFailed(_) => None,
        }
    }

    fn anchor_key(&self) -> Option<FeedAnchorKey> {
        match *self {
            Self::PlayRow { play_id, .. } => Some(FeedAnchorKey::Play(play_id)),
            Self::SessionHeader { session_key, .. } => Some(FeedAnchorKey::Session(session_key)),
            Self::DayHeading { date, .. } => Some(FeedAnchorKey::Day(date)),
            Self::EmptyDayNotice { date } => Some(FeedAnchorKey::EmptyDay(date)),
            _ => None,
        }
    }
}

/// Owned state for the History Day scroll.
pub(super) struct DayFeed {
    pub epoch: u64,
    pub what: HistoryWhat,
    pub target: Option<FeedTarget>,
    pub pages: VecDeque<FeedPage>,
    /// Set when landing on a date with zero sessions so the scroll stands on
    /// its heading & empty notice between the nearest older and newer sessions.
    pub empty_day: Option<CalendarDate>,
    /// Original empty landing date remembered across eviction so scrolling back
    /// to its neighbours restores the notice in place.
    pub landed_empty_day: Option<CalendarDate>,
    pub empty_older: Option<PlayCursor>,
    pub empty_newer: Option<PlayCursor>,
    pub items: Vec<FeedItem>,
    pub offsets: Vec<f32>,
    pub total_height: f32,
    pub narrow_layout: bool,
    pub settled: bool,
    pub initial: RiverFeed<()>,
    pub older_read: RiverFeed<PlayCursor>,
    pub newer_read: RiverFeed<PlayCursor>,
    pub refresh_read: RiverFeed<()>,
    pub expand_tasks: Vec<((PlayId, MoreSide), Task<()>)>,
    /// Window caps (overridable in tests so small fixtures exercise eviction).
    pub max_pages: usize,
    pub max_plays: usize,
    pub trim_guard: f32,
    pub expand_limit: u32,
}

impl Default for DayFeed {
    fn default() -> Self {
        Self {
            epoch: 0,
            what: HistoryWhat::All,
            target: None,
            pages: VecDeque::new(),
            empty_day: None,
            landed_empty_day: None,
            empty_older: None,
            empty_newer: None,
            items: Vec::new(),
            offsets: vec![0.],
            total_height: 0.,
            narrow_layout: false,
            settled: false,
            initial: RiverFeed::default(),
            older_read: RiverFeed::default(),
            newer_read: RiverFeed::default(),
            refresh_read: RiverFeed::default(),
            expand_tasks: Vec::new(),
            max_pages: MAX_FEED_PAGES,
            max_plays: MAX_FEED_PLAYS,
            trim_guard: TRIM_GUARD,
            expand_limit: SESSION_EXPAND_LIMIT,
        }
    }
}

impl DayFeed {
    pub(super) fn is_reading(&self) -> bool {
        self.initial.is_reading()
            || self.older_read.is_reading()
            || self.newer_read.is_reading()
            || self.refresh_read.is_reading()
            || !self.expand_tasks.is_empty()
    }

    pub(super) fn is_expanding(&self, session_key: PlayId, side: MoreSide) -> bool {
        self.expand_tasks
            .iter()
            .any(|((k, s), _)| *k == session_key && *s == side)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.empty_day.is_none()
    }

    pub(super) fn total_plays(&self) -> usize {
        self.pages.iter().map(FeedPage::play_count).sum()
    }

    pub(super) fn older_cursor(&self) -> Option<PlayCursor> {
        self.pages.front().map_or(self.empty_older, |p| p.older)
    }

    pub(super) fn newer_cursor(&self) -> Option<PlayCursor> {
        self.pages.back().map_or(self.empty_newer, |p| p.newer)
    }

    pub(super) fn cancel_reads(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.initial.cancel();
        self.older_read.cancel();
        self.newer_read.cancel();
        self.refresh_read.cancel();
        self.expand_tasks.clear();
        for page in &mut self.pages {
            for session in &mut page.sessions {
                if let Some(problem) = &mut session.expand_before_error {
                    problem.retrying = false;
                }
                if let Some(problem) = &mut session.expand_after_error {
                    problem.retrying = false;
                }
            }
        }
    }

    pub(super) fn reset(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.target = None;
        self.pages.clear();
        self.empty_day = None;
        self.landed_empty_day = None;
        self.empty_older = None;
        self.empty_newer = None;
        self.items.clear();
        self.offsets = vec![0.];
        self.total_height = 0.;
        self.settled = false;
        self.initial.reset();
        self.older_read.reset();
        self.newer_read.reset();
        self.refresh_read.reset();
        self.expand_tasks.clear();
    }

    pub(super) fn has_session(&self, candidate: &FeedSession) -> bool {
        self.pages
            .iter()
            .any(|p| p.sessions.iter().any(|s| s.same_identity(candidate)))
    }

    pub(super) fn session_mut(&mut self, key: PlayId) -> Option<&mut FeedSession> {
        self.pages
            .iter_mut()
            .flat_map(|p| p.sessions.iter_mut())
            .find(|s| s.key == key)
    }

    pub(super) fn session(&self, key: PlayId) -> Option<&FeedSession> {
        self.pages
            .iter()
            .flat_map(|p| p.sessions.iter())
            .find(|s| s.key == key)
    }

    pub(super) fn session_by_key_or_start(&self, key: PlayId) -> Option<&FeedSession> {
        self.pages
            .iter()
            .flat_map(|p| p.sessions.iter())
            .find(|s| s.key == key || s.session.session_start_play_id == Some(key))
    }

    pub(super) fn play_at(&self, loc: (usize, usize, usize)) -> Option<&HistorySessionPlay> {
        self.pages
            .get(loc.0)?
            .sessions
            .get(loc.1)?
            .session
            .plays
            .get(loc.2)
    }

    /// Replaces the range covered by one `history.sessions` refresh answer with
    /// the server's version, keeping a loaded session only when the answer
    /// describes it identically and dropping any loaded session inside the
    /// covered range that the server no longer returns.
    pub(super) fn apply_refresh_page(
        &mut self,
        query: RefreshQuery,
        incoming: Vec<FeedSession>,
        older: Option<PlayCursor>,
        newer: Option<PlayCursor>,
        metadata_changed: bool,
        fallback_date: CalendarDate,
    ) -> RefreshOutcome {
        let cur_key = |c: PlayCursor| chron_key(c.played_at_ms, c.play_id);
        if self.pages.is_empty() {
            self.set_initial_page(FeedTarget::Date(fallback_date), incoming, older, newer);
            return RefreshOutcome {
                disjoint: false,
                has_before: false,
                has_after: false,
            };
        }

        let lo = older.and_then(|c| match query {
            RefreshQuery::After(q) => Some((cur_key(q), false)),
            _ => incoming
                .first()
                .map(|f| (f.start_chron_key(), true))
                .or(Some((cur_key(c), false))),
        });
        let hi = newer.and_then(|c| match query {
            RefreshQuery::Before(q) => Some((cur_key(q), false)),
            _ => incoming
                .last()
                .map(|l| (l.end_chron_key(), true))
                .or(Some((cur_key(c), false))),
        });
        let before = |s: &FeedSession| {
            lo.is_some_and(|(k, inc)| {
                if inc {
                    s.end_chron_key() < k
                } else {
                    s.end_chron_key() <= k
                }
            })
        };
        let after = |s: &FeedSession| {
            hi.is_some_and(|(k, inc)| {
                if inc {
                    s.start_chron_key() > k
                } else {
                    s.start_chron_key() >= k
                }
            })
        };
        let shares = |s: &FeedSession| incoming.iter().any(|i| s.shares_play_with(i));
        let in_window = |s: &FeedSession| shares(s) || (!before(s) && !after(s));

        if (lo.is_some() || hi.is_some())
            && !matches!(query, RefreshQuery::Before(_) | RefreshQuery::After(_))
            && !self
                .pages
                .iter()
                .flat_map(|p| p.sessions.iter())
                .any(in_window)
        {
            return RefreshOutcome {
                disjoint: true,
                has_before: false,
                has_after: false,
            };
        }

        let (mut before_pages, mut in_range, mut after_pages) =
            (Vec::new(), Vec::new(), Vec::new());
        for page in std::mem::take(&mut self.pages) {
            let (mut b_ses, mut a_ses) = (Vec::new(), Vec::new());
            for s in page.sessions {
                if in_window(&s) {
                    in_range.push(s);
                } else if before(&s) {
                    b_ses.push(s);
                } else {
                    a_ses.push(s);
                }
            }
            if !b_ses.is_empty() {
                before_pages.push(FeedPage {
                    older: page.older,
                    newer: b_ses.last().and_then(|s| s.edge_cursor(true)),
                    sessions: b_ses,
                });
            }
            if !a_ses.is_empty() {
                after_pages.push(FeedPage {
                    older: a_ses.first().and_then(|s| s.edge_cursor(false)),
                    newer: page.newer,
                    sessions: a_ses,
                });
            }
        }

        let mut kept_keys = HashSet::new();
        let replacement: Vec<FeedSession> = incoming
            .into_iter()
            .map(|inc| {
                if let Some(pos) = in_range
                    .iter()
                    .position(|ex| ex.matches_refresh(&inc, metadata_changed))
                {
                    let kept = in_range.remove(pos);
                    kept_keys.insert(kept.key);
                    kept
                } else {
                    inc
                }
            })
            .collect();
        self.expand_tasks.retain(|((k, _), _)| {
            kept_keys.contains(k)
                || before_pages
                    .iter()
                    .chain(after_pages.iter())
                    .any(|p| p.sessions.iter().any(|s| s.key == *k))
        });

        let (has_before, has_after) = (!before_pages.is_empty(), !after_pages.is_empty());
        if replacement.is_empty() {
            if !has_after && let Some(p) = before_pages.last_mut() {
                p.newer = newer;
            }
            if !has_before && let Some(p) = after_pages.first_mut() {
                p.older = older;
            }
        }
        self.pages.extend(before_pages);
        if !replacement.is_empty() {
            self.pages.push_back(FeedPage {
                sessions: replacement,
                older,
                newer,
            });
        }
        self.pages.extend(after_pages);

        if self.pages.is_empty() {
            self.empty_day = Some(fallback_date);
            self.empty_older = older;
            self.empty_newer = newer;
        } else if let Some(empty) = self.empty_day
            && self
                .pages
                .iter()
                .flat_map(|p| p.sessions.iter())
                .any(|s| s.filed_date() == Some(empty))
        {
            self.empty_day = None;
            self.landed_empty_day = None;
        }
        RefreshOutcome {
            disjoint: false,
            has_before,
            has_after,
        }
    }

    /// Drops unrefreshed pages beyond `cursor` on `dir` if a multi-page refresh
    /// hits its page cap, preserving the server boundary cursor.
    pub(super) fn drop_beyond_cursor(&mut self, dir: FeedDir, cursor: PlayCursor) {
        let bound = chron_key(cursor.played_at_ms, cursor.play_id);
        let mut kept = VecDeque::new();
        for mut page in std::mem::take(&mut self.pages) {
            page.sessions.retain(|s| match dir {
                FeedDir::Older => s.end_chron_key() >= bound,
                FeedDir::Newer => s.start_chron_key() <= bound,
            });
            if !page.sessions.is_empty() {
                kept.push_back(page);
            }
        }
        match dir {
            FeedDir::Older => {
                if let Some(p) = kept.front_mut() {
                    p.older = Some(cursor);
                }
            }
            FeedDir::Newer => {
                if let Some(p) = kept.back_mut() {
                    p.newer = Some(cursor);
                }
            }
        }
        self.pages = kept;
    }

    /// Picks the next unexpanded session gap to probe when an initial landing
    /// or post-refresh target is missing. For `AroundPlay`, probes only the
    /// target session and chooses the gap by the play's timestamp.
    pub(super) fn seek_gap_for(&self, target: &FeedTarget) -> Option<(PlayId, MoreSide)> {
        match *target {
            FeedTarget::Date(date) => self
                .pages
                .iter()
                .flat_map(|p| p.sessions.iter())
                .rfind(|fs| {
                    fs.has_more(MoreSide::After)
                        && fs.filed_date().is_none_or(|filed| filed <= date)
                })
                .map(|fs| (fs.key, MoreSide::After)),
            FeedTarget::AroundPlay {
                play_id,
                session_key,
                anchor_ms,
                ..
            } => {
                let target_key = anchor_ms.map(|ms| chron_key(Some(ms), play_id));
                let fs = session_key
                    .and_then(|sk| self.session_by_key_or_start(sk))
                    .or_else(|| {
                        let tk = target_key?;
                        self.pages
                            .iter()
                            .flat_map(|p| p.sessions.iter())
                            .find(|s| s.start_chron_key() <= tk && tk <= s.end_chron_key())
                    })?;
                if let Some(tk) = target_key {
                    let first = fs
                        .session
                        .plays
                        .first()
                        .map(|p| chron_key(p.play.play.played_at_ms, p.play.play.play_id));
                    let last = fs
                        .session
                        .plays
                        .last()
                        .map(|p| chron_key(p.play.play.played_at_ms, p.play.play.play_id));
                    if first.is_some_and(|fk| tk < fk) {
                        return fs
                            .has_more(MoreSide::Before)
                            .then_some((fs.key, MoreSide::Before));
                    }
                    if last.is_some_and(|lk| tk > lk) {
                        return fs
                            .has_more(MoreSide::After)
                            .then_some((fs.key, MoreSide::After));
                    }
                    return None;
                }
                [MoreSide::After, MoreSide::Before]
                    .into_iter()
                    .find(|&side| fs.has_more(side))
                    .map(|side| (fs.key, side))
            }
        }
    }

    pub(super) fn set_initial_page(
        &mut self,
        target: FeedTarget,
        sessions: Vec<FeedSession>,
        older: Option<PlayCursor>,
        newer: Option<PlayCursor>,
    ) {
        self.pages.clear();
        self.older_read.reset();
        self.newer_read.reset();
        self.expand_tasks.clear();
        if sessions.is_empty() {
            self.empty_day = Some(target.date());
            self.landed_empty_day = Some(target.date());
            self.empty_older = older;
            self.empty_newer = newer;
        } else {
            self.empty_day = None;
            self.landed_empty_day = None;
            self.empty_older = None;
            self.empty_newer = None;
            self.pages.push_back(FeedPage {
                sessions,
                older,
                newer,
            });
        }
    }

    pub(super) fn insert_edge_page(
        &mut self,
        dir: FeedDir,
        sessions: Vec<FeedSession>,
        older: Option<PlayCursor>,
        newer: Option<PlayCursor>,
    ) {
        let deduped: Vec<FeedSession> = sessions
            .into_iter()
            .filter(|s| !self.has_session(s))
            .collect();
        let was_empty = self.pages.is_empty();
        match dir {
            FeedDir::Older => {
                if deduped.is_empty() {
                    if let Some(front) = self.pages.front_mut() {
                        front.older = older;
                    } else {
                        self.empty_older = older;
                    }
                } else {
                    let kept_newer = if was_empty {
                        self.empty_newer.take()
                    } else {
                        newer
                    };
                    self.empty_older = None;
                    self.pages.push_front(FeedPage {
                        sessions: deduped,
                        older,
                        newer: kept_newer,
                    });
                }
            }
            FeedDir::Newer => {
                if deduped.is_empty() {
                    if let Some(back) = self.pages.back_mut() {
                        back.newer = newer;
                    } else {
                        self.empty_newer = newer;
                    }
                } else {
                    let kept_older = if was_empty {
                        self.empty_older.take()
                    } else {
                        older
                    };
                    self.empty_newer = None;
                    self.pages.push_back(FeedPage {
                        sessions: deduped,
                        older: kept_older,
                        newer,
                    });
                }
            }
        }
        self.restore_empty_day_if_covered();
    }

    fn restore_empty_day_if_covered(&mut self) {
        if self.empty_day.is_some() {
            return;
        }
        let Some(empty) = self.landed_empty_day else {
            return;
        };
        let first_date = self
            .pages
            .front()
            .and_then(|p| p.sessions.first())
            .and_then(FeedSession::filed_date);
        let last_date = self
            .pages
            .back()
            .and_then(|p| p.sessions.last())
            .and_then(FeedSession::filed_date);
        let older_covered = self.older_cursor().is_none() || first_date.is_some_and(|d| d < empty);
        let newer_covered = self.newer_cursor().is_none() || last_date.is_some_and(|d| d > empty);
        if older_covered && newer_covered {
            self.empty_day = Some(empty);
        }
    }

    /// Rebuilds the flat virtualized item list and cumulative Y-offset table.
    pub(super) fn rebuild_layout(
        &mut self,
        narrow_chips: bool,
        hour12: bool,
        day_plays: impl Fn(CalendarDate) -> Option<u64>,
    ) {
        self.narrow_layout = narrow_chips;
        let mut items = Vec::new();

        if !self.is_empty() {
            if self.older_read.is_reading() {
                items.push(FeedItem::EdgeTopLoading);
            } else if let Some(cursor) = self.older_cursor()
                && let Some(problem) = self.older_read.problem_for(&cursor)
            {
                items.push(FeedItem::EdgeTopFailed(problem.clone()));
            } else if self.older_cursor().is_none() {
                items.push(FeedItem::EdgeTopBeginning);
            }
        }

        let mut last_heading_date: Option<CalendarDate> = None;
        let mut placed_empty = false;
        let mut first_heading = true;

        for (page_idx, page) in self.pages.iter().enumerate() {
            for (ses_idx, fs) in page.sessions.iter().enumerate() {
                let filed = fs.filed_date();
                if let Some(d) = filed {
                    if let Some(empty) = self.empty_day
                        && !placed_empty
                        && d > empty
                    {
                        items.push(FeedItem::DayHeading {
                            date: empty,
                            plays: Some(0),
                            first_in_feed: first_heading,
                        });
                        items.push(FeedItem::EmptyDayNotice { date: empty });
                        first_heading = false;
                        placed_empty = true;
                        last_heading_date = Some(empty);
                    }
                    if last_heading_date != Some(d) {
                        items.push(FeedItem::DayHeading {
                            date: d,
                            plays: day_plays(d),
                            first_in_feed: first_heading,
                        });
                        first_heading = false;
                        last_heading_date = Some(d);
                    }
                }

                let (label, count) = fs.header_labels(hour12);
                items.push(FeedItem::SessionHeader {
                    session_key: fs.key,
                    date: filed,
                    label,
                    count,
                });

                if fs.session.omitted_before != Some(0) {
                    items.push(FeedItem::MoreRow {
                        session_key: fs.key,
                        side: MoreSide::Before,
                        date: filed,
                        omitted: fs.session.omitted_before,
                        loading: self.is_expanding(fs.key, MoreSide::Before),
                        error: fs.expand_before_error.clone(),
                    });
                }

                let mut prev_play_date = filed;
                for (row_idx, play) in fs.session.plays.iter().enumerate() {
                    let play_date = play
                        .play
                        .play
                        .local_date
                        .as_deref()
                        .and_then(CalendarDate::parse_ymd);
                    if let Some(pd) = play_date
                        && prev_play_date.is_some_and(|prev| pd > prev)
                    {
                        items.push(FeedItem::MidnightDivider { date: pd });
                        prev_play_date = Some(pd);
                    }
                    let frac = play.play.play.played_at_ms.and_then(|ms| {
                        local_minute_fraction(ms, play.play.play.utc_offset_minutes)
                    });
                    items.push(FeedItem::PlayRow {
                        loc: (page_idx, ses_idx, row_idx),
                        play_id: play.play.play.play_id,
                        date: play_date.or(prev_play_date),
                        minute_fraction: frac,
                    });
                }

                if fs.session.omitted_after != Some(0) {
                    items.push(FeedItem::MoreRow {
                        session_key: fs.key,
                        side: MoreSide::After,
                        date: prev_play_date.or(filed),
                        omitted: fs.session.omitted_after,
                        loading: self.is_expanding(fs.key, MoreSide::After),
                        error: fs.expand_after_error.clone(),
                    });
                }
            }
        }

        if let Some(empty) = self.empty_day
            && !placed_empty
        {
            items.push(FeedItem::DayHeading {
                date: empty,
                plays: Some(0),
                first_in_feed: first_heading,
            });
            items.push(FeedItem::EmptyDayNotice { date: empty });
        }

        if !self.is_empty() {
            if self.newer_read.is_reading() {
                items.push(FeedItem::EdgeBottomLoading);
            } else if let Some(cursor) = self.newer_cursor()
                && let Some(problem) = self.newer_read.problem_for(&cursor)
            {
                items.push(FeedItem::EdgeBottomFailed(problem.clone()));
            }
        }

        let mut offsets = Vec::with_capacity(items.len() + 1);
        let mut y = 0.0f32;
        offsets.push(y);
        for item in &items {
            y += item.height(narrow_chips);
            offsets.push(y);
        }
        self.items = items;
        self.offsets = offsets;
        self.total_height = y;
    }

    /// Returns the index of the first item whose bottom extends past `y`.
    fn first_visible_index(&self, y: f32) -> usize {
        if self.items.is_empty() {
            return 0;
        }
        // `offsets[i + 1]` is the bottom of `items[i]`.
        let mut lo = 0usize;
        let mut hi = self.items.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let bottom = self
                .offsets
                .get(mid + 1)
                .copied()
                .unwrap_or(self.total_height);
            if bottom <= y {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo.min(self.items.len().saturating_sub(1))
    }

    /// Range of `self.items` overlapping
    /// `[scroll_top - overscan, scroll_top + viewport + overscan]`.
    pub(super) fn visible_range(
        &self,
        scroll_top: f32,
        viewport: f32,
        overscan: f32,
    ) -> Range<usize> {
        if self.items.is_empty() {
            return 0..0;
        }
        let start_y = (scroll_top - overscan).max(0.);
        let end_y = scroll_top + viewport + overscan;
        let start = self.first_visible_index(start_y);
        let mut end = start;
        while end < self.items.len() {
            let top = self.offsets.get(end).copied().unwrap_or(self.total_height);
            if top > end_y {
                break;
            }
            end += 1;
        }
        start..end
    }

    /// Captures the topmost visible play (or else heading/session) relative to `scroll_top`.
    pub(super) fn capture_anchor(&self, scroll_top: f32) -> Option<FeedAnchor> {
        if self.items.is_empty() {
            return None;
        }
        let start = self.first_visible_index(scroll_top);
        let mut fallback: Option<FeedAnchor> = None;
        for idx in start..self.items.len() {
            let Some(item) = self.items.get(idx) else {
                break;
            };
            let top = self.offsets.get(idx).copied().unwrap_or(0.);
            if let FeedItem::PlayRow { loc, play_id, .. } = *item {
                let session_key = self
                    .pages
                    .get(loc.0)
                    .and_then(|p| p.sessions.get(loc.1))
                    .map(|s| s.key);
                let play_ms = self.play_at(loc).and_then(|p| p.play.play.played_at_ms);
                return Some(FeedAnchor {
                    key: FeedAnchorKey::Play(play_id),
                    session_key,
                    play_ms,
                    offset: top - scroll_top,
                });
            }
            if fallback.is_none()
                && let Some(key) = item.anchor_key()
            {
                let session_key = match key {
                    FeedAnchorKey::Session(sk) => Some(sk),
                    _ => None,
                };
                fallback = Some(FeedAnchor {
                    key,
                    session_key,
                    play_ms: None,
                    offset: top - scroll_top,
                });
            }
            if top - scroll_top > 320. {
                break;
            }
        }
        fallback
    }

    /// Top feed-local offset of an anchor key, if present in the loaded window.
    pub(super) fn offset_of(&self, key: &FeedAnchorKey) -> Option<f32> {
        self.items
            .iter()
            .enumerate()
            .find(|(_, item)| item.anchor_key().as_ref() == Some(key))
            .and_then(|(idx, _)| self.offsets.get(idx).copied())
    }

    /// Best landing offset for `date`: prefers `DayHeading(date)`, or else a
    /// `MidnightDivider(date)` / first `PlayRow` on `date` (when an overnight
    /// session is the only session touching `date`), or `EmptyDayNotice(date)`.
    pub(super) fn landing_offset_for_date(&self, date: CalendarDate) -> Option<f32> {
        if let Some(y) = self.offset_of(&FeedAnchorKey::Day(date)) {
            return Some(y);
        }
        for (idx, item) in self.items.iter().enumerate() {
            match *item {
                FeedItem::MidnightDivider { date: d } if d == date => {
                    return self.offsets.get(idx).copied();
                }
                FeedItem::PlayRow { date: Some(d), .. } if d == date => {
                    return self.offsets.get(idx).copied();
                }
                _ => {}
            }
        }
        None
    }

    /// Active calendar date and playhead fraction (`0.0..=1.0`) at the reading line.
    pub(super) fn reading_state(&self, scroll_top: f32) -> (Option<CalendarDate>, Option<f32>) {
        if self.items.is_empty() {
            return (None, None);
        }
        let line = scroll_top + READING_LINE_OFFSET;
        let idx = self.first_visible_index(line);
        let mut date = self.items.get(idx).and_then(FeedItem::date);
        if date.is_none() {
            for back in (0..idx).rev() {
                if let Some(d) = self.items.get(back).and_then(FeedItem::date) {
                    date = Some(d);
                    break;
                }
            }
        }
        if date.is_none() {
            for fwd in idx..self.items.len() {
                if let Some(d) = self.items.get(fwd).and_then(FeedItem::date) {
                    date = Some(d);
                    break;
                }
            }
        }
        let mut frac = None;
        for scan in idx..self.items.len().min(idx + 8) {
            if let Some(FeedItem::PlayRow {
                date: play_date,
                minute_fraction,
                ..
            }) = self.items.get(scan)
                && *play_date == date
                && minute_fraction.is_some()
            {
                frac = *minute_fraction;
                break;
            }
        }
        (date, frac)
    }

    fn item_page(&self, item: &FeedItem) -> Option<usize> {
        match *item {
            FeedItem::PlayRow { loc, .. } => Some(loc.0),
            FeedItem::SessionHeader { session_key, .. } | FeedItem::MoreRow { session_key, .. } => {
                self.pages
                    .iter()
                    .position(|p| p.sessions.iter().any(|s| s.key == session_key))
            }
            _ => None,
        }
    }

    fn page_at_index(&self, idx: usize) -> Option<usize> {
        if let Some(item) = self.items.get(idx)
            && let Some(page) = self.item_page(item)
        {
            return Some(page);
        }
        // Headings, dividers, and top chrome belong to the session that follows
        // them; scan forward first so a DayHeading + SessionHeader resolves to
        // its own page rather than the previous page's trailing play.
        self.items
            .iter()
            .skip(idx.saturating_add(1))
            .find_map(|item| self.item_page(item))
            .or_else(|| {
                self.items
                    .iter()
                    .take(idx)
                    .rev()
                    .find_map(|item| self.item_page(item))
            })
    }

    /// Evicts distant pages and, when an expanded session still exceeds
    /// `max_plays`, trims plays from the distant end of oversized sessions
    /// outside `scroll_top ± trim_guard` so `total_plays()` stays bounded.
    /// Keeps at least one neighbouring page on each side of the anchor page.
    pub(super) fn trim_distant(&mut self, scroll_top: f32, viewport: f32) -> bool {
        if self.pages.len() <= self.max_pages && self.total_plays() <= self.max_plays {
            return false;
        }
        let mut trimmed = false;
        let mut front_dropped = 0usize;
        let empty_bounds = self.empty_day_vertical_bounds();

        if self.pages.len() > 3 {
            let page_bounds = self.page_vertical_bounds();
            let anchor_idx = self.first_visible_index(scroll_top + READING_LINE_OFFSET);
            let anchor_page = self
                .page_at_index(anchor_idx)
                .unwrap_or(self.pages.len() / 2);

            let mut back_dropped = 0usize;

            while self.pages.len() > 3
                && (self.pages.len() > self.max_pages || self.total_plays() > self.max_plays)
            {
                let cur_anchor = anchor_page.saturating_sub(front_dropped);
                let can_drop_front = cur_anchor > 1
                    && page_bounds
                        .get(front_dropped)
                        .is_some_and(|&(_, bottom)| bottom < scroll_top - self.trim_guard);
                let orig_back = page_bounds.len().saturating_sub(1 + back_dropped);
                let can_drop_back = cur_anchor + 2 < self.pages.len()
                    && page_bounds
                        .get(orig_back)
                        .is_some_and(|&(top, _)| top > scroll_top + viewport + self.trim_guard);

                let drop_front = match (can_drop_front, can_drop_back) {
                    (true, true) => cur_anchor >= self.pages.len().saturating_sub(1 + cur_anchor),
                    (true, false) => true,
                    (false, true) => false,
                    (false, false) => break,
                };
                if drop_front {
                    self.pages.pop_front();
                    self.older_read.reset();
                    front_dropped += 1;
                } else {
                    self.pages.pop_back();
                    self.newer_read.reset();
                    back_dropped += 1;
                }
                trimmed = true;
            }
            if trimmed {
                self.evict_empty_day_if_distant(empty_bounds, scroll_top, viewport);
            }
        }

        if self.total_plays() > self.max_plays
            && self.trim_oversized_sessions(scroll_top, viewport, front_dropped)
        {
            trimmed = true;
        }
        trimmed
    }

    fn evict_empty_day_if_distant(
        &mut self,
        empty_bounds: Option<(f32, f32)>,
        scroll_top: f32,
        viewport: f32,
    ) {
        let Some(empty) = self.empty_day else { return };
        let Some((top, bottom)) = empty_bounds else {
            return;
        };
        let first_date = self
            .pages
            .front()
            .and_then(|p| p.sessions.first())
            .and_then(FeedSession::filed_date);
        let last_date = self
            .pages
            .back()
            .and_then(|p| p.sessions.last())
            .and_then(FeedSession::filed_date);
        let dropped_above =
            bottom < scroll_top - self.trim_guard && first_date.is_some_and(|d| empty < d);
        let dropped_below =
            top > scroll_top + viewport + self.trim_guard && last_date.is_some_and(|d| empty > d);
        if dropped_above || dropped_below {
            self.empty_day = None;
        }
    }

    fn empty_day_vertical_bounds(&self) -> Option<(f32, f32)> {
        let empty = self.empty_day?;
        let mut bounds: Option<(f32, f32)> = None;
        for (idx, item) in self.items.iter().enumerate() {
            let matches = matches!(
                *item,
                FeedItem::DayHeading { date, .. } | FeedItem::EmptyDayNotice { date }
                    if date == empty
            );
            if matches {
                let top = self.offsets.get(idx).copied().unwrap_or(0.);
                let bottom = self.offsets.get(idx + 1).copied().unwrap_or(top);
                bounds = Some(match bounds {
                    Some((a, b)) => (a.min(top), b.max(bottom)),
                    None => (top, bottom),
                });
            }
        }
        bounds
    }

    fn trim_oversized_sessions(
        &mut self,
        scroll_top: f32,
        viewport: f32,
        front_dropped: usize,
    ) -> bool {
        let guard_top = scroll_top - self.trim_guard;
        let guard_bottom = scroll_top + viewport + self.trim_guard;
        let mut front_avail: Vec<Vec<usize>> = self
            .pages
            .iter()
            .map(|p| vec![0usize; p.sessions.len()])
            .collect();
        let mut back_avail: Vec<Vec<usize>> = self
            .pages
            .iter()
            .map(|p| vec![0usize; p.sessions.len()])
            .collect();
        for (idx, item) in self.items.iter().enumerate() {
            let FeedItem::PlayRow { loc, .. } = *item else {
                continue;
            };
            let Some(p_idx) = loc.0.checked_sub(front_dropped) else {
                continue;
            };
            let top = self.offsets.get(idx).copied().unwrap_or(0.);
            let bottom = self.offsets.get(idx + 1).copied().unwrap_or(top);
            if bottom < guard_top
                && let Some(slot) = front_avail.get_mut(p_idx).and_then(|s| s.get_mut(loc.1))
            {
                *slot += 1;
            } else if top > guard_bottom
                && let Some(slot) = back_avail.get_mut(p_idx).and_then(|s| s.get_mut(loc.1))
            {
                *slot += 1;
            }
        }

        let mut trimmed = false;
        while self.total_plays() > self.max_plays {
            let need = self.total_plays() - self.max_plays;
            let mut best: Option<(usize, usize, MoreSide, usize)> = None;
            for (p_idx, page) in self.pages.iter().enumerate() {
                for (s_idx, ses) in page.sessions.iter().enumerate() {
                    let max_drop = ses.session.plays.len().saturating_sub(1);
                    let f = front_avail
                        .get(p_idx)
                        .and_then(|r| r.get(s_idx))
                        .copied()
                        .unwrap_or(0)
                        .min(max_drop);
                    let b = back_avail
                        .get(p_idx)
                        .and_then(|r| r.get(s_idx))
                        .copied()
                        .unwrap_or(0)
                        .min(max_drop);
                    let (side, avail) = if f >= b {
                        (MoreSide::Before, f)
                    } else {
                        (MoreSide::After, b)
                    };
                    if avail > 0 && best.is_none_or(|(_, _, _, cur)| avail > cur) {
                        best = Some((p_idx, s_idx, side, avail));
                    }
                }
            }
            let Some((p_idx, s_idx, side, avail)) = best else {
                break;
            };
            let drop_n = need.min(avail);
            if let Some(ses) = self
                .pages
                .get_mut(p_idx)
                .and_then(|p| p.sessions.get_mut(s_idx))
            {
                match side {
                    MoreSide::Before => {
                        ses.trim_front(drop_n);
                        if let Some(slot) =
                            front_avail.get_mut(p_idx).and_then(|r| r.get_mut(s_idx))
                        {
                            *slot = slot.saturating_sub(drop_n);
                        }
                    }
                    MoreSide::After => {
                        ses.trim_back(drop_n);
                        if let Some(slot) = back_avail.get_mut(p_idx).and_then(|r| r.get_mut(s_idx))
                        {
                            *slot = slot.saturating_sub(drop_n);
                        }
                    }
                }
                trimmed = true;
            } else {
                break;
            }
        }
        trimmed
    }

    fn page_vertical_bounds(&self) -> Vec<(f32, f32)> {
        let mut bounds = vec![(f32::INFINITY, 0.0f32); self.pages.len()];
        for (idx, item) in self.items.iter().enumerate() {
            if let FeedItem::PlayRow { loc, .. } = *item
                && let Some(slot) = bounds.get_mut(loc.0)
            {
                let top = self.offsets.get(idx).copied().unwrap_or(0.);
                let bottom = self.offsets.get(idx + 1).copied().unwrap_or(top);
                slot.0 = slot.0.min(top);
                slot.1 = slot.1.max(bottom);
            }
        }
        bounds
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use ritornel_contract::{HistoryPlay, Id, Play, PlayOutcome, PlayedTrack};

    use super::*;

    fn pid(seed: u8) -> PlayId {
        Id::from_bytes([seed; 16]).into()
    }

    fn mk_play(
        seed: u8,
        date: &str,
        hour: u32,
        minute: u32,
        session_start: bool,
    ) -> HistorySessionPlay {
        let d = CalendarDate::parse_ymd(date).unwrap();
        let ms = jiff::tz::Offset::UTC
            .to_timestamp(
                jiff::civil::date(d.year as i16, d.month.number() as i8, d.day() as i8).at(
                    hour as i8,
                    minute as i8,
                    0,
                    0,
                ),
            )
            .unwrap()
            .as_millisecond();
        let id = Id::from_bytes([seed; 16]).into();
        HistorySessionPlay {
            play: HistoryPlay {
                play: Play {
                    play_id: id,
                    played_at_ms: Some(ms),
                    local_date: Some(date.to_owned()),
                    local_hour: Some(hour),
                    zone_name: Some("UTC".into()),
                    utc_offset_minutes: Some(0),
                    clock_basis: "server_wall".into(),
                    track: PlayedTrack {
                        track_id: None,
                        recording_id: None,
                        title: Some(format!("Song {seed}")),
                        artist: Some("Alder".into()),
                        album: Some("Cairn".into()),
                        song_subject: None,
                        artist_subject: None,
                        album_subject: None,
                        image_id: None,
                        dominant_color: None,
                    },
                    played_ms: Some(180_000),
                    duration_ms: Some(180_000),
                    outcome: PlayOutcome::Listened,
                    counts: true,
                    excluded: false,
                    captures: Vec::new(),
                },
                session_start,
                session_start_play_id: Some(id),
                first_song_play: false,
                first_artist_play: false,
            },
            position: Some(0),
            omitted_before: None,
            matched: None,
        }
    }

    fn mk_session(
        plays: Vec<HistorySessionPlay>,
        omitted_before: Option<u64>,
        omitted_after: Option<u64>,
    ) -> FeedSession {
        let start_id = plays.first().map(|p| p.play.play.play_id);
        let start_ms = plays.first().and_then(|p| p.play.play.played_at_ms);
        let end_ms = plays.last().and_then(|p| p.play.play.played_at_ms);
        let play_count = match (omitted_before, omitted_after) {
            (Some(a), Some(b)) => Some(a + plays.len() as u64 + b),
            _ => None,
        };
        FeedSession::from_wire(HistorySession {
            session_start_play_id: start_id,
            play_count,
            matched_count: None,
            started_at_ms: start_ms,
            started_date: None,
            started_utc_offset_minutes: None,
            ended_at_ms: end_ms,
            omitted_before,
            omitted_after,
            plays,
        })
        .unwrap()
    }

    #[test]
    fn overnight_session_files_under_first_day_and_tracks_midnight_month_and_year_crossings() {
        let mut feed = DayFeed::default();
        let dec31 = CalendarDate::parse_ymd("2024-12-31").unwrap();
        let jan01 = CalendarDate::parse_ymd("2025-01-01").unwrap();
        let overnight = mk_session(
            vec![
                mk_play(1, "2024-12-31", 23, 50, true),
                mk_play(2, "2025-01-01", 0, 12, false),
            ],
            Some(0),
            Some(0),
        );
        let (header, count) = overnight.header_labels(true);
        assert_eq!(header, "Dec 31, 11:50 pm – Jan 1, 12:12 am");
        assert_eq!(count.as_deref(), Some("2 plays"));

        feed.set_initial_page(FeedTarget::Date(dec31), vec![overnight], None, None);
        feed.rebuild_layout(false, true, |_| Some(2));

        // Filed under Dec 31 with a MidnightDivider for Jan 1 between the two plays.
        assert!(matches!(
            feed.items[1],
            FeedItem::DayHeading { date, .. } if date == dec31
        ));
        assert!(
            feed.items
                .iter()
                .any(|item| matches!(item, FeedItem::MidnightDivider { date } if *date == jan01))
        );

        let y_dec31 = feed
            .offset_of(&FeedAnchorKey::Play(Id::from_bytes([1; 16]).into()))
            .unwrap();
        let y_jan01 = feed
            .offset_of(&FeedAnchorKey::Play(Id::from_bytes([2; 16]).into()))
            .unwrap();
        assert_eq!(feed.reading_state((y_dec31 - 40.).max(0.)).0, Some(dec31));
        assert_eq!(feed.reading_state((y_jan01 - 20.).max(0.)).0, Some(jan01));
    }

    #[test]
    fn unknown_and_exact_omitted_counts_emit_distinct_more_rows() {
        let mut feed = DayFeed::default();
        let d = CalendarDate::parse_ymd("2024-05-10").unwrap();
        let ses = mk_session(
            vec![mk_play(10, "2024-05-10", 14, 0, false)],
            None,
            Some(120),
        );
        feed.set_initial_page(FeedTarget::Date(d), vec![ses], None, None);
        feed.rebuild_layout(false, true, |_| None);

        let mores: Vec<(MoreSide, Option<u64>)> = feed
            .items
            .iter()
            .filter_map(|item| match *item {
                FeedItem::MoreRow { side, omitted, .. } => Some((side, omitted)),
                _ => None,
            })
            .collect();
        assert_eq!(
            mores,
            vec![(MoreSide::Before, None), (MoreSide::After, Some(120))]
        );
    }

    #[test]
    fn sliding_window_trims_distant_pages_while_preserving_server_cursors() {
        let mut feed = DayFeed {
            max_pages: 4,
            max_plays: 1000,
            trim_guard: 100.,
            ..DayFeed::default()
        };
        let d = CalendarDate::parse_ymd("2024-06-01").unwrap();
        for p in 0..6u8 {
            let mut plays = Vec::new();
            for j in 0..6u8 {
                plays.push(mk_play(
                    p * 10 + j + 1,
                    "2024-06-01",
                    10 + u32::from(p),
                    u32::from(j),
                    j == 0,
                ));
            }
            let older = Some(PlayCursor {
                played_at_ms: Some(i64::from(p) * 1000),
                play_id: Id::from_bytes([p + 100; 16]).into(),
            });
            let newer = Some(PlayCursor {
                played_at_ms: Some(i64::from(p) * 1000 + 500),
                play_id: Id::from_bytes([p + 200; 16]).into(),
            });
            let ses = mk_session(plays, Some(0), Some(0));
            if p == 0 {
                feed.set_initial_page(FeedTarget::Date(d), vec![ses], older, newer);
            } else {
                feed.insert_edge_page(FeedDir::Newer, vec![ses], older, newer);
            }
        }
        feed.rebuild_layout(false, true, |_| None);

        // Standing near page 5 (bottom of feed): front pages 0 and 1 must be evicted,
        // leaving page 2 at the front with its own server-issued `older` cursor.
        let scroll_top = feed.total_height - 200.;
        assert!(feed.trim_distant(scroll_top, 400.));
        assert_eq!(feed.pages.len(), 4);
        assert_eq!(
            feed.older_cursor().map(|c| c.play_id),
            Some(Id::from_bytes([102; 16]).into()),
            "trimmed front must expose the retained front page's server-issued older cursor"
        );
    }

    #[test]
    fn truncated_overnight_session_files_under_started_at_ms_and_corrects_when_unknown() {
        let dec31 = CalendarDate::parse_ymd("2024-12-31").unwrap();
        let jan01 = CalendarDate::parse_ymd("2025-01-01").unwrap();
        let start_ms = jiff::tz::Offset::UTC
            .to_timestamp(jiff::civil::date(2024, 12, 31).at(23, 30, 0, 0))
            .unwrap()
            .as_millisecond();

        // Case A: server supplies `started_at_ms` with `omitted_before: Some(40)` while the
        // first returned play is on Jan 1 -> filed under Dec 31 with a MidnightDivider for Jan 1.
        let mut with_start = mk_session(
            vec![mk_play(50, "2025-01-01", 0, 30, false)],
            Some(40),
            Some(0),
        );
        with_start.session.started_at_ms = Some(start_ms);
        with_start.start_date = None;
        assert_eq!(with_start.filed_date(), Some(dec31));
        let (label, _) = with_start.header_labels(true);
        assert!(
            label.contains("Dec 31") && label.contains("Jan 1"),
            "truncated overnight session header must show both dates: {label}"
        );

        let mut feed = DayFeed::default();
        feed.set_initial_page(FeedTarget::Date(jan01), vec![with_start], None, None);
        feed.rebuild_layout(false, true, |_| None);
        assert!(matches!(
            feed.items[1],
            FeedItem::DayHeading { date, .. } if date == dec31
        ));
        assert!(
            feed.items
                .iter()
                .any(|item| matches!(item, FeedItem::MidnightDivider { date } if *date == jan01))
        );

        // Case B: start beyond walk bound (`started_at_ms: None`, `omitted_before: None`):
        // filed under the first returned play (Jan 1) until `Before` reaches the true start.
        let mut unknown = mk_session(vec![mk_play(60, "2025-01-01", 0, 35, false)], None, Some(0));
        unknown.session.started_at_ms = None;
        unknown.session.session_start_play_id = None;
        unknown.start_date = None;
        assert_eq!(unknown.filed_date(), Some(jan01));

        let start_play = mk_play(1, "2024-12-31", 23, 30, true);
        let sent = unknown.expand_play_id(MoreSide::Before);
        let applied = unknown.apply_page(
            MoreSide::Before,
            sent,
            HistorySessionPage {
                session_start_play_id: Some(start_play.play.play.play_id),
                play_count: Some(2),
                matched_count: None,
                started_at_ms: None,
                started_date: None,
                started_utc_offset_minutes: None,
                ended_at_ms: None,
                omitted_before: Some(0),
                omitted_after: None,
                plays: vec![start_play],
                older_play_id: None,
                newer_play_id: None,
                library_revision: 1,
            },
        );
        assert_eq!(applied, ApplyOutcome::Applied);
        assert_eq!(
            unknown.start_date,
            Some(dec31),
            "apply_page must record start_date immediately when older is None"
        );
        assert_eq!(unknown.filed_date(), Some(dec31));
        assert_eq!(unknown.session.omitted_before, Some(0));

        // Even after `trim_front` evicts the discovered Dec 31 start play and
        // `started_at_ms` is absent, `start_date` keeps the session filed under Dec 31.
        unknown.session.started_at_ms = None;
        unknown.trim_front(1);
        assert_eq!(unknown.session.plays.len(), 1);
        assert_eq!(
            unknown.filed_date(),
            Some(dec31),
            "discovered start_date must survive front trimming"
        );

        // Case C: `trim_front` independently saves `start_date` even when
        // `start_date` was not pre-populated by `apply_page` or `from_wire`.
        let mut uncached = mk_session(
            vec![
                mk_play(101, "2024-12-31", 23, 55, true),
                mk_play(102, "2025-01-01", 0, 5, false),
            ],
            Some(0),
            Some(0),
        );
        uncached.session.started_at_ms = None;
        uncached.start_date = None;
        uncached.trim_front(1);
        assert_eq!(uncached.start_date, Some(dec31));
        assert_eq!(uncached.filed_date(), Some(dec31));
    }

    #[test]
    fn duplicate_session_arriving_from_either_direction_is_shown_once() {
        let mut feed = DayFeed::default();
        let d = CalendarDate::parse_ymd("2024-06-01").unwrap();
        let s1 = mk_session(
            vec![mk_play(1, "2024-06-01", 10, 0, true)],
            Some(0),
            Some(0),
        );
        let s0 = mk_session(vec![mk_play(0, "2024-06-01", 9, 0, true)], Some(0), Some(0));
        let s2 = mk_session(
            vec![mk_play(2, "2024-06-01", 11, 0, true)],
            Some(0),
            Some(0),
        );
        feed.set_initial_page(FeedTarget::Date(d), vec![s1.clone()], None, None);

        feed.insert_edge_page(FeedDir::Newer, vec![s1.clone(), s2], None, None);
        feed.insert_edge_page(FeedDir::Older, vec![s0, s1], None, None);

        let keys: Vec<PlayId> = feed
            .pages
            .iter()
            .flat_map(|p| p.sessions.iter().map(|s| s.key))
            .collect();
        assert_eq!(
            keys,
            vec![
                Id::from_bytes([0; 16]).into(),
                Id::from_bytes([1; 16]).into(),
                Id::from_bytes([2; 16]).into(),
            ]
        );
    }

    #[test]
    fn trim_distant_never_drops_anchor_page_neighbours() {
        let make_feed = || {
            let mut feed = DayFeed {
                max_pages: 2,
                max_plays: 1000,
                trim_guard: 0.,
                ..DayFeed::default()
            };
            let d = CalendarDate::parse_ymd("2024-06-01").unwrap();
            for p in 0..4u8 {
                let plays = (0..6u8)
                    .map(|j| {
                        mk_play(
                            p * 10 + j + 1,
                            "2024-06-01",
                            10 + u32::from(p),
                            u32::from(j),
                            j == 0,
                        )
                    })
                    .collect();
                let ses = mk_session(plays, Some(0), Some(0));
                if p == 0 {
                    feed.set_initial_page(FeedTarget::Date(d), vec![ses], None, None);
                } else {
                    feed.insert_edge_page(FeedDir::Newer, vec![ses], None, None);
                }
            }
            feed.rebuild_layout(false, true, |_| None);
            feed
        };

        // Standing in page 1 of [0, 1, 2, 3]: page 0 and page 2 are immediate neighbours,
        // so ONLY page 3 may drop (leaving [0, 1, 2]).
        let mut feed_a = make_feed();
        let y_p1 = feed_a
            .offset_of(&FeedAnchorKey::Play(Id::from_bytes([11; 16]).into()))
            .unwrap();
        assert!(feed_a.trim_distant((y_p1 - READING_LINE_OFFSET).max(0.), 50.));
        let keys_a: Vec<PlayId> = feed_a.pages.iter().map(|p| p.sessions[0].key).collect();
        assert_eq!(
            keys_a,
            vec![
                Id::from_bytes([1; 16]).into(),
                Id::from_bytes([11; 16]).into(),
                Id::from_bytes([21; 16]).into(),
            ]
        );

        // Standing in page 2 of [0, 1, 2, 3]: page 1 and page 3 are immediate neighbours,
        // so ONLY page 0 may drop (leaving [1, 2, 3]).
        let mut feed_b = make_feed();
        let y_p2 = feed_b
            .offset_of(&FeedAnchorKey::Play(Id::from_bytes([21; 16]).into()))
            .unwrap();
        assert!(feed_b.trim_distant((y_p2 - READING_LINE_OFFSET).max(0.), 50.));
        let keys_b: Vec<PlayId> = feed_b.pages.iter().map(|p| p.sessions[0].key).collect();
        assert_eq!(
            keys_b,
            vec![
                Id::from_bytes([11; 16]).into(),
                Id::from_bytes([21; 16]).into(),
                Id::from_bytes([31; 16]).into(),
            ]
        );

        // Five-page asymmetric cases: when the far side is protected by viewport/guard,
        // standing at page 1 must never drop its front neighbour (page 0), and standing at
        // page 3 must never drop its back neighbour (page 4).
        let make_five = |tall_page: u8| {
            let mut feed = DayFeed {
                max_pages: 2,
                max_plays: 1000,
                trim_guard: 500.,
                ..DayFeed::default()
            };
            let d = CalendarDate::parse_ymd("2024-06-01").unwrap();
            for p in 0..5u8 {
                let n = if p == tall_page { 30u8 } else { 1u8 };
                let plays = (0..n)
                    .map(|j| {
                        mk_play(
                            p * 40 + j + 1,
                            "2024-06-01",
                            10 + u32::from(p),
                            u32::from(j),
                            j == 0,
                        )
                    })
                    .collect();
                let ses = mk_session(plays, Some(0), Some(0));
                if p == 0 {
                    feed.set_initial_page(FeedTarget::Date(d), vec![ses], None, None);
                } else {
                    feed.insert_edge_page(FeedDir::Newer, vec![ses], None, None);
                }
            }
            feed.rebuild_layout(false, true, |_| None);
            feed
        };

        // Case C (kills `cur_anchor > 1` -> `cur_anchor > 0`):
        // Page 1 is tall; standing near the bottom of page 1 puts page 0 far above
        // `scroll_top - trim_guard` while pages 2..=4 stay within `viewport + trim_guard`.
        let mut feed_c = make_five(1);
        let y_p1_tail = feed_c
            .offset_of(&FeedAnchorKey::Play(Id::from_bytes([69; 16]).into()))
            .unwrap();
        assert!(
            !feed_c.trim_distant((y_p1_tail - READING_LINE_OFFSET).max(0.), 50.),
            "page 0 is an immediate neighbour of anchor page 1 and must never be dropped"
        );
        assert_eq!(feed_c.pages.len(), 5);

        // Case D (kills `cur_anchor + 2 < len` -> `cur_anchor + 1 < len`):
        // Page 3 is tall; standing at the top of page 3 keeps pages 0..=2 inside
        // `scroll_top - trim_guard` while page 4 sits below `scroll_top + viewport + trim_guard`.
        let mut feed_d = make_five(3);
        let y_p3_head = feed_d
            .offset_of(&FeedAnchorKey::Play(Id::from_bytes([121; 16]).into()))
            .unwrap();
        assert!(
            !feed_d.trim_distant((y_p3_head - READING_LINE_OFFSET).max(0.), 50.),
            "page 4 is an immediate neighbour of anchor page 3 and must never be dropped"
        );
        assert_eq!(feed_d.pages.len(), 5);
    }

    #[test]
    fn trim_distant_anchors_to_item_page_when_reading_line_is_on_heading_or_header() {
        let mut feed = DayFeed {
            max_pages: 3,
            max_plays: 1000,
            trim_guard: 0.,
            ..DayFeed::default()
        };
        let dates = [
            "2024-06-01",
            "2024-06-02",
            "2024-06-03",
            "2024-06-04",
            "2024-06-05",
            "2024-06-06",
        ];
        for (p, day) in dates.iter().enumerate() {
            let p_u8 = p as u8;
            let plays = (0..6u8)
                .map(|j| mk_play(p_u8 * 10 + j + 1, day, 10, u32::from(j), j == 0))
                .collect();
            let ses = mk_session(plays, Some(0), Some(0));
            let d = CalendarDate::parse_ymd(day).unwrap();
            if p == 0 {
                feed.set_initial_page(FeedTarget::Date(d), vec![ses], None, None);
            } else {
                feed.insert_edge_page(FeedDir::Newer, vec![ses], None, None);
            }
        }
        feed.rebuild_layout(false, true, |_| None);

        // Stand directly on page 4's DayHeading (followed by SessionHeader, then
        // page 4's first PlayRow). Page 3's last PlayRow is 1 item before the
        // heading whereas page 4's first PlayRow is 2 items after, so nearest-play
        // distance would wrongly anchor on page 3 and evict page 5.
        let d5 = CalendarDate::parse_ymd("2024-06-05").unwrap();
        let y_heading = feed.offset_of(&FeedAnchorKey::Day(d5)).unwrap();
        assert!(feed.trim_distant((y_heading - READING_LINE_OFFSET).max(0.), 50.));
        let keys: Vec<PlayId> = feed.pages.iter().map(|p| p.sessions[0].key).collect();
        assert_eq!(
            keys,
            vec![
                Id::from_bytes([31; 16]).into(),
                Id::from_bytes([41; 16]).into(),
                Id::from_bytes([51; 16]).into(),
            ]
        );
    }

    #[test]
    fn reading_line_offset_decides_the_active_day() {
        let mut feed = DayFeed::default();
        let d1 = CalendarDate::parse_ymd("2024-06-01").unwrap();
        let d2 = CalendarDate::parse_ymd("2024-06-02").unwrap();
        let s1 = mk_session(
            (0..6u8)
                .map(|j| mk_play(j + 1, "2024-06-01", 10, u32::from(j), j == 0))
                .collect(),
            Some(0),
            Some(0),
        );
        let s2 = mk_session(
            (0..6u8)
                .map(|j| mk_play(20 + j, "2024-06-02", 10, u32::from(j), j == 0))
                .collect(),
            Some(0),
            Some(0),
        );
        feed.set_initial_page(FeedTarget::Date(d1), vec![s1, s2], None, None);
        feed.rebuild_layout(false, true, |_| None);

        let y_d2 = feed.offset_of(&FeedAnchorKey::Day(d2)).unwrap();
        assert_eq!(
            feed.reading_state(y_d2 - READING_LINE_OFFSET - 1.).0,
            Some(d1),
            "just above the reading line must still report day 1"
        );
        assert_eq!(
            feed.reading_state(y_d2 - READING_LINE_OFFSET + 1.).0,
            Some(d2),
            "crossing y_d2 - READING_LINE_OFFSET must switch to day 2"
        );
    }

    #[test]
    fn empty_day_notice_evicts_and_restores_with_its_neighbours() {
        let mut feed = DayFeed {
            max_pages: 4,
            max_plays: 1000,
            trim_guard: 50.,
            ..DayFeed::default()
        };
        let may10 = CalendarDate::parse_ymd("2024-05-10").unwrap();
        let cursor = |b: u8| PlayCursor {
            played_at_ms: Some(i64::from(b) * 1000),
            play_id: Id::from_bytes([b; 16]).into(),
        };
        let day_ses = |seed: u8, date: &str| {
            mk_session(
                (0..6u8)
                    .map(|j| mk_play(seed + j, date, 10, u32::from(j), j == 0))
                    .collect(),
                Some(0),
                Some(0),
            )
        };

        feed.set_initial_page(
            FeedTarget::Date(may10),
            Vec::new(),
            Some(cursor(9)),
            Some(cursor(11)),
        );
        feed.insert_edge_page(
            FeedDir::Older,
            vec![day_ses(10, "2024-05-09")],
            Some(cursor(8)),
            Some(cursor(11)),
        );
        feed.insert_edge_page(
            FeedDir::Older,
            vec![day_ses(20, "2024-05-08")],
            None,
            Some(cursor(9)),
        );
        for (idx, day) in ["2024-05-11", "2024-05-12", "2024-05-13", "2024-05-14"]
            .iter()
            .enumerate()
        {
            let seed = 40 + (idx as u8) * 10;
            let older = Some(cursor(10 + idx as u8));
            let newer = (idx < 3).then(|| cursor(12 + idx as u8));
            feed.insert_edge_page(FeedDir::Newer, vec![day_ses(seed, day)], older, newer);
        }
        feed.rebuild_layout(false, true, |_| None);
        assert_eq!(feed.empty_day, Some(may10));

        // Standing near May 14 drops May 8 and May 9, evicting the May 10 empty notice with them.
        assert!(feed.trim_distant(feed.total_height - 100., 200.));
        feed.rebuild_layout(false, true, |_| None);
        assert_eq!(
            feed.empty_day, None,
            "evicting older neighbours must evict the empty-day notice instead of stranding it"
        );
        assert!(
            !feed
                .items
                .iter()
                .any(|item| matches!(item, FeedItem::EmptyDayNotice { .. }))
        );

        // Reading May 9 back into the window restores the May 10 empty notice between May 9 & 11.
        feed.insert_edge_page(
            FeedDir::Older,
            vec![day_ses(10, "2024-05-09")],
            Some(cursor(8)),
            Some(cursor(11)),
        );
        feed.rebuild_layout(false, true, |_| None);
        assert_eq!(feed.empty_day, Some(may10));
        assert!(
            feed.items
                .iter()
                .any(|item| matches!(item, FeedItem::EmptyDayNotice { date } if *date == may10))
        );
    }

    #[test]
    fn undated_session_header_labels_as_undated() {
        let mut play = mk_play(1, "2024-05-10", 0, 0, true);
        play.play.play.played_at_ms = None;
        play.play.play.local_date = None;
        let ses = HistorySession {
            session_start_play_id: Some(pid(1)),
            started_at_ms: None,
            started_date: None,
            started_utc_offset_minutes: None,
            ended_at_ms: None,
            play_count: Some(1),
            matched_count: None,
            omitted_before: Some(0),
            omitted_after: Some(0),
            plays: vec![play],
        };
        let fs = FeedSession::from_wire(ses).unwrap();
        let (label, _) = fs.header_labels(true);
        assert_eq!(label, "Undated");
    }

    #[test]
    fn session_header_formats_end_time_with_its_own_utc_offset() {
        // 2024-05-10T10:00:00Z -> at UTC+0 it's 10:00, at UTC+120 it's 12:00.
        // 2024-05-10T11:00:00Z -> at UTC+0 it's 11:00, at UTC+120 it's 13:00.
        let start_ms = 1_715_335_200_000_i64;
        let end_ms = start_ms + 3_600_000;
        let mut p1 = mk_play(1, "2024-05-10", 10, 0, true);
        p1.play.play.played_at_ms = Some(start_ms);
        p1.play.play.utc_offset_minutes = Some(0);
        let mut p2 = mk_play(2, "2024-05-10", 11, 0, false);
        p2.play.play.played_at_ms = Some(end_ms);
        p2.play.play.utc_offset_minutes = Some(120);
        let ses = HistorySession {
            session_start_play_id: Some(pid(1)),
            started_at_ms: Some(start_ms),
            started_date: Some("2024-05-10".to_owned()),
            started_utc_offset_minutes: Some(0),
            ended_at_ms: Some(end_ms),
            play_count: Some(2),
            matched_count: None,
            omitted_before: Some(0),
            omitted_after: Some(0),
            plays: vec![p1, p2],
        };
        let fs = FeedSession::from_wire(ses).unwrap();
        let (label, _) = fs.header_labels(false);
        assert_eq!(
            label, "10:00 – 13:00",
            "session end must use last play's UTC offset (+02:00), not start's (+00:00)"
        );
    }

    #[test]
    fn randomized_gap_expand_trim_and_late_answers_never_drop_plays() {
        // True server session of 40 plays with sequential IDs 1..=40.
        let total = 40usize;
        let base_ms = 1_715_335_200_000_i64;
        let all_plays: Vec<HistorySessionPlay> = (1..=total)
            .map(|i| {
                let mut p = mk_play(i as u8, "2024-05-10", 10, (i % 60) as u32, i == 1);
                p.play.play.played_at_ms = Some(base_ms + (i as i64) * 60_000);
                p
            })
            .collect();
        let play_idx = |id: PlayId| -> usize { id.as_bytes()[15] as usize - 1 };

        // Start with a middle slice [16..24] (0-based indices 15..23).
        let init = HistorySession {
            session_start_play_id: Some(pid(1)),
            started_at_ms: Some(base_ms + 60_000),
            started_date: Some("2024-05-10".to_owned()),
            started_utc_offset_minutes: Some(0),
            ended_at_ms: Some(base_ms + (total as i64) * 60_000),
            play_count: Some(total as u64),
            matched_count: None,
            omitted_before: Some(15),
            omitted_after: Some((total - 23) as u64),
            plays: all_plays[15..23].to_vec(),
        };
        let mut fs = FeedSession::from_wire(init).unwrap();

        let make_page = |side: MoreSide, anchor: PlayId, limit: usize| -> HistorySessionPage {
            let idx = play_idx(anchor);
            match side {
                MoreSide::Before => {
                    let start = idx.saturating_sub(limit);
                    let slice = all_plays[start..idx].to_vec();
                    let older = (start > 0).then(|| slice.first().unwrap().play.play.play_id);
                    HistorySessionPage {
                        session_start_play_id: Some(pid(1)),
                        started_at_ms: Some(base_ms + 60_000),
                        started_date: Some("2024-05-10".to_owned()),
                        started_utc_offset_minutes: Some(0),
                        ended_at_ms: Some(base_ms + (total as i64) * 60_000),
                        play_count: Some(total as u64),
                        matched_count: None,
                        plays: slice,
                        older_play_id: older,
                        newer_play_id: None,
                        omitted_before: Some(start as u64),
                        omitted_after: None,
                        library_revision: 1,
                    }
                }
                MoreSide::After => {
                    let start = idx + 1;
                    let end = (start + limit).min(total);
                    let slice = all_plays[start..end].to_vec();
                    let newer = (end < total).then(|| slice.last().unwrap().play.play.play_id);
                    HistorySessionPage {
                        session_start_play_id: Some(pid(1)),
                        started_at_ms: Some(base_ms + 60_000),
                        started_date: Some("2024-05-10".to_owned()),
                        started_utc_offset_minutes: Some(0),
                        ended_at_ms: Some(base_ms + (total as i64) * 60_000),
                        play_count: Some(total as u64),
                        matched_count: None,
                        plays: slice,
                        older_play_id: None,
                        newer_play_id: newer,
                        omitted_before: None,
                        omitted_after: Some((total - end) as u64),
                        library_revision: 1,
                    }
                }
            }
        };

        let assert_invariants = |fs: &FeedSession| {
            assert!(!fs.session.plays.is_empty());
            let first = play_idx(fs.session.plays.first().unwrap().play.play.play_id);
            let last = play_idx(fs.session.plays.last().unwrap().play.play.play_id);
            // Loaded slice must be strictly contiguous with no hidden interior gaps.
            assert_eq!(fs.session.plays.len(), last - first + 1);
            for (k, p) in fs.session.plays.iter().enumerate() {
                assert_eq!(play_idx(p.play.play.play_id), first + k);
            }
            // Boundary gaps must match true omitted plays on both ends.
            assert_eq!(fs.session.omitted_before, Some(first as u64));
            assert_eq!(fs.session.omitted_after, Some((total - 1 - last) as u64));
        };

        let mut in_flight: Vec<(MoreSide, Option<PlayId>, HistorySessionPage)> = Vec::new();
        let mut rng = 0x5EED_CAFE_1234_u64;
        let mut next_u64 = || {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            rng >> 32
        };

        let mut stale_drops = 0usize;
        let mut applied_count = 0usize;

        for _ in 0..3_000 {
            match next_u64() % 5 {
                0 | 1 => {
                    // Start a Before or After read from the current boundary.
                    let side = if next_u64() % 2 == 0 {
                        MoreSide::Before
                    } else {
                        MoreSide::After
                    };
                    if fs.has_more(side)
                        && let Some(anchor) = fs.expand_play_id(side)
                    {
                        let limit = (next_u64() as usize % 5) + 1;
                        let page = make_page(side, anchor, limit);
                        in_flight.push((side, Some(anchor), page));
                    }
                }
                2 => {
                    // Deliver an arbitrary in-flight answer (including stale out-of-order ones).
                    if !in_flight.is_empty() {
                        let pick = next_u64() as usize % in_flight.len();
                        let (side, sent_anchor, page) = in_flight.swap_remove(pick);
                        let outcome = fs.apply_page(side, sent_anchor, page);
                        assert_ne!(
                            outcome,
                            ApplyOutcome::NoProgress,
                            "simulated server always progresses"
                        );
                        match outcome {
                            ApplyOutcome::Applied => applied_count += 1,
                            ApplyOutcome::Stale => stale_drops += 1,
                            ApplyOutcome::NoProgress => {}
                        }
                    }
                }
                3 => {
                    // Trim front if enough plays loaded.
                    if fs.session.plays.len() > 4 {
                        let drop_n = (next_u64() as usize % (fs.session.plays.len() - 3)) + 1;
                        fs.trim_front(drop_n);
                    }
                }
                _ => {
                    // Trim back if enough plays loaded.
                    if fs.session.plays.len() > 4 {
                        let drop_n = (next_u64() as usize % (fs.session.plays.len() - 3)) + 1;
                        fs.trim_back(drop_n);
                    }
                }
            }
            assert_invariants(&fs);
        }
        assert!(applied_count > 50, "expected real page applications");
        assert!(
            stale_drops > 20,
            "expected stale late answers to be caught and dropped"
        );
    }

    fn pid_u32(n: u32) -> PlayId {
        let mut bytes = [0u8; 16];
        bytes[12..16].copy_from_slice(&n.to_be_bytes());
        Id::from_bytes(bytes).into()
    }

    fn mk_timed_play(id: u32, at_ms: i64, session_start: bool) -> HistorySessionPlay {
        let day = ((at_ms - 1_700_000_000_000) / 86_400_000).clamp(0, 27) as u8 + 1;
        let local_date = format!("2024-03-{day:02}");
        let play_id = pid_u32(id);
        HistorySessionPlay {
            play: HistoryPlay {
                play: Play {
                    play_id,
                    played_at_ms: Some(at_ms),
                    local_date: Some(local_date),
                    local_hour: Some(10),
                    zone_name: Some("UTC".into()),
                    utc_offset_minutes: Some(0),
                    clock_basis: "server_wall".into(),
                    track: PlayedTrack {
                        track_id: None,
                        recording_id: None,
                        title: Some(format!("Track {id}")),
                        artist: Some("Artist".into()),
                        album: Some("Album".into()),
                        song_subject: None,
                        artist_subject: None,
                        album_subject: None,
                        image_id: None,
                        dominant_color: None,
                    },
                    played_ms: Some(180_000),
                    duration_ms: Some(180_000),
                    outcome: PlayOutcome::Listened,
                    counts: true,
                    excluded: false,
                    captures: Vec::new(),
                },
                session_start,
                session_start_play_id: Some(play_id),
                first_song_play: false,
                first_artist_play: false,
            },
            position: Some(0),
            omitted_before: None,
            matched: None,
        }
    }

    fn mk_session_from_plays(all: &[(u32, i64)], cap: usize) -> FeedSession {
        let total = all.len();
        let shown_len = total.min(cap);
        let plays: Vec<HistorySessionPlay> = all[..shown_len]
            .iter()
            .enumerate()
            .map(|(i, &(id, ms))| mk_timed_play(id, ms, i == 0))
            .collect();
        let first = all.first().unwrap();
        let last = all.last().unwrap();
        let day = ((first.1 - 1_700_000_000_000) / 86_400_000).clamp(0, 27) as u8 + 1;
        FeedSession::from_wire(HistorySession {
            session_start_play_id: Some(pid_u32(first.0)),
            play_count: Some(total as u64),
            matched_count: None,
            started_at_ms: Some(first.1),
            started_date: Some(format!("2024-03-{day:02}")),
            started_utc_offset_minutes: Some(0),
            ended_at_ms: Some(last.1),
            omitted_before: Some(0),
            omitted_after: Some((total - shown_len) as u64),
            plays,
        })
        .unwrap()
    }

    #[test]
    fn refresh_named_cases_gap_growth_over_200_joins_splits_removals_and_disjoint() {
        let base_ms: i64 = 1_700_000_000_000;
        let d = CalendarDate::parse_ymd("2024-03-01").unwrap();

        // 1. Session with known trailing gap of 4 grows by 3 -> gap must say 7.
        let mut feed = DayFeed::default();
        let s_gap4: Vec<(u32, i64)> = (1..=14)
            .map(|i| (i, base_ms + i64::from(i) * 60_000))
            .collect();
        feed.set_initial_page(
            FeedTarget::Date(d),
            vec![mk_session_from_plays(&s_gap4, 10)],
            None,
            None,
        );
        assert_eq!(feed.pages[0].sessions[0].session.omitted_after, Some(4));
        let s_gap7: Vec<(u32, i64)> = (1..=17)
            .map(|i| (i, base_ms + i64::from(i) * 60_000))
            .collect();
        feed.apply_refresh_page(
            RefreshQuery::Newest,
            vec![mk_session_from_plays(&s_gap7, 10)],
            None,
            None,
            false,
            d,
        );
        assert_eq!(feed.pages[0].sessions[0].session.play_count, Some(17));
        assert_eq!(feed.pages[0].sessions[0].session.omitted_after, Some(7));

        // 2. All music: fully loaded 199-play session grows past 200 (to 203) -> 200 shown + 3 gap.
        let mut feed = DayFeed::default();
        let s199: Vec<(u32, i64)> = (1..=199)
            .map(|i| (i, base_ms + i64::from(i) * 10_000))
            .collect();
        feed.set_initial_page(
            FeedTarget::Date(d),
            vec![mk_session_from_plays(&s199, 200)],
            None,
            None,
        );
        let s203: Vec<(u32, i64)> = (1..=203)
            .map(|i| (i, base_ms + i64::from(i) * 10_000))
            .collect();
        feed.apply_refresh_page(
            RefreshQuery::Newest,
            vec![mk_session_from_plays(&s203, 200)],
            None,
            None,
            false,
            d,
        );
        assert_eq!(feed.pages[0].sessions[0].session.play_count, Some(203));
        assert_eq!(feed.pages[0].sessions[0].session.plays.len(), 200);
        assert_eq!(feed.pages[0].sessions[0].session.omitted_after, Some(3));

        // 3. Late play joins two sessions -> single merged session, zero duplicate plays.
        let mut feed = DayFeed::default();
        let a: Vec<(u32, i64)> = (1..=4)
            .map(|i| (i, base_ms + i64::from(i) * 60_000))
            .collect();
        let b: Vec<(u32, i64)> = (6..=9)
            .map(|i| (i, base_ms + i64::from(i) * 60_000))
            .collect();
        feed.set_initial_page(
            FeedTarget::Date(d),
            vec![
                mk_session_from_plays(&a, 200),
                mk_session_from_plays(&b, 200),
            ],
            None,
            None,
        );
        let joined: Vec<(u32, i64)> = (1..=9)
            .map(|i| (i, base_ms + i64::from(i) * 60_000))
            .collect();
        feed.apply_refresh_page(
            RefreshQuery::Newest,
            vec![mk_session_from_plays(&joined, 200)],
            None,
            None,
            false,
            d,
        );
        assert_eq!(feed.pages[0].sessions.len(), 1);
        let ids: Vec<PlayId> = feed.pages[0].sessions[0]
            .session
            .plays
            .iter()
            .map(|p| p.play.play.play_id)
            .collect();
        assert_eq!(ids.len(), 9);
        assert_eq!(ids.iter().copied().collect::<HashSet<_>>().len(), 9);

        // 4. Late play joins front of a session -> updated start, zero duplicate plays.
        let mut feed = DayFeed::default();
        let orig: Vec<(u32, i64)> = (10..=16)
            .map(|i| (i, base_ms + i64::from(i) * 60_000))
            .collect();
        feed.set_initial_page(
            FeedTarget::Date(d),
            vec![mk_session_from_plays(&orig, 200)],
            None,
            None,
        );
        let front_joined: Vec<(u32, i64)> = (9..=16)
            .map(|i| (i, base_ms + i64::from(i) * 60_000))
            .collect();
        feed.apply_refresh_page(
            RefreshQuery::Newest,
            vec![mk_session_from_plays(&front_joined, 200)],
            None,
            None,
            false,
            d,
        );
        assert_eq!(feed.pages[0].sessions.len(), 1);
        assert_eq!(feed.pages[0].sessions[0].key, pid_u32(9));
        assert_eq!(feed.pages[0].sessions[0].session.plays.len(), 8);

        // 5. Play removed splits a session -> two sessions, removed play gone, zero duplicates.
        let mut feed = DayFeed::default();
        let whole: Vec<(u32, i64)> = (1..=9)
            .map(|i| (i, base_ms + i64::from(i) * 60_000))
            .collect();
        feed.set_initial_page(
            FeedTarget::Date(d),
            vec![mk_session_from_plays(&whole, 200)],
            None,
            None,
        );
        let left: Vec<(u32, i64)> = (1..=4)
            .map(|i| (i, base_ms + i64::from(i) * 60_000))
            .collect();
        let right: Vec<(u32, i64)> = (6..=9)
            .map(|i| (i, base_ms + i64::from(i) * 60_000))
            .collect();
        feed.apply_refresh_page(
            RefreshQuery::Newest,
            vec![
                mk_session_from_plays(&left, 200),
                mk_session_from_plays(&right, 200),
            ],
            None,
            None,
            false,
            d,
        );
        assert_eq!(feed.pages[0].sessions.len(), 2);
        let all_ids: Vec<PlayId> = feed
            .pages
            .iter()
            .flat_map(|p| p.sessions.iter())
            .flat_map(|s| s.session.plays.iter())
            .map(|p| p.play.play.play_id)
            .collect();
        assert_eq!(all_ids.len(), 8);
        assert!(!all_ids.contains(&pid_u32(5)));

        // 6. Last play removed & whole session removed -> updated / dropped immediately.
        let left_short: Vec<(u32, i64)> = (1..=3)
            .map(|i| (i, base_ms + i64::from(i) * 60_000))
            .collect();
        feed.apply_refresh_page(
            RefreshQuery::Newest,
            vec![mk_session_from_plays(&left_short, 200)],
            None,
            None,
            false,
            d,
        );
        assert_eq!(feed.pages[0].sessions.len(), 1);
        assert_eq!(feed.pages[0].sessions[0].session.plays.len(), 3);
        feed.apply_refresh_page(RefreshQuery::Newest, vec![], None, None, false, d);
        assert!(feed.pages.is_empty());
        assert_eq!(feed.empty_day, Some(d));

        // 7. Late play lands inside a session -> appears immediately.
        let mut feed = DayFeed::default();
        let before_late = vec![(1, base_ms + 60_000), (3, base_ms + 180_000)];
        feed.set_initial_page(
            FeedTarget::Date(d),
            vec![mk_session_from_plays(&before_late, 200)],
            None,
            None,
        );
        let after_late = vec![
            (1, base_ms + 60_000),
            (2, base_ms + 120_000),
            (3, base_ms + 180_000),
        ];
        feed.apply_refresh_page(
            RefreshQuery::Newest,
            vec![mk_session_from_plays(&after_late, 200)],
            None,
            None,
            false,
            d,
        );
        assert_eq!(feed.pages[0].sessions[0].session.plays.len(), 3);
        assert_eq!(
            feed.pages[0].sessions[0].session.plays[1].play.play.play_id,
            pid_u32(2)
        );

        // 8. More than 15 new sessions since last refresh -> disjoint (never skips silently).
        let mut feed = DayFeed::default();
        let old_s = vec![(1, base_ms + 60_000)];
        feed.set_initial_page(
            FeedTarget::Date(d),
            vec![mk_session_from_plays(&old_s, 200)],
            None,
            None,
        );
        let newer_15: Vec<FeedSession> = (20..35_u32)
            .map(|i| mk_session_from_plays(&[(i, base_ms + i64::from(i) * 3_600_000)], 200))
            .collect();
        let older_cur = newer_15.first().unwrap().edge_cursor(false);
        let outcome =
            feed.apply_refresh_page(RefreshQuery::Newest, newer_15, older_cur, None, false, d);
        assert!(
            outcome.disjoint,
            "non-overlapping newest page (>15 new sessions) must report disjoint"
        );
    }

    #[test]
    fn randomized_refresh_sweep_matches_fresh_read_across_grows_joins_splits_and_removals() {
        const SESSION_GAP_MS: i64 = 1_800_000;
        const PLAY_CAP: usize = 6;
        const PAGE_LIMIT: usize = 4;

        let base_ms: i64 = 1_700_000_000_000;
        let d = CalendarDate::parse_ymd("2024-03-01").unwrap();
        let mut seed: u64 = 0x5157_91a3_c0de_f00d;
        let mut next_u64 = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed
        };

        // Ground-truth timeline: sorted `(play_id, at_ms)`.
        let mut next_id: u32 = 1;
        let mut plays: Vec<(u32, i64)> = Vec::new();
        for s in 0..8_i64 {
            let start = base_ms + s * 7_200_000;
            for p in 0..4_i64 {
                plays.push((next_id, start + p * 120_000));
                next_id += 1;
            }
        }

        let group_sessions = |timeline: &[(u32, i64)]| -> Vec<Vec<(u32, i64)>> {
            let mut sorted = timeline.to_vec();
            sorted.sort_by_key(|&(id, ms)| (ms, id));
            let mut out: Vec<Vec<(u32, i64)>> = Vec::new();
            for item in sorted {
                if let Some(last) = out.last_mut()
                    && item.1 - last.last().unwrap().1 <= SESSION_GAP_MS
                {
                    last.push(item);
                } else {
                    out.push(vec![item]);
                }
            }
            out
        };

        let server_page = |sessions: &[Vec<(u32, i64)>],
                           query: RefreshQuery|
         -> (Vec<FeedSession>, Option<PlayCursor>, Option<PlayCursor>) {
            let wired: Vec<FeedSession> = sessions
                .iter()
                .map(|s| mk_session_from_plays(s, PLAY_CAP))
                .collect();
            let slice_idx: Vec<usize> = match query {
                RefreshQuery::Newest => {
                    let start = wired.len().saturating_sub(PAGE_LIMIT);
                    (start..wired.len()).collect()
                }
                RefreshQuery::Before(c) => {
                    let bound = chron_key(c.played_at_ms, c.play_id);
                    let matching: Vec<usize> = wired
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| s.end_chron_key() < bound)
                        .map(|(i, _)| i)
                        .collect();
                    let start = matching.len().saturating_sub(PAGE_LIMIT);
                    matching[start..].to_vec()
                }
                RefreshQuery::After(c) => {
                    let bound = chron_key(c.played_at_ms, c.play_id);
                    wired
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| s.start_chron_key() > bound)
                        .take(PAGE_LIMIT)
                        .map(|(i, _)| i)
                        .collect()
                }
                RefreshQuery::AroundPlay(pid) => {
                    let center = sessions
                        .iter()
                        .position(|s| s.iter().any(|&(id, _)| pid_u32(id) == pid));
                    let Some(idx) = center else {
                        return (Vec::new(), None, None);
                    };
                    let half = PAGE_LIMIT / 2;
                    let start = idx.saturating_sub(half);
                    let end = (start + PAGE_LIMIT).min(wired.len());
                    (start..end).collect()
                }
                RefreshQuery::Date(_) => (0..wired.len().min(PAGE_LIMIT)).collect(),
            };
            if slice_idx.is_empty() {
                return (Vec::new(), None, None);
            }
            let first_i = *slice_idx.first().unwrap();
            let last_i = *slice_idx.last().unwrap();
            let older = (first_i > 0)
                .then(|| wired[first_i].edge_cursor(false))
                .flatten();
            let newer = (last_i + 1 < wired.len())
                .then(|| wired[last_i].edge_cursor(true))
                .flatten();
            let res = slice_idx.into_iter().map(|i| wired[i].clone()).collect();
            (res, older, newer)
        };

        let mut feed = DayFeed::default();
        let initial_groups = group_sessions(&plays);
        let (init_s, init_o, init_n) = server_page(&initial_groups, RefreshQuery::Newest);
        feed.set_initial_page(FeedTarget::Date(d), init_s, init_o, init_n);

        for _round in 0..240 {
            // Randomly load older/newer pages or expand/trim a session before mutating.
            match next_u64() % 5 {
                0 if feed.older_cursor().is_some() => {
                    let groups = group_sessions(&plays);
                    let c = feed.older_cursor().unwrap();
                    let (s, o, n) = server_page(&groups, RefreshQuery::Before(c));
                    feed.insert_edge_page(FeedDir::Older, s, o, n);
                }
                1 if feed.newer_cursor().is_some() => {
                    let groups = group_sessions(&plays);
                    let c = feed.newer_cursor().unwrap();
                    let (s, o, n) = server_page(&groups, RefreshQuery::After(c));
                    feed.insert_edge_page(FeedDir::Newer, s, o, n);
                }
                2 => {
                    // Simulate expanding a capped session and trimming its front/back.
                    let groups = group_sessions(&plays);
                    if let Some(fs) = feed
                        .pages
                        .iter_mut()
                        .flat_map(|p| p.sessions.iter_mut())
                        .find(|s| s.has_more(MoreSide::After))
                        && let Some(full) = groups.iter().find(|g| pid_u32(g[0].0) == fs.key)
                    {
                        let existing_len = fs.session.plays.len();
                        if full.len() > existing_len {
                            let rest: Vec<HistorySessionPlay> = full[existing_len..]
                                .iter()
                                .map(|&(id, ms)| mk_timed_play(id, ms, false))
                                .collect();
                            let sent = fs.expand_play_id(MoreSide::After);
                            let page = HistorySessionPage {
                                session_start_play_id: Some(fs.key),
                                play_count: Some(full.len() as u64),
                                matched_count: None,
                                started_at_ms: Some(full[0].1),
                                started_date: None,
                                started_utc_offset_minutes: Some(0),
                                ended_at_ms: Some(full.last().unwrap().1),
                                omitted_before: None,
                                omitted_after: Some(0),
                                plays: rest,
                                older_play_id: None,
                                newer_play_id: None,
                                library_revision: 1,
                            };
                            fs.opened_after = true;
                            let _ = fs.apply_page(MoreSide::After, sent, page);
                            if fs.session.plays.len() > 3 && next_u64() % 2 == 0 {
                                fs.trim_front(1);
                            }
                        }
                    }
                }
                _ => {}
            }

            // Mutate the server timeline with grows, joins, splits, late plays, removals.
            let groups_before = group_sessions(&plays);
            match next_u64() % 9 {
                0 if !groups_before.is_empty() => {
                    // Grow tail of an existing session (including past PLAY_CAP).
                    let g = &groups_before[next_u64() as usize % groups_before.len()];
                    let t = g.last().unwrap().1 + 60_000;
                    plays.push((next_id, t));
                    next_id += 1;
                }
                1 if groups_before.len() >= 2 => {
                    // Bridge two adjacent sessions with a chain of late plays.
                    let idx = next_u64() as usize % (groups_before.len() - 1);
                    let t_a = groups_before[idx].last().unwrap().1;
                    let t_b = groups_before[idx + 1][0].1;
                    let mut cur = t_a + SESSION_GAP_MS - 100_000;
                    while cur < t_b {
                        plays.push((next_id, cur));
                        next_id += 1;
                        cur += SESSION_GAP_MS - 100_000;
                    }
                }
                2 if !groups_before.is_empty() => {
                    // Late play joins the front of a session.
                    let g = &groups_before[next_u64() as usize % groups_before.len()];
                    let t = g[0].1 - 60_000;
                    plays.push((next_id, t));
                    next_id += 1;
                }
                3 if !groups_before.is_empty() => {
                    // Late play lands inside a session.
                    let g = &groups_before[next_u64() as usize % groups_before.len()];
                    if g.len() >= 2 {
                        let t = (g[0].1 + g[1].1) / 2;
                        plays.push((next_id, t));
                        next_id += 1;
                    }
                }
                4 if !groups_before.is_empty() => {
                    // Remove a middle play (possibly splitting a session if stretched).
                    let g = &groups_before[next_u64() as usize % groups_before.len()];
                    if g.len() >= 3 {
                        let victim = g[g.len() / 2].0;
                        plays.retain(|&(id, _)| id != victim);
                    }
                }
                5 if !groups_before.is_empty() => {
                    // Remove last play of a session.
                    let g = &groups_before[next_u64() as usize % groups_before.len()];
                    let victim = g.last().unwrap().0;
                    plays.retain(|&(id, _)| id != victim);
                }
                6 if groups_before.len() > 2 => {
                    // Remove a whole session.
                    let g = &groups_before[next_u64() as usize % groups_before.len()];
                    let drop_ids: HashSet<u32> = g.iter().map(|&(id, _)| id).collect();
                    plays.retain(|&(id, _)| !drop_ids.contains(&id));
                }
                7 => {
                    // Add a burst of PAGE_LIMIT + 2 brand-new sessions at the newest end.
                    let mut start =
                        plays.iter().map(|&(_, ms)| ms).max().unwrap_or(base_ms) + 7_200_000;
                    for _ in 0..(PAGE_LIMIT + 2) {
                        plays.push((next_id, start));
                        next_id += 1;
                        start += 7_200_000;
                    }
                }
                _ => {
                    // Add one new session at the newest end.
                    let start =
                        plays.iter().map(|&(_, ms)| ms).max().unwrap_or(base_ms) + 7_200_000;
                    plays.push((next_id, start));
                    next_id += 1;
                }
            }

            // Perform the full server-truth refresh cycle mirroring finish_feed_refresh.
            let groups = group_sessions(&plays);
            let metadata_changed = next_u64() % 4 == 0;
            let first_query = if feed.newer_cursor().is_none() || feed.pages.is_empty() {
                RefreshQuery::Newest
            } else {
                feed.pages
                    .iter()
                    .flat_map(|p| p.sessions.iter())
                    .find_map(|s| s.session.plays.first().map(|p| p.play.play.play_id))
                    .map_or(RefreshQuery::Newest, RefreshQuery::AroundPlay)
            };

            let (inc, o, n) = server_page(&groups, first_query);
            let mut outcome = feed.apply_refresh_page(first_query, inc, o, n, metadata_changed, d);
            if outcome.disjoint {
                let (re_s, re_o, re_n) = server_page(&groups, RefreshQuery::Newest);
                feed.set_initial_page(FeedTarget::Date(d), re_s, re_o, re_n);
            } else {
                let mut walk_older = outcome.has_before.then_some(o).flatten();
                let mut walk_newer = outcome.has_after.then_some(n).flatten();
                let mut steps = 0usize;
                while steps < 20 {
                    if let Some(c) = walk_older.take() {
                        let (p_s, p_o, p_n) = server_page(&groups, RefreshQuery::Before(c));
                        outcome = feed.apply_refresh_page(
                            RefreshQuery::Before(c),
                            p_s,
                            p_o,
                            p_n,
                            metadata_changed,
                            d,
                        );
                        walk_older = outcome.has_before.then_some(p_o).flatten();
                        steps += 1;
                    } else if let Some(c) = walk_newer.take() {
                        let (p_s, p_o, p_n) = server_page(&groups, RefreshQuery::After(c));
                        outcome = feed.apply_refresh_page(
                            RefreshQuery::After(c),
                            p_s,
                            p_o,
                            p_n,
                            metadata_changed,
                            d,
                        );
                        walk_newer = outcome.has_after.then_some(p_n).flatten();
                        steps += 1;
                    } else {
                        break;
                    }
                }
            }

            // Verify drawn feed matches a contiguous slice of the fresh server sessions:
            // zero duplicates, strict chronological order, exact counts and gaps.
            let drawn: Vec<&FeedSession> =
                feed.pages.iter().flat_map(|p| p.sessions.iter()).collect();
            let mut seen_plays = HashSet::new();
            for s in &drawn {
                for p in &s.session.plays {
                    assert!(
                        seen_plays.insert(p.play.play.play_id),
                        "refresh must never draw duplicate play {:?}",
                        p.play.play.play_id
                    );
                }
            }
            if !drawn.is_empty() {
                let fresh_all: Vec<FeedSession> = groups
                    .iter()
                    .map(|g| mk_session_from_plays(g, PLAY_CAP))
                    .collect();
                let first_pos = fresh_all
                    .iter()
                    .position(|f| f.key == drawn[0].key)
                    .unwrap();
                assert!(
                    first_pos + drawn.len() <= fresh_all.len(),
                    "drawn sessions must be a contiguous slice of ground truth"
                );
                for (offset, ds) in drawn.iter().enumerate() {
                    let gt = &fresh_all[first_pos + offset];
                    assert_eq!(ds.key, gt.key, "session identity mismatch");
                    assert_eq!(
                        ds.session.play_count, gt.session.play_count,
                        "session play_count mismatch"
                    );
                    assert_eq!(ds.session.started_at_ms, gt.session.started_at_ms);
                    assert_eq!(ds.session.ended_at_ms, gt.session.ended_at_ms);
                    if !ds.opened_before && !ds.opened_after {
                        assert_eq!(ds.session.omitted_before, gt.session.omitted_before);
                        assert_eq!(ds.session.omitted_after, gt.session.omitted_after);
                        assert_eq!(ds.session.plays.len(), gt.session.plays.len());
                    }
                }
            }
        }
    }

    #[test]
    fn seek_gap_for_probes_only_target_session_and_picks_gap_by_play_time() {
        let base_ms: i64 = 1_700_000_000_000;
        let d = CalendarDate::parse_ymd("2024-03-01").unwrap();

        // Session 1 has an open trailing gap; Session 2 has both leading and trailing gaps.
        let s1 = FeedSession::from_wire(HistorySession {
            session_start_play_id: Some(pid_u32(1)),
            play_count: Some(50),
            matched_count: None,
            started_at_ms: Some(base_ms + 1_000),
            started_date: Some("2024-03-01".into()),
            started_utc_offset_minutes: Some(0),
            ended_at_ms: Some(base_ms + 50_000),
            omitted_before: Some(0),
            omitted_after: Some(40),
            plays: vec![mk_timed_play(1, base_ms + 1_000, true)],
        })
        .unwrap();
        let s2 = FeedSession::from_wire(HistorySession {
            session_start_play_id: Some(pid_u32(100)),
            play_count: Some(60),
            matched_count: None,
            started_at_ms: Some(base_ms + 5_000_000),
            started_date: Some("2024-03-01".into()),
            started_utc_offset_minutes: Some(0),
            ended_at_ms: Some(base_ms + 5_060_000),
            omitted_before: Some(10),
            omitted_after: Some(20),
            plays: vec![
                mk_timed_play(111, base_ms + 5_011_000, false),
                mk_timed_play(112, base_ms + 5_012_000, false),
            ],
        })
        .unwrap();

        let mut feed = DayFeed::default();
        feed.set_initial_page(FeedTarget::Date(d), vec![s1, s2], None, None);

        // Play in session 2 BEFORE loaded plays -> picks (s2, Before), never touches s1.
        let target_before = FeedTarget::AroundPlay {
            play_id: pid_u32(105),
            fallback_date: d,
            session_key: Some(pid_u32(100)),
            anchor_ms: Some(base_ms + 5_005_000),
        };
        assert_eq!(
            feed.seek_gap_for(&target_before),
            Some((pid_u32(100), MoreSide::Before))
        );

        // Play in session 2 AFTER loaded plays -> picks (s2, After), never touches s1.
        let target_after = FeedTarget::AroundPlay {
            play_id: pid_u32(140),
            fallback_date: d,
            session_key: Some(pid_u32(100)),
            anchor_ms: Some(base_ms + 5_040_000),
        };
        assert_eq!(
            feed.seek_gap_for(&target_after),
            Some((pid_u32(100), MoreSide::After))
        );

        // Play timestamp inside already-loaded range of s2 (no gap there) -> None, never probes s1!
        let target_missing = FeedTarget::AroundPlay {
            play_id: pid_u32(111),
            fallback_date: d,
            session_key: Some(pid_u32(100)),
            anchor_ms: Some(base_ms + 5_011_500),
        };
        assert_eq!(feed.seek_gap_for(&target_missing), None);
    }
}
