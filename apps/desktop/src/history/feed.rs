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
    HistorySession, HistorySessionPage, HistorySessionParams, HistorySessionPlay, HistorySubject,
    PlayId,
};

use super::flow::{
    CalendarDate, format_local_time, join_times, local_date_from_ms, local_minute_fraction,
};
use super::{HistoryWhat, RiverFeed};
use crate::problem::Problem;
use crate::words::plural;

mod cursor {
    use ritornel_contract::{HistorySessions, PlayCursor};

    /// Where the hub said a `history.sessions` answer can be paged on from. Only
    /// an answer makes one, so the page never sends a cursor of its own making.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::history) struct PageCursor(PlayCursor);

    impl PageCursor {
        /// The answer's `(older, newer)` cursors.
        pub(in crate::history) fn of(answer: &HistorySessions) -> (Option<Self>, Option<Self>) {
            (answer.older.map(Self), answer.newer.map(Self))
        }

        pub(in crate::history) fn wire(self) -> PlayCursor {
            self.0
        }
    }
}

pub(super) use self::cursor::PageCursor;

/// Sessions requested per `history.sessions` page.
pub(super) const FEED_PAGE_SESSIONS: u32 = 15;
/// Plays requested per `history.session` expansion page.
pub(super) const SESSION_EXPAND_LIMIT: u32 = 500;
/// Plays read on each side of one looked up by its ID: more than a screenful.
pub(super) const AROUND_PLAYS: u32 = 100;
/// How far from a play that has gone to look for one to stand in for it.
const STAND_INS: usize = 8;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum MiddleSide {
    AfterLeft,
    BeforeRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum GapTarget {
    Before,
    Middle {
        left: PlayId,
        right: PlayId,
        side: MiddleSide,
    },
    After,
}

impl GapTarget {
    pub(super) fn same_gap(self, other: Self) -> bool {
        match (self, other) {
            (Self::Before, Self::Before) | (Self::After, Self::After) => true,
            (
                Self::Middle {
                    left: l1,
                    right: r1,
                    ..
                },
                Self::Middle {
                    left: l2,
                    right: r2,
                    ..
                },
            ) => l1 == l2 && r1 == r2,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FeedTarget {
    Date {
        date: CalendarDate,
        nearest_if_empty: bool,
        anchor_ms: Option<i64>,
    },
    AroundPlay {
        play_id: PlayId,
        fallback_date: CalendarDate,
        session_key: Option<PlayId>,
        nearest_if_empty: bool,
        anchor_ms: Option<i64>,
    },
    Nearest {
        cursor: PageCursor,
        older: bool,
        fallback_date: CalendarDate,
    },
}

/// Chronological sort key matching the server's `PlayKey::sort_key`
/// (`(dated, played_at_ms, play_id)`), with undated plays sorting before dated.
type ChronKey = (bool, Option<i64>, [u8; 16]);

const LOWEST_ID: [u8; 16] = [0; 16];
const HIGHEST_ID: [u8; 16] = [u8::MAX; 16];

/// The time between two plays, neither of them included.
type Stretch = (ChronKey, ChronKey);

/// What the reader has opened, as stretches of time. They outlast the sessions they
/// were opened in, which a refresh can split, join, or hand over in two answers.
#[derive(Default)]
struct Opened(Vec<Stretch>);

impl Opened {
    fn add(&mut self, (from, to): Stretch) {
        if !self.0.iter().any(|(a, b)| *a <= from && to <= *b) {
            self.0.retain(|(a, b)| *a < from || to < *b);
            self.0.push((from, to));
        }
    }

    fn meets(&self, (from, to): Stretch) -> bool {
        self.0.iter().any(|(a, b)| *a < to && from < *b)
    }
}

fn chron_key(at_ms: Option<i64>, play_id: PlayId) -> ChronKey {
    (at_ms.is_some(), at_ms, *play_id.as_bytes())
}

fn play_key(play: &HistorySessionPlay) -> ChronKey {
    let play = &play.play.play;
    chron_key(play.played_at_ms, play.play_id)
}

fn cursor_key(cursor: PageCursor) -> ChronKey {
    let at = cursor.wire();
    chron_key(at.played_at_ms, at.play_id)
}

/// Query shape for one page of a server-truth Day feed refresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RefreshQuery {
    Newest,
    AroundPlay(PlayId),
    Date(CalendarDate),
    Before(PageCursor),
    After(PageCursor),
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
            Self::Date { date, .. }
            | Self::AroundPlay {
                fallback_date: date,
                ..
            }
            | Self::Nearest {
                fallback_date: date,
                ..
            } => date,
        }
    }

    pub(super) fn simple_date(date: CalendarDate) -> Self {
        Self::Date {
            date,
            nearest_if_empty: false,
            anchor_ms: None,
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
    /// Cached date of the session's first matched play when scoped, so evicting
    /// leading plays via `trim_front` does not shift the session's filing date.
    pub first_match_date: Option<CalendarDate>,
    /// Server-issued `olderPlayId` anchor for the next older page in this session.
    pub older_play_id: Option<PlayId>,
    /// Server-issued `newerPlayId` anchor for the next newer page in this session.
    pub newer_play_id: Option<PlayId>,
    /// Open inter-window gaps keyed by right-hand play ID (`Some(n)` = exact
    /// count from server, `None` = unknown count from server; absent = closed).
    pub middle_gaps: Vec<(PlayId, Option<u64>)>,
    pub expand_errors: Vec<(GapTarget, Problem)>,
}

pub(super) fn play_calendar_date(play: &HistorySessionPlay) -> Option<CalendarDate> {
    let p = &play.play.play;
    p.local_date
        .as_deref()
        .and_then(CalendarDate::parse_ymd)
        .or_else(|| local_date_from_ms(p.played_at_ms?, p.utc_offset_minutes))
}

fn session_unscoped_filed_date(
    session: &HistorySession,
    start_date: Option<CalendarDate>,
) -> Option<CalendarDate> {
    if let Some(d) = start_date {
        return Some(d);
    }
    if let Some(d) = session
        .started_date
        .as_deref()
        .and_then(CalendarDate::parse_ymd)
    {
        return Some(d);
    }
    let first = session.plays.first().map(|p| &p.play.play);
    let first_date = first
        .and_then(|p| p.local_date.as_deref())
        .and_then(CalendarDate::parse_ymd);
    let start_off = session
        .started_utc_offset_minutes
        .or_else(|| first.and_then(|p| p.utc_offset_minutes));
    if session.omitted_before == Some(0) {
        return first_date.or_else(|| {
            let ms = session.started_at_ms?;
            local_date_from_ms(ms, start_off)
        });
    }
    if let Some(ms) = session.started_at_ms
        && let Some(d) = local_date_from_ms(ms, start_off)
    {
        return Some(d);
    }
    first_date
}

/// Shared session filing rule used by both the Day scroll and the All-time
/// `Latest plays` rail: files scoped sessions under their first matched play's
/// local date and unscoped sessions under their true start date.
pub(super) fn session_filed_date(
    session: &HistorySession,
    start_date: Option<CalendarDate>,
    first_match_date: Option<CalendarDate>,
    scoped: bool,
) -> Option<CalendarDate> {
    if scoped
        && let Some(d) = first_match_date.or_else(|| {
            session
                .plays
                .iter()
                .find(|p| p.matched == Some(true))
                .and_then(play_calendar_date)
        })
    {
        return Some(d);
    }
    session_unscoped_filed_date(session, start_date)
}

pub(super) fn session_last_date(session: &HistorySession) -> Option<CalendarDate> {
    let last = session.plays.last().map(|p| &p.play.play);
    let last_date = last
        .and_then(|p| p.local_date.as_deref())
        .and_then(CalendarDate::parse_ymd);
    if session.omitted_after == Some(0) {
        return last_date.or_else(|| {
            let ms = session.ended_at_ms?;
            local_date_from_ms(ms, last.and_then(|p| p.utc_offset_minutes))
        });
    }
    if let Some(ms) = session.ended_at_ms
        && let Some(d) = local_date_from_ms(ms, last.and_then(|p| p.utc_offset_minutes))
    {
        return Some(d);
    }
    last_date
}

/// Shared session time-range formatter (`start – end`) used by both Day session
/// headers and the All-time `Latest plays` rail.
pub(super) fn session_time_range(
    session: &HistorySession,
    start_date: Option<CalendarDate>,
    hour12: bool,
    include_dates_if_overnight: bool,
) -> Option<String> {
    let first_play = session.plays.first().map(|p| &p.play.play);
    let last_play = session.plays.last().map(|p| &p.play.play);
    let first_date = session_unscoped_filed_date(session, start_date);
    let last_date = session_last_date(session);
    let overnight = include_dates_if_overnight
        && first_date.is_some()
        && last_date.is_some()
        && first_date != last_date;

    let start_ms = session.started_at_ms.or_else(|| {
        (session.omitted_before == Some(0))
            .then(|| first_play.and_then(|p| p.played_at_ms))
            .flatten()
    });
    let end_ms = session.ended_at_ms.or_else(|| {
        (session.omitted_after == Some(0))
            .then(|| last_play.and_then(|p| p.played_at_ms))
            .flatten()
    });
    let start_off = session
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

    let start = start_ms.and_then(|ms| Some((ms, fmt(ms, start_off, first_date)?)));
    let end = end_ms.and_then(|ms| Some((ms, fmt(ms, end_off, last_date)?)));
    match (start, end) {
        (Some(a), Some(b)) => Some(join_times(a, b)),
        (Some((_, a)), None) => Some(format!("{a} – …")),
        (None, Some((_, b))) => Some(format!("… – {b}")),
        (None, None) => None,
    }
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
        let first_match_date = session
            .plays
            .iter()
            .find(|p| p.matched == Some(true))
            .and_then(play_calendar_date);
        let middle_gaps: Vec<(PlayId, Option<u64>)> = session
            .plays
            .iter()
            .skip(1)
            .filter_map(|p| {
                p.omitted_before
                    .filter(|&n| n > 0)
                    .map(|n| (p.play.play.play_id, Some(n)))
            })
            .collect();
        Some(Self {
            key,
            session,
            start_date,
            first_match_date,
            older_play_id: None,
            newer_play_id: None,
            middle_gaps,
            expand_errors: Vec::new(),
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

    /// The last play's key. Where the hub left that play out only its instant is
    /// known, and `hidden` stands for its ID: the lowest puts this session at or
    /// before any play there, the highest at or after.
    fn end_chron_key(&self, hidden: [u8; 16]) -> ChronKey {
        let last = self.session.plays.last().map(|p| &p.play.play);
        let at_ms = self
            .session
            .ended_at_ms
            .or_else(|| last?.played_at_ms)
            .or(self.session.started_at_ms);
        if self.session.omitted_after == Some(0) {
            chron_key(at_ms, last.map_or(self.key, |p| p.play_id))
        } else {
            (at_ms.is_some(), at_ms, hidden)
        }
    }

    /// Whether a play at `ms` falls inside this session, which no other can.
    fn spans(&self, ms: i64) -> bool {
        let (_, start, _) = self.start_chron_key();
        let (_, end, _) = self.end_chron_key(LOWEST_ID);
        start.is_some_and(|s| s <= ms) && end.is_some_and(|e| ms <= e)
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

    /// Date this session is filed under for unscoped (all-music) sessions.
    pub(super) fn filed_date(&self) -> Option<CalendarDate> {
        session_unscoped_filed_date(&self.session, self.start_date)
    }

    /// Date this session is filed under in the feed: when `scoped` (music
    /// chosen), files under the first matched play's date (preserved across
    /// front trimming) so an overnight session whose first match falls after
    /// midnight belongs to that match's day; falls back to [`Self::filed_date`].
    pub(super) fn filed_date_for(&self, scoped: bool) -> Option<CalendarDate> {
        session_filed_date(
            &self.session,
            self.start_date,
            self.first_match_date,
            scoped,
        )
    }

    fn first_loaded_match_date(&self) -> Option<CalendarDate> {
        self.session
            .plays
            .iter()
            .find(|p| p.matched == Some(true))
            .and_then(play_calendar_date)
    }

    pub(super) fn expand_anchor_play_id(&self) -> Option<PlayId> {
        self.session
            .session_start_play_id
            .or_else(|| self.session.plays.first().map(|p| p.play.play.play_id))
    }

    /// Builds the `history.session` request params and exclusive anchor play ID
    /// for expanding `target` (using `beforePlayId`/`afterPlayId` and, for
    /// middle gaps, `untilPlayId`).
    pub(super) fn expand_params(
        &self,
        target: GapTarget,
        subject: Option<HistorySubject>,
        limit: u32,
    ) -> Option<(HistorySessionParams, Option<PlayId>)> {
        let limit = Some(limit);
        match target {
            GapTarget::Before => {
                if let Some(anchor) = self
                    .older_play_id
                    .or_else(|| self.session.plays.first().map(|p| p.play.play.play_id))
                {
                    Some((
                        HistorySessionParams {
                            play_id: None,
                            subject,
                            before_play_id: Some(anchor),
                            after_play_id: None,
                            until_play_id: None,
                            limit,
                        },
                        Some(anchor),
                    ))
                } else {
                    Some((
                        HistorySessionParams {
                            play_id: Some(self.expand_anchor_play_id()?),
                            subject,
                            before_play_id: None,
                            after_play_id: None,
                            until_play_id: None,
                            limit,
                        },
                        None,
                    ))
                }
            }
            GapTarget::After => {
                if let Some(anchor) = self
                    .newer_play_id
                    .or_else(|| self.session.plays.last().map(|p| p.play.play.play_id))
                {
                    Some((
                        HistorySessionParams {
                            play_id: None,
                            subject,
                            before_play_id: None,
                            after_play_id: Some(anchor),
                            until_play_id: None,
                            limit,
                        },
                        Some(anchor),
                    ))
                } else {
                    Some((
                        HistorySessionParams {
                            play_id: Some(self.expand_anchor_play_id()?),
                            subject,
                            before_play_id: None,
                            after_play_id: None,
                            until_play_id: None,
                            limit,
                        },
                        None,
                    ))
                }
            }
            GapTarget::Middle {
                left,
                right,
                side: MiddleSide::AfterLeft,
            } => Some((
                HistorySessionParams {
                    play_id: None,
                    subject,
                    before_play_id: None,
                    after_play_id: Some(left),
                    until_play_id: Some(right),
                    limit,
                },
                Some(left),
            )),
            GapTarget::Middle {
                left,
                right,
                side: MiddleSide::BeforeRight,
            } => Some((
                HistorySessionParams {
                    play_id: None,
                    subject,
                    before_play_id: Some(right),
                    after_play_id: None,
                    until_play_id: Some(left),
                    limit,
                },
                Some(right),
            )),
        }
    }

    fn set_middle_gap(&mut self, right: PlayId, count: Option<u64>) {
        if let Some((_, slot)) = self.middle_gaps.iter_mut().find(|(id, _)| *id == right) {
            *slot = count;
        } else {
            self.middle_gaps.push((right, count));
        }
    }

    fn remove_middle_gap(&mut self, right: PlayId) -> Option<Option<u64>> {
        let pos = self.middle_gaps.iter().position(|(id, _)| *id == right)?;
        Some(self.middle_gaps.swap_remove(pos).1)
    }

    /// Returns `None` if `row_idx` is contiguous with the previous row,
    /// `Some(Some(n))` for an exact gap of `n` omitted plays, or `Some(None)`
    /// for an unknown inter-window gap count.
    pub(super) fn middle_gap_at(&self, row_idx: usize) -> Option<Option<u64>> {
        if row_idx == 0 {
            return None;
        }
        let pid = self.session.plays.get(row_idx)?.play.play.play_id;
        self.middle_gaps
            .iter()
            .find(|(id, _)| *id == pid)
            .map(|(_, count)| *count)
    }

    /// Current exclusive boundary `PlayId` for `target`, shared between
    /// `expand_params` and `apply_page` so late answers after a trim or gap
    /// change are dropped cleanly.
    pub(super) fn expand_anchor(&self, target: GapTarget) -> Option<PlayId> {
        match target {
            GapTarget::Before => self
                .older_play_id
                .or_else(|| self.session.plays.first().map(|p| p.play.play.play_id)),
            GapTarget::After => self
                .newer_play_id
                .or_else(|| self.session.plays.last().map(|p| p.play.play.play_id)),
            GapTarget::Middle {
                left,
                side: MiddleSide::AfterLeft,
                ..
            } => Some(left),
            GapTarget::Middle {
                right,
                side: MiddleSide::BeforeRight,
                ..
            } => Some(right),
        }
    }

    pub(super) fn has_more(&self, target: GapTarget) -> bool {
        match target {
            GapTarget::Before => self.session.omitted_before != Some(0),
            GapTarget::After => self.session.omitted_after != Some(0),
            GapTarget::Middle { left, right, .. } => {
                let Some(l_idx) = self
                    .session
                    .plays
                    .iter()
                    .position(|p| p.play.play.play_id == left)
                else {
                    return false;
                };
                let r_idx = l_idx + 1;
                self.session
                    .plays
                    .get(r_idx)
                    .is_some_and(|p| p.play.play.play_id == right)
                    && self.middle_gap_at(r_idx).is_some()
            }
        }
    }

    /// The whole session, and a little beyond where its ends are not known.
    fn stretch(&self) -> Stretch {
        let plays = &self.session.plays;
        let first = plays.first().map_or(self.start_chron_key(), play_key);
        let last = plays.last().map_or(first, play_key);
        let before_first = (first.0, first.1, LOWEST_ID);
        let after_last = (last.0, last.1, HIGHEST_ID);
        (
            self.start_chron_key().min(before_first),
            self.end_chron_key(HIGHEST_ID).max(after_last),
        )
    }

    /// What a gap hides: between the plays on either side of it, or out to an end
    /// of the session.
    fn gap_stretch(&self, target: GapTarget) -> Stretch {
        let plays = &self.session.plays;
        let key = |id| {
            plays
                .iter()
                .find(|p| p.play.play.play_id == id)
                .map(play_key)
        };
        let (left, right) = match target {
            GapTarget::Before => (None, plays.first().map(play_key)),
            GapTarget::After => (plays.last().map(play_key), None),
            GapTarget::Middle { left, right, .. } => (key(left), key(right)),
        };
        let (start, end) = self.stretch();
        (left.unwrap_or(start), right.unwrap_or(end))
    }

    fn show_excerpt(&mut self, excerpt: &Excerpt) -> bool {
        let shown = excerpt.plays.len() as u64;
        let hidden = excerpt.omitted_before.zip(excerpt.omitted_after);
        let total = hidden.map(|(before, after)| before + shown + after);
        if let (Some(total), Some(count)) = (total, self.session.play_count)
            && total != count
        {
            return false;
        }
        self.session.plays.clone_from(&excerpt.plays);
        self.session.omitted_before = excerpt.omitted_before;
        self.session.omitted_after = excerpt.omitted_after;
        self.older_play_id = excerpt.older;
        self.newer_play_id = excerpt.newer;
        self.middle_gaps.clear();
        self.expand_errors.clear();
        true
    }

    pub(super) fn expand_error(&self, target: GapTarget) -> Option<&Problem> {
        self.expand_errors
            .iter()
            .find(|(t, _)| t.same_gap(target))
            .map(|(_, p)| p)
    }

    pub(super) fn clear_expand_error(&mut self, target: GapTarget) {
        self.expand_errors.retain(|(t, _)| !t.same_gap(target));
    }

    pub(super) fn set_expand_retrying(&mut self, target: GapTarget, retrying: bool) {
        if let Some((_, p)) = self
            .expand_errors
            .iter_mut()
            .find(|(t, _)| t.same_gap(target))
        {
            p.retrying = retrying;
        }
    }

    pub(super) fn record_expand_error(&mut self, target: GapTarget, detail: String, now: i64) {
        if let Some((_, existing)) = self
            .expand_errors
            .iter_mut()
            .find(|(t, _)| t.same_gap(target))
        {
            *existing = Problem::after(Some(existing), detail, now);
        } else {
            self.expand_errors
                .push((target, Problem::after(None, detail, now)));
        }
    }

    /// Merges one server `history.session` page for `target`, adopting the
    /// server's own `olderPlayId`/`newerPlayId` and `omittedBefore`/`omittedAfter`
    /// directly. Drops late answers whose `sent_anchor` no longer matches the
    /// session's current boundary (e.g. after a trim) without mutating state.
    pub(super) fn apply_page(
        &mut self,
        target: GapTarget,
        sent_anchor: Option<PlayId>,
        page: HistorySessionPage,
    ) -> ApplyOutcome {
        if !self.has_more(target) || self.expand_anchor(target) != sent_anchor {
            return ApplyOutcome::Stale;
        }
        self.session.session_start_play_id = page
            .session_start_play_id
            .or(self.session.session_start_play_id);
        self.session.started_at_ms = page.started_at_ms.or(self.session.started_at_ms);
        self.session.started_date = page
            .started_date
            .clone()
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
        self.session.matched_count = page.matched_count.or(self.session.matched_count);

        match target {
            GapTarget::Middle { left, right, side } => {
                return self.apply_middle_page(left, right, side, sent_anchor, page);
            }
            GapTarget::Before | GapTarget::After => {
                let returned_anchor = if target == GapTarget::Before {
                    page.older_play_id
                } else {
                    page.newer_play_id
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
                if returned_anchor.is_some() && (fresh.is_empty() || returned_anchor == sent_anchor)
                {
                    return ApplyOutcome::NoProgress;
                }
                self.clear_expand_error(target);

                if target == GapTarget::Before {
                    if let Some(earlier_match) = fresh
                        .iter()
                        .find(|p| p.matched == Some(true))
                        .and_then(play_calendar_date)
                    {
                        self.first_match_date = Some(
                            self.first_match_date
                                .map_or(earlier_match, |prev| prev.min(earlier_match)),
                        );
                    }
                    if !fresh.is_empty() {
                        let mut combined =
                            Vec::with_capacity(fresh.len() + self.session.plays.len());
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
                } else {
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
        }
        ApplyOutcome::Applied
    }

    fn apply_middle_page(
        &mut self,
        left: PlayId,
        right: PlayId,
        side: MiddleSide,
        sent_anchor: Option<PlayId>,
        page: HistorySessionPage,
    ) -> ApplyOutcome {
        let target = GapTarget::Middle { left, right, side };
        let Some(left_idx) = self
            .session
            .plays
            .iter()
            .position(|p| p.play.play.play_id == left)
        else {
            return ApplyOutcome::Stale;
        };
        let right_idx = left_idx + 1;
        if self
            .session
            .plays
            .get(right_idx)
            .is_none_or(|p| p.play.play.play_id != right)
        {
            return ApplyOutcome::Stale;
        }
        let (returned_anchor, remaining) = match side {
            MiddleSide::AfterLeft => (page.newer_play_id, page.omitted_after),
            MiddleSide::BeforeRight => (page.older_play_id, page.omitted_before),
        };
        let closed = returned_anchor.is_none() || remaining == Some(0);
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
        if !closed && (fresh.is_empty() || returned_anchor == sent_anchor) {
            return ApplyOutcome::NoProgress;
        }
        self.clear_expand_error(target);
        let added = fresh.len();
        if added > 0 {
            self.session.plays.splice(right_idx..right_idx, fresh);
        }
        self.remove_middle_gap(right);
        if !closed {
            let gap_right = match side {
                MiddleSide::AfterLeft => right,
                MiddleSide::BeforeRight => {
                    let first = self.session.plays.get(right_idx);
                    first.map_or(right, |p| p.play.play.play_id)
                }
            };
            self.set_middle_gap(gap_right, remaining);
        }
        ApplyOutcome::Applied
    }

    pub(super) fn trim_front(&mut self, drop_count: usize) {
        if drop_count == 0 || drop_count >= self.session.plays.len() {
            return;
        }
        // Preserve the true session start date and first matched date before evicting plays.
        if self.start_date.is_none() && self.session.omitted_before == Some(0) {
            self.start_date = self.filed_date();
        }
        if self.first_match_date.is_none() {
            self.first_match_date = self.first_loaded_match_date();
        }
        let mut hidden_sum = drop_count as u64;
        let mut any_unknown = self.session.omitted_before.is_none();
        let gap_ids: Vec<PlayId> = self
            .session
            .plays
            .get(1..=drop_count)
            .map(|slice| slice.iter().map(|p| p.play.play.play_id).collect())
            .unwrap_or_default();
        for pid in gap_ids {
            if let Some(gap) = self.remove_middle_gap(pid) {
                match gap {
                    Some(g) => hidden_sum = hidden_sum.saturating_add(g),
                    None => any_unknown = true,
                }
            }
        }
        self.session.plays.drain(..drop_count);
        if let Some(first) = self.session.plays.first() {
            let pid = first.play.play.play_id;
            self.remove_middle_gap(pid);
        }
        self.session.omitted_before = if any_unknown {
            None
        } else {
            self.session
                .omitted_before
                .map(|n| n.saturating_add(hidden_sum))
        };
        self.older_play_id = None;
    }

    pub(super) fn trim_back(&mut self, drop_count: usize) {
        if drop_count == 0 || drop_count >= self.session.plays.len() {
            return;
        }
        let keep = self.session.plays.len() - drop_count;
        let mut hidden_sum = drop_count as u64;
        let mut any_unknown = self.session.omitted_after.is_none();
        let dropped_ids: Vec<PlayId> = self
            .session
            .plays
            .get(keep..)
            .map(|slice| slice.iter().map(|p| p.play.play.play_id).collect())
            .unwrap_or_default();
        for pid in dropped_ids {
            if let Some(gap) = self.remove_middle_gap(pid) {
                match gap {
                    Some(g) => hidden_sum = hidden_sum.saturating_add(g),
                    None => any_unknown = true,
                }
            }
        }
        self.session.plays.truncate(keep);
        self.session.omitted_after = if any_unknown {
            None
        } else {
            self.session
                .omitted_after
                .map(|n| n.saturating_add(hidden_sum))
        };
        self.newer_play_id = None;
    }

    pub(super) fn continuation_label(&self, hour12: bool) -> String {
        let first_play = self.session.plays.first().map(|p| &p.play.play);
        let first_date = self.filed_date();
        let start_ms = self.session.started_at_ms.or_else(|| {
            (self.session.omitted_before == Some(0))
                .then(|| first_play.and_then(|p| p.played_at_ms))
                .flatten()
        });
        let start_off = self
            .session
            .started_utc_offset_minutes
            .or_else(|| first_play.and_then(|p| p.utc_offset_minutes));
        let clock = start_ms.and_then(|ms| format_local_time(ms, start_off, hour12));
        match (first_date, clock) {
            (Some(d), Some(t)) => format!("Session continued from {}, {t}", d.short_month_day()),
            (None, Some(t)) => format!("Session continued from {t}"),
            _ => "Session continued".to_owned(),
        }
    }

    pub(super) fn header_labels(&self, hour12: bool) -> (String, Option<String>) {
        let times = session_time_range(&self.session, self.start_date, hour12, true)
            .unwrap_or_else(|| "Undated".to_owned());
        let count = self.session.play_count.map(|n| plural(n, "play"));
        (times, count)
    }
}

#[derive(Clone, Debug)]
pub(super) struct FeedPage {
    pub sessions: Vec<FeedSession>,
    // `None` inside the feed marks an edge a refresh cut, which is no place to
    // page from; at either end of the feed, that the hub has nothing further.
    pub older: Option<PageCursor>,
    pub newer: Option<PageCursor>,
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
    SessionContinuation {
        date: CalendarDate,
        label: String,
    },
    MidnightDivider {
        date: CalendarDate,
    },
    MoreRow {
        session_key: PlayId,
        target: GapTarget,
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
            Self::SessionContinuation { .. } => 36.,
            Self::MidnightDivider { .. } => 34.,
            Self::MoreRow { .. } => 38.,
            Self::PlayRow { .. } => 44.,
        }
    }

    pub(super) fn date(&self) -> Option<CalendarDate> {
        match *self {
            Self::DayHeading { date, .. }
            | Self::EmptyDayNotice { date }
            | Self::SessionContinuation { date, .. }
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

/// A reading position a refresh took off the page.
#[derive(Clone, Debug)]
pub(super) struct Displaced {
    /// The play being read, then its neighbours, nearest first, each to stand
    /// where that play stood should those before it turn out to be gone.
    pub anchors: VecDeque<FeedAnchor>,
    /// The scroll top the refresh left the reader at.
    pub left_at: f32,
}

/// Plays of one session read outwards from one of them, wherever in the session
/// that is.
#[derive(Clone, Debug)]
pub(super) struct Excerpt {
    /// The play it was read outwards from.
    play_ms: Option<i64>,
    /// Left out by the hub when the session starts too far back.
    session: Option<PlayId>,
    plays: Vec<HistorySessionPlay>,
    omitted_before: Option<u64>,
    omitted_after: Option<u64>,
    older: Option<PlayId>,
    newer: Option<PlayId>,
}

impl Excerpt {
    /// Joins the plays before `play` with those from it on, read after the last
    /// of them. `None` if the session changed in between.
    pub(super) fn around(
        play: PlayId,
        before: HistorySessionPage,
        from: HistorySessionPage,
    ) -> Option<Self> {
        let first = &from.plays.first()?.play.play;
        if first.play_id != play {
            return None;
        }
        let play_ms = first.played_at_ms;
        let mut plays = before.plays;
        plays.extend(from.plays);
        Some(Self {
            play_ms,
            session: from.session_start_play_id,
            plays,
            omitted_before: before.omitted_before,
            omitted_after: from.omitted_after,
            older: before.older_play_id,
            newer: from.newer_play_id,
        })
    }
}

/// What a refresh answer covers, by the plays at its two ends, each included or
/// not. An end that is open reaches past every session.
struct Window {
    lo: Option<(ChronKey, bool)>,
    hi: Option<(ChronKey, bool)>,
}

impl Window {
    fn of(
        query: RefreshQuery,
        incoming: &[FeedSession],
        older: Option<PageCursor>,
        newer: Option<PageCursor>,
    ) -> Self {
        let lo = older.and_then(|c| match query {
            RefreshQuery::After(q) => Some((cursor_key(q), false)),
            _ => incoming
                .first()
                .map(|f| (f.start_chron_key(), true))
                .or(Some((cursor_key(c), false))),
        });
        let hi = newer.and_then(|c| match query {
            RefreshQuery::Before(q) => Some((cursor_key(q), false)),
            _ => incoming
                .last()
                .map(|l| (l.end_chron_key(HIGHEST_ID), true))
                .or(Some((cursor_key(c), false))),
        });
        Self { lo, hi }
    }

    fn before(&self, s: &FeedSession) -> bool {
        self.lo.is_some_and(|(k, inc)| {
            let end = s.end_chron_key(LOWEST_ID);
            if inc { end < k } else { end <= k }
        })
    }

    fn after(&self, s: &FeedSession) -> bool {
        self.hi.is_some_and(|(k, inc)| {
            let start = s.start_chron_key();
            if inc { start > k } else { start >= k }
        })
    }

    /// Whether the answer stands in for a loaded session.
    fn replaces(&self, s: &FeedSession, incoming: &[FeedSession]) -> bool {
        incoming.iter().any(|i| s.shares_play_with(i)) || (!self.before(s) && !self.after(s))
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
    pub empty_older: Option<PageCursor>,
    pub empty_newer: Option<PageCursor>,
    pub items: Vec<FeedItem>,
    pub offsets: Vec<f32>,
    pub total_height: f32,
    pub narrow_layout: bool,
    pub settled: bool,
    pub initial: RiverFeed<()>,
    pub older_read: RiverFeed<PageCursor>,
    pub newer_read: RiverFeed<PageCursor>,
    pub refresh_read: RiverFeed<()>,
    /// Whether the loaded sessions are to be refreshed: from when a refresh is
    /// first wanted until it is complete, which is to say until the change it is
    /// for is shown and the reader is back on their play, or has been told that it
    /// could not be reached.
    pub refresh_due: bool,
    /// Where the reader was when a refresh hid the play they were on. Held until
    /// that play is found or known to be gone, or the reader moves.
    pub displaced: Option<Displaced>,
    pub expand_tasks: Vec<((PlayId, GapTarget), Task<()>)>,
    opened: Opened,
    /// Optional focused play highlighted when arriving from Latest plays or a
    /// play-row subject click; cleared when leaving or scrolling to another day.
    pub marked_play: Option<PlayId>,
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
            refresh_due: false,
            displaced: None,
            expand_tasks: Vec::new(),
            opened: Opened::default(),
            marked_play: None,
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

    pub(super) fn is_expanding(&self, session_key: PlayId, target: GapTarget) -> bool {
        self.expand_tasks
            .iter()
            .any(|((k, t), _)| *k == session_key && t.same_gap(target))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.empty_day.is_none()
    }

    pub(super) fn total_plays(&self) -> usize {
        self.pages.iter().map(FeedPage::play_count).sum()
    }

    pub(super) fn older_cursor(&self) -> Option<PageCursor> {
        self.pages.front().map_or(self.empty_older, |p| p.older)
    }

    pub(super) fn newer_cursor(&self) -> Option<PageCursor> {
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
                for (_, problem) in &mut session.expand_errors {
                    problem.retrying = false;
                }
            }
        }
    }

    /// Forgets that the reads of its two ends and its gaps failed, so that each is
    /// read again once it is near the screen. Returns whether any had.
    pub(super) fn forget_failures(&mut self) -> bool {
        let mut any = false;
        for edge in [&mut self.older_read, &mut self.newer_read] {
            any |= edge.problem.take().is_some();
        }
        for session in self.pages.iter_mut().flat_map(|p| &mut p.sessions) {
            any |= !session.expand_errors.is_empty();
            session.expand_errors.clear();
        }
        any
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
        self.marked_play = None;
        self.initial.reset();
        self.older_read.reset();
        self.newer_read.reset();
        self.refresh_read.reset();
        self.refresh_due = false;
        self.displaced = None;
        self.expand_tasks.clear();
        self.opened = Opened::default();
    }

    /// Notes that the reader opened a gap. Any gap within what it hides now is
    /// filled again as scrolling nears it, whatever a refresh makes of the session.
    pub(super) fn mark_opened(&mut self, key: PlayId, target: GapTarget) {
        if let Some(stretch) = self.session(key).map(|s| s.gap_stretch(target)) {
            self.opened.add(stretch);
        }
    }

    pub(super) fn is_opened(&self, key: PlayId, target: GapTarget) -> bool {
        let session = self.session(key);
        session.is_some_and(|s| self.opened.meets(s.gap_stretch(target)))
    }

    /// Forgets the displaced play once the reader has moved from where a
    /// refresh left them: where they went is what to keep.
    pub(super) fn reader_at(&mut self, top: f32) {
        self.displaced
            .take_if(|place| (top - place.left_at).abs() > 0.5);
    }

    /// The play or row to keep in place: the displaced play if there is one,
    /// or else what is on screen.
    pub(super) fn reading_anchor(&self, scroll_top: f32) -> Option<FeedAnchor> {
        let displaced = self.displaced.as_ref().and_then(|d| d.anchors.front());
        displaced
            .cloned()
            .or_else(|| self.capture_anchor(scroll_top))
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

    /// Applies one `history.session` answer to the session it was asked for.
    /// An answer with plays another loaded session shows is out of step with
    /// the page: the two have joined, and the refresh for that will say so.
    pub(super) fn apply_gap_page(
        &mut self,
        key: PlayId,
        target: GapTarget,
        sent_anchor: Option<PlayId>,
        page: HistorySessionPage,
    ) -> Option<ApplyOutcome> {
        let others = self.pages.iter().flat_map(|p| p.sessions.iter());
        let mut shown = others
            .filter(|s| s.key != key)
            .flat_map(|s| s.session.plays.iter());
        if shown.any(|p| {
            let id = p.play.play.play_id;
            page.plays.iter().any(|q| q.play.play.play_id == id)
        }) {
            return Some(ApplyOutcome::Stale);
        }
        let session = self.session_mut(key)?;
        let outcome = session.apply_page(target, sent_anchor, page);
        // Where the session's end is not known, what is left hidden lies further out
        // than what was opened.
        if session.has_more(target) {
            self.mark_opened(key, target);
        }
        Some(outcome)
    }

    /// Shows `excerpt` as what is loaded of its session, with everything else in
    /// that session a gap on either side. Returns whether the session is loaded
    /// and still the one the excerpt was read from.
    pub(super) fn show_excerpt(&mut self, excerpt: &Excerpt) -> bool {
        let key = excerpt
            .session
            .and_then(|start| self.session_by_key_or_start(start))
            .or_else(|| {
                let mut sessions = self.pages.iter().flat_map(|p| p.sessions.iter());
                sessions.find(|s| excerpt.play_ms.is_some_and(|ms| s.spans(ms)))
            })
            .map(|s| s.key);
        let Some(key) = key else { return false };
        let shown = self
            .session_mut(key)
            .is_some_and(|s| s.show_excerpt(excerpt));
        if shown {
            self.expand_tasks.retain(|((k, _), _)| *k != key);
            let whole = self.session(key).map(FeedSession::stretch);
            whole.into_iter().for_each(|whole| self.opened.add(whole));
        }
        shown
    }

    /// Whether a refresh answer would take `play` off the page.
    pub(super) fn would_hide(
        &self,
        play: PlayId,
        query: RefreshQuery,
        incoming: &[FeedSession],
        older: Option<PageCursor>,
        newer: Option<PageCursor>,
    ) -> bool {
        let shows = |s: &FeedSession| {
            let mut plays = s.session.plays.iter();
            plays.any(|p| p.play.play.play_id == play)
        };
        let window = Window::of(query, incoming, older, newer);
        let mut loaded = self.pages.iter().flat_map(|p| p.sessions.iter());
        !incoming.iter().any(shows) && loaded.any(|s| shows(s) && window.replaces(s, incoming))
    }

    /// Whether `play` is loaded, rather than behind a gap or not at all.
    pub(super) fn shows(&self, play: PlayId) -> bool {
        let mut plays = self
            .pages
            .iter()
            .flat_map(|p| p.sessions.iter())
            .flat_map(|s| s.session.plays.iter());
        plays.any(|p| p.play.play.play_id == play)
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
    /// the server's version, dropping any loaded session inside it that the
    /// server no longer returns. What was read into a session's gaps goes too:
    /// nothing in the answer would tell if it had changed.
    pub(super) fn apply_refresh_page(
        &mut self,
        query: RefreshQuery,
        incoming: Vec<FeedSession>,
        older: Option<PageCursor>,
        newer: Option<PageCursor>,
        fallback_date: CalendarDate,
    ) -> RefreshOutcome {
        if self.pages.is_empty() {
            self.set_initial_page(
                FeedTarget::simple_date(fallback_date),
                incoming,
                older,
                newer,
            );
            return RefreshOutcome {
                disjoint: false,
                has_before: false,
                has_after: false,
            };
        }

        let window = Window::of(query, &incoming, older, newer);
        let before = |s: &FeedSession| window.before(s);
        let in_window = |s: &FeedSession| window.replaces(s, &incoming);

        if (window.lo.is_some() || window.hi.is_some())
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
            let loaded = page.sessions.len();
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
                    newer: page.newer.filter(|_| b_ses.len() == loaded),
                    sessions: b_ses,
                });
            }
            if !a_ses.is_empty() {
                after_pages.push(FeedPage {
                    older: page.older.filter(|_| a_ses.len() == loaded),
                    newer: page.newer,
                    sessions: a_ses,
                });
            }
        }

        let replacement = incoming;
        self.expand_tasks.retain(|((k, _), _)| {
            before_pages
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
                .any(|s| s.filed_date_for(self.what != HistoryWhat::All) == Some(empty))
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
    pub(super) fn drop_beyond_cursor(&mut self, dir: FeedDir, cursor: PageCursor) {
        let bound = cursor_key(cursor);
        let mut kept = VecDeque::new();
        for mut page in std::mem::take(&mut self.pages) {
            page.sessions.retain(|s| match dir {
                FeedDir::Older => s.end_chron_key(LOWEST_ID) >= bound,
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

    /// The trailing gap that may hold `date`'s first play: that of the last
    /// session filed on or before it that has one.
    pub(super) fn gap_before_date(&self, date: CalendarDate) -> Option<PlayId> {
        let scoped = self.what != HistoryWhat::All;
        let mut sessions = self.pages.iter().flat_map(|p| p.sessions.iter());
        sessions
            .rfind(|fs| {
                fs.has_more(GapTarget::After)
                    && fs.filed_date_for(scoped).is_none_or(|filed| filed <= date)
            })
            .map(|fs| fs.key)
    }

    pub(super) fn set_initial_page(
        &mut self,
        target: FeedTarget,
        sessions: Vec<FeedSession>,
        older: Option<PageCursor>,
        newer: Option<PageCursor>,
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
        older: Option<PageCursor>,
        newer: Option<PageCursor>,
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
        let scoped = self.what != HistoryWhat::All;
        let first_date = self
            .pages
            .front()
            .and_then(|p| p.sessions.first())
            .and_then(|s| s.filed_date_for(scoped));
        let last_date = self
            .pages
            .back()
            .and_then(|p| p.sessions.last())
            .and_then(|s| s.filed_date_for(scoped));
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
        let scoped = self.what != HistoryWhat::All;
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
                let filed = fs.filed_date_for(scoped);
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
                        target: GapTarget::Before,
                        date: filed,
                        omitted: fs.session.omitted_before,
                        loading: self.is_expanding(fs.key, GapTarget::Before),
                        error: fs.expand_error(GapTarget::Before).cloned(),
                    });
                }

                let mut prev_play_date = filed;
                let mut prev_play_id: Option<PlayId> = None;
                for (row_idx, play) in fs.session.plays.iter().enumerate() {
                    let play_id = play.play.play.play_id;
                    let play_date = play
                        .play
                        .play
                        .local_date
                        .as_deref()
                        .and_then(CalendarDate::parse_ymd);
                    if let Some(omitted) = fs.middle_gap_at(row_idx)
                        && let Some(left) = prev_play_id
                    {
                        let target = GapTarget::Middle {
                            left,
                            right: play_id,
                            side: MiddleSide::AfterLeft,
                        };
                        items.push(FeedItem::MoreRow {
                            session_key: fs.key,
                            target,
                            date: play_date.or(prev_play_date),
                            omitted,
                            loading: self.is_expanding(fs.key, target),
                            error: fs.expand_error(target).cloned(),
                        });
                    }
                    if let Some(pd) = play_date
                        && prev_play_date.is_some_and(|prev| pd > prev)
                    {
                        let continued_match = scoped
                            && last_heading_date != Some(pd)
                            && fs.session.plays.get(row_idx..).is_some_and(|rest| {
                                rest.iter().any(|p| {
                                    p.matched == Some(true)
                                        && p.play
                                            .play
                                            .local_date
                                            .as_deref()
                                            .and_then(CalendarDate::parse_ymd)
                                            == Some(pd)
                                })
                            });
                        if continued_match {
                            items.push(FeedItem::DayHeading {
                                date: pd,
                                plays: day_plays(pd),
                                first_in_feed: first_heading,
                            });
                            items.push(FeedItem::SessionContinuation {
                                date: pd,
                                label: fs.continuation_label(hour12),
                            });
                            first_heading = false;
                            last_heading_date = Some(pd);
                        } else {
                            items.push(FeedItem::MidnightDivider { date: pd });
                        }
                        prev_play_date = Some(pd);
                    }
                    let frac = play.play.play.played_at_ms.and_then(|ms| {
                        local_minute_fraction(ms, play.play.play.utc_offset_minutes)
                    });
                    items.push(FeedItem::PlayRow {
                        loc: (page_idx, ses_idx, row_idx),
                        play_id,
                        date: play_date.or(prev_play_date),
                        minute_fraction: frac,
                    });
                    prev_play_id = Some(play_id);
                }

                if fs.session.omitted_after != Some(0) {
                    items.push(FeedItem::MoreRow {
                        session_key: fs.key,
                        target: GapTarget::After,
                        date: prev_play_date.or(filed),
                        omitted: fs.session.omitted_after,
                        loading: self.is_expanding(fs.key, GapTarget::After),
                        error: fs.expand_error(GapTarget::After).cloned(),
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

    /// Where `date` stands if it is the empty day the page landed on. The first
    /// play below it is another day's, and going back to that would lose it.
    pub(super) fn empty_day_anchor(
        &self,
        date: CalendarDate,
        scroll_top: f32,
    ) -> Option<FeedAnchor> {
        let key = FeedAnchorKey::EmptyDay(self.empty_day.filter(|d| *d == date)?);
        let offset = self.offset_of(&key)? - scroll_top;
        Some(FeedAnchor {
            key,
            session_key: None,
            play_ms: None,
            offset,
        })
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

    /// [`Self::capture_anchor`], then the plays nearest it, nearest first, each
    /// at the same offset, to stand in for one that has gone.
    pub(super) fn capture_reading(&self, scroll_top: f32) -> VecDeque<FeedAnchor> {
        let Some(anchor) = self.capture_anchor(scroll_top) else {
            return VecDeque::new();
        };
        let mut reading = VecDeque::from([anchor.clone()]);
        let FeedAnchorKey::Play(play) = anchor.key else {
            return reading;
        };
        let sessions = self.pages.iter().flat_map(|p| p.sessions.iter());
        let plays: Vec<_> = sessions
            .flat_map(|s| s.session.plays.iter().map(|p| (s.key, &p.play.play)))
            .collect();
        let Some(at) = plays.iter().position(|(_, p)| p.play_id == play) else {
            return reading;
        };
        for away in 1..=STAND_INS {
            for near in [at.checked_add(away), at.checked_sub(away)] {
                if let Some((session, p)) = near.and_then(|i| plays.get(i)) {
                    reading.push_back(FeedAnchor {
                        key: FeedAnchorKey::Play(p.play_id),
                        session_key: Some(*session),
                        play_ms: p.played_at_ms,
                        offset: anchor.offset,
                    });
                }
            }
        }
        reading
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

    /// Anchors to the nearest `PlayRow` at `scroll_top + READING_LINE_OFFSET`,
    /// preferring forward so standing on a `DayHeading` or `SessionHeader`
    /// anchors to its own first play rather than the previous session's last.
    pub(super) fn nearest_play_anchor(&self, scroll_top: f32) -> Option<(FeedAnchor, PlayId)> {
        if self.items.is_empty() {
            return None;
        }
        let idx = self.first_visible_index(scroll_top + READING_LINE_OFFSET);
        let play_at = |i: usize| match self.items.get(i)? {
            FeedItem::PlayRow { loc, play_id, .. } => Some((i, *loc, *play_id)),
            _ => None,
        };
        let (found_idx, loc, play_id) = (idx..self.items.len())
            .find_map(play_at)
            .or_else(|| (0..idx).rev().find_map(play_at))?;
        let y = self.offsets.get(found_idx).copied().unwrap_or(0.);
        let session_key = self
            .pages
            .get(loc.0)
            .and_then(|p| p.sessions.get(loc.1))
            .map(|s| s.key);
        let play_ms = self.play_at(loc).and_then(|p| p.play.play.played_at_ms);
        Some((
            FeedAnchor {
                key: FeedAnchorKey::Play(play_id),
                session_key,
                play_ms,
                offset: y - scroll_top,
            },
            play_id,
        ))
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
                // Never down to an edge a refresh cut: it would read as the end.
                let can_drop_front = cur_anchor > 1
                    && self.pages.get(1).is_some_and(|p| p.older.is_some())
                    && page_bounds
                        .get(front_dropped)
                        .is_some_and(|&(_, bottom)| bottom < scroll_top - self.trim_guard);
                let orig_back = page_bounds.len().saturating_sub(1 + back_dropped);
                let next_back = self.pages.len() - 2;
                let can_drop_back = cur_anchor + 2 < self.pages.len()
                    && self.pages.get(next_back).is_some_and(|p| p.newer.is_some())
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
        let scoped = self.what != HistoryWhat::All;
        let first_date = self
            .pages
            .front()
            .and_then(|p| p.sessions.first())
            .and_then(|s| s.filed_date_for(scoped));
        let last_date = self
            .pages
            .back()
            .and_then(|p| p.sessions.last())
            .and_then(|s| s.filed_date_for(scoped));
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
            let mut best: Option<(usize, usize, bool, usize)> = None;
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
                    let (is_front, avail) = if f >= b { (true, f) } else { (false, b) };
                    if avail > 0 && best.is_none_or(|(_, _, _, cur)| avail > cur) {
                        best = Some((p_idx, s_idx, is_front, avail));
                    }
                }
            }
            let Some((p_idx, s_idx, is_front, avail)) = best else {
                break;
            };
            let drop_n = need.min(avail);
            if let Some(ses) = self
                .pages
                .get_mut(p_idx)
                .and_then(|p| p.sessions.get_mut(s_idx))
            {
                if is_front {
                    ses.trim_front(drop_n);
                    self.opened.add(ses.gap_stretch(GapTarget::Before));
                    if let Some(slot) = front_avail.get_mut(p_idx).and_then(|r| r.get_mut(s_idx)) {
                        *slot = slot.saturating_sub(drop_n);
                    }
                } else {
                    ses.trim_back(drop_n);
                    self.opened.add(ses.gap_stretch(GapTarget::After));
                    if let Some(slot) = back_avail.get_mut(p_idx).and_then(|r| r.get_mut(s_idx)) {
                        *slot = slot.saturating_sub(drop_n);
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

    /// A cursor as the simulated hub would send it.
    fn issued(played_at_ms: Option<i64>, play_id: PlayId) -> PageCursor {
        let answer = ritornel_contract::HistorySessions {
            sessions: Vec::new(),
            older: Some(ritornel_contract::PlayCursor {
                played_at_ms,
                play_id,
            }),
            newer: None,
            library_revision: 1,
        };
        PageCursor::of(&answer).0.unwrap()
    }

    /// Any cursor, for a page the hub has more beyond.
    fn further() -> Option<PageCursor> {
        Some(issued(Some(1), Id::from_bytes([1; 16]).into()))
    }

    fn edge_cursor(session: &FeedSession, last: bool) -> Option<PageCursor> {
        let plays = &session.session.plays;
        let play = if last { plays.last() } else { plays.first() };
        play.map(|p| issued(p.play.play.played_at_ms, p.play.play.play_id))
    }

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

        feed.set_initial_page(FeedTarget::simple_date(dec31), vec![overnight], None, None);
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
        feed.set_initial_page(FeedTarget::simple_date(d), vec![ses], None, None);
        feed.rebuild_layout(false, true, |_| None);

        let mores: Vec<(GapTarget, Option<u64>)> = feed
            .items
            .iter()
            .filter_map(|item| match *item {
                FeedItem::MoreRow {
                    target, omitted, ..
                } => Some((target, omitted)),
                _ => None,
            })
            .collect();
        assert_eq!(
            mores,
            vec![(GapTarget::Before, None), (GapTarget::After, Some(120))]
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
            let older = Some(issued(
                Some(i64::from(p) * 1000),
                Id::from_bytes([p + 100; 16]).into(),
            ));
            let newer = Some(issued(
                Some(i64::from(p) * 1000 + 500),
                Id::from_bytes([p + 200; 16]).into(),
            ));
            let ses = mk_session(plays, Some(0), Some(0));
            if p == 0 {
                feed.set_initial_page(FeedTarget::simple_date(d), vec![ses], older, newer);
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
            feed.older_cursor().map(|c| c.wire().play_id),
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
        feed.set_initial_page(FeedTarget::simple_date(jan01), vec![with_start], None, None);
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
        let sent = unknown.expand_anchor(GapTarget::Before);
        let applied = unknown.apply_page(
            GapTarget::Before,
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
        feed.set_initial_page(FeedTarget::simple_date(d), vec![s1.clone()], None, None);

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
                    feed.set_initial_page(
                        FeedTarget::simple_date(d),
                        vec![ses],
                        further(),
                        further(),
                    );
                } else {
                    feed.insert_edge_page(FeedDir::Newer, vec![ses], further(), further());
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
                    feed.set_initial_page(
                        FeedTarget::simple_date(d),
                        vec![ses],
                        further(),
                        further(),
                    );
                } else {
                    feed.insert_edge_page(FeedDir::Newer, vec![ses], further(), further());
                }
            }
            feed.rebuild_layout(false, true, |_| None);
            feed
        };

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
                feed.set_initial_page(FeedTarget::simple_date(d), vec![ses], further(), further());
            } else {
                feed.insert_edge_page(FeedDir::Newer, vec![ses], further(), further());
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
        feed.set_initial_page(FeedTarget::simple_date(d1), vec![s1, s2], None, None);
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
        let cursor = |b: u8| issued(Some(i64::from(b) * 1000), Id::from_bytes([b; 16]).into());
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
            FeedTarget::simple_date(may10),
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

    fn mk_scoped_play(
        id_byte: u8,
        date: &str,
        hour: u32,
        minute: u32,
        session_start: bool,
        matched: bool,
        omitted_before: Option<u64>,
    ) -> HistorySessionPlay {
        let mut entry = mk_play(id_byte, date, hour, minute, session_start);
        entry.matched = Some(matched);
        entry.omitted_before = omitted_before;
        entry
    }

    fn test_subject_what() -> HistoryWhat {
        HistoryWhat::Subject(std::sync::Arc::new(super::super::ChosenMusic::new(
            ritornel_contract::HistorySubject::artist_key("alder".to_owned()),
            "Alder".to_owned(),
            None,
            None,
        )))
    }

    /// Deterministic simulated server holding multi-session subject history with
    /// leading, middle, and trailing gaps plus an optional unknown-count session.
    struct SimSubjectServer {
        sessions: Vec<Vec<HistorySessionPlay>>,
        unknown_ends: HashSet<usize>,
    }

    impl SimSubjectServer {
        fn build() -> Self {
            // 10 sessions across 2024-05-01..2024-05-10.
            // Session 4 (May 5) has 22 plays with matches at idx 5 and idx 17
            // (so 2 leading omitted, 8-play middle gap, 2 trailing omitted under ±2 context).
            // Session 5 (May 6) has unknown end counts (`omitted_before/after = None`).
            let mut sessions = Vec::new();
            let mut next_id: u16 = 1;
            let make_id = |n: u16| -> PlayId {
                let mut bytes = [0u8; 16];
                bytes[0..2].copy_from_slice(&n.to_be_bytes());
                Id::from_bytes(bytes).into()
            };
            for s in 0..10usize {
                let day = format!("2024-05-{:02}", s + 1);
                let count = if s == 4 { 22 } else { 8 };
                let mut plays = Vec::with_capacity(count);
                for p in 0..count {
                    let id = make_id(next_id);
                    next_id += 1;
                    let mut entry = mk_play(1, &day, 10, p as u32, p == 0);
                    entry.play.play.play_id = id;
                    entry.play.play.played_at_ms =
                        Some(1_714_521_600_000 + (s as i64) * 86_400_000 + (p as i64) * 60_000);
                    entry.matched = Some(if s == 4 {
                        p == 5 || p == 17
                    } else {
                        p == 2 || p == count - 2
                    });
                    entry.omitted_before = Some(0);
                    plays.push(entry);
                }
                sessions.push(plays);
            }
            let mut unknown_ends = HashSet::new();
            unknown_ends.insert(5);
            Self {
                sessions,
                unknown_ends,
            }
        }

        fn wire_session(&self, idx: usize) -> HistorySession {
            let full = &self.sessions[idx];
            let unknown = self.unknown_ends.contains(&idx);
            let mut kept = vec![false; full.len()];
            for (i, p) in full.iter().enumerate() {
                if p.matched == Some(true) {
                    let lo = i.saturating_sub(2);
                    let hi = (i + 2).min(full.len() - 1);
                    for slot in &mut kept[lo..=hi] {
                        *slot = true;
                    }
                }
            }
            let mut plays = Vec::new();
            let mut prev_kept: Option<usize> = None;
            let mut first_kept = 0usize;
            let mut last_kept = 0usize;
            for (i, p) in full.iter().enumerate() {
                if !kept[i] {
                    continue;
                }
                if prev_kept.is_none() {
                    first_kept = i;
                }
                last_kept = i;
                let mut row = p.clone();
                row.omitted_before = Some(match prev_kept {
                    None => 0,
                    Some(prev) => (i - prev - 1) as u64,
                });
                plays.push(row);
                prev_kept = Some(i);
            }
            HistorySession {
                session_start_play_id: (!unknown).then(|| full[0].play.play.play_id),
                started_at_ms: (!unknown).then(|| full[0].play.play.played_at_ms).flatten(),
                started_date: (!unknown)
                    .then(|| full[0].play.play.local_date.clone())
                    .flatten(),
                started_utc_offset_minutes: (!unknown)
                    .then(|| full[0].play.play.utc_offset_minutes)
                    .flatten(),
                ended_at_ms: (!unknown)
                    .then(|| full.last().unwrap().play.play.played_at_ms)
                    .flatten(),
                play_count: (!unknown).then_some(full.len() as u64),
                matched_count: (!unknown)
                    .then(|| full.iter().filter(|p| p.matched == Some(true)).count() as u64),
                omitted_before: (!unknown).then_some(first_kept as u64),
                omitted_after: (!unknown).then_some((full.len() - 1 - last_kept) as u64),
                plays,
            }
        }

        fn cursor_of(play: &HistorySessionPlay) -> PageCursor {
            issued(play.play.play.played_at_ms, play.play.play.play_id)
        }

        fn sessions_page(
            &self,
            range: Range<usize>,
        ) -> (Vec<FeedSession>, Option<PageCursor>, Option<PageCursor>) {
            let list: Vec<FeedSession> = range
                .clone()
                .map(|i| FeedSession::from_wire(self.wire_session(i)).unwrap())
                .collect();
            let older = (range.start > 0).then(|| Self::cursor_of(&self.sessions[range.start][0]));
            let newer = (range.end < self.sessions.len())
                .then(|| Self::cursor_of(self.sessions[range.end - 1].last().unwrap()));
            (list, older, newer)
        }

        fn page_before(
            &self,
            cursor: PageCursor,
            limit: usize,
        ) -> (Vec<FeedSession>, Option<PageCursor>, Option<PageCursor>) {
            let idx = self
                .sessions
                .iter()
                .position(|s| {
                    s.iter()
                        .any(|p| p.play.play.play_id == cursor.wire().play_id)
                })
                .unwrap();
            let start = idx.saturating_sub(limit);
            self.sessions_page(start..idx)
        }

        fn page_after(
            &self,
            cursor: PageCursor,
            limit: usize,
        ) -> (Vec<FeedSession>, Option<PageCursor>, Option<PageCursor>) {
            let idx = self
                .sessions
                .iter()
                .position(|s| {
                    s.iter()
                        .any(|p| p.play.play.play_id == cursor.wire().play_id)
                })
                .unwrap();
            let start = idx + 1;
            let end = (start + limit).min(self.sessions.len());
            self.sessions_page(start..end)
        }

        fn session_page(&self, params: &HistorySessionParams) -> HistorySessionPage {
            let limit = params.limit.unwrap_or(500) as usize;
            let anchor_id = params
                .before_play_id
                .or(params.after_play_id)
                .or(params.play_id)
                .unwrap();
            let (s_idx, p_idx) = self
                .sessions
                .iter()
                .enumerate()
                .find_map(|(si, s)| {
                    s.iter()
                        .position(|p| p.play.play.play_id == anchor_id)
                        .map(|pi| (si, pi))
                })
                .unwrap();
            let full = &self.sessions[s_idx];
            let until_idx = params
                .until_play_id
                .and_then(|u| full.iter().position(|p| p.play.play.play_id == u));
            let (first_idx, last_idx, omitted_before, omitted_after, older_play_id, newer_play_id) =
                if params.before_play_id.is_some() {
                    let bound = until_idx.map_or(0, |u| u + 1);
                    let end = p_idx;
                    let start = end.saturating_sub(limit).max(bound);
                    let rem = (start - bound) as u64;
                    let older = (rem > 0).then(|| full[start].play.play.play_id);
                    (start, end, Some(rem), None, older, None)
                } else {
                    let bound = until_idx.unwrap_or(full.len());
                    let start = p_idx + 1;
                    let end = (start + limit).min(bound);
                    let rem = bound.saturating_sub(end) as u64;
                    let newer = (rem > 0 && end > start).then(|| full[end - 1].play.play.play_id);
                    (start, end, None, Some(rem), None, newer)
                };
            let slice = &full[first_idx..last_idx];
            HistorySessionPage {
                session_start_play_id: Some(full[0].play.play.play_id),
                started_at_ms: full[0].play.play.played_at_ms,
                started_date: full[0].play.play.local_date.clone(),
                started_utc_offset_minutes: full[0].play.play.utc_offset_minutes,
                ended_at_ms: full.last().unwrap().play.play.played_at_ms,
                play_count: Some(full.len() as u64),
                matched_count: Some(full.iter().filter(|p| p.matched == Some(true)).count() as u64),
                omitted_before,
                omitted_after,
                plays: slice.to_vec(),
                older_play_id,
                newer_play_id,
                library_revision: 1,
            }
        }
    }

    fn assert_matches_sim_server(feed: &DayFeed, srv: &SimSubjectServer) {
        assert!(feed.pages.len() <= feed.max_pages);
        assert!(feed.total_plays() <= feed.max_plays);
        let mut seen_sessions = HashSet::new();
        let mut prev_s_idx: Option<usize> = None;
        for page in &feed.pages {
            for fs in &page.sessions {
                let s_idx = srv
                    .sessions
                    .iter()
                    .position(|s| {
                        s.iter()
                            .any(|p| p.play.play.play_id == fs.session.plays[0].play.play.play_id)
                    })
                    .unwrap();
                assert!(seen_sessions.insert(s_idx), "duplicate session {s_idx}");
                if let Some(prev) = prev_s_idx {
                    assert_eq!(s_idx, prev + 1, "skipped or reordered session");
                }
                prev_s_idx = Some(s_idx);
                let full = &srv.sessions[s_idx];
                let mut prev_pi: Option<usize> = None;
                for (ri, play) in fs.session.plays.iter().enumerate() {
                    let pi = full
                        .iter()
                        .position(|p| p.play.play.play_id == play.play.play.play_id)
                        .unwrap();
                    if let Some(prev) = prev_pi {
                        assert!(pi > prev, "non-monotonic play in session {s_idx}");
                        let expected_gap = (pi - prev - 1) as u64;
                        match fs.middle_gap_at(ri) {
                            None => assert_eq!(
                                expected_gap, 0,
                                "missing middle gap at session {s_idx} row {ri}"
                            ),
                            Some(Some(g)) => assert_eq!(
                                g, expected_gap,
                                "middle gap mismatch at session {s_idx} row {ri}"
                            ),
                            Some(None) => assert!(expected_gap > 0),
                        }
                    } else if let Some(ob) = fs.session.omitted_before {
                        assert_eq!(
                            ob as usize, pi,
                            "leading omitted mismatch in session {s_idx}"
                        );
                    }
                    prev_pi = Some(pi);
                }
                if let Some(oa) = fs.session.omitted_after {
                    let last_pi = prev_pi.unwrap();
                    assert_eq!(
                        oa as usize,
                        full.len() - 1 - last_pi,
                        "trailing omitted mismatch in session {s_idx}"
                    );
                }
            }
        }
    }

    #[test]
    fn simulated_subject_server_sweep_with_gap_expansions_and_all_completion_orders() {
        let srv = SimSubjectServer::build();
        let what = test_subject_what();
        let may5 = CalendarDate::parse_ymd("2024-05-05").unwrap();

        // Sweep across three window sizes AND both middle-gap opening directions
        // (`AfterLeft`, `BeforeRight`, and alternating sides on the same gap).
        for middle_mode in [0u8, 1, 2] {
            for (max_pages, max_plays) in [(3, 30), (4, 60), (6, 160)] {
                let mut feed = DayFeed {
                    what: what.clone(),
                    max_pages,
                    max_plays,
                    trim_guard: 40.,
                    expand_limit: 3,
                    ..DayFeed::default()
                };
                let (init, older, newer) = srv.sessions_page(4..6);
                feed.set_initial_page(FeedTarget::simple_date(may5), init, older, newer);
                feed.rebuild_layout(false, true, |_| None);
                assert_matches_sim_server(&feed, &srv);

                // Session 5 must preserve unknown end counts (`None`), never fabricating 0.
                let s5_key = feed.pages[0].sessions[1].key;
                assert_eq!(feed.session(s5_key).unwrap().session.omitted_before, None);
                assert_eq!(feed.session(s5_key).unwrap().session.omitted_after, None);

                // Expand session 4's Before, multi-page Middle (8 plays in 3 pages of 3),
                // and After.
                let s4_key = feed.pages[0].sessions[0].key;
                for step in 0..8usize {
                    let side = match middle_mode {
                        0 => MiddleSide::AfterLeft,
                        1 => MiddleSide::BeforeRight,
                        _ if step.is_multiple_of(2) => MiddleSide::AfterLeft,
                        _ => MiddleSide::BeforeRight,
                    };
                    let target = {
                        let fs = feed.session(s4_key).unwrap();
                        if fs.has_more(GapTarget::Before) {
                            Some(GapTarget::Before)
                        } else if let Some(mid) = (1..fs.session.plays.len()).find_map(|i| {
                            fs.middle_gap_at(i).map(|_| GapTarget::Middle {
                                left: fs.session.plays[i - 1].play.play.play_id,
                                right: fs.session.plays[i].play.play.play_id,
                                side,
                            })
                        }) {
                            Some(mid)
                        } else if fs.has_more(GapTarget::After) {
                            Some(GapTarget::After)
                        } else {
                            None
                        }
                    };
                    let Some(t) = target else { break };
                    let (params, anchor) = feed
                        .session(s4_key)
                        .unwrap()
                        .expand_params(t, None, 3)
                        .unwrap();
                    let page = srv.session_page(&params);
                    assert_eq!(
                        feed.session_mut(s4_key)
                            .unwrap()
                            .apply_page(t, anchor, page),
                        ApplyOutcome::Applied
                    );
                    feed.rebuild_layout(false, true, |_| None);
                    feed.trim_distant(0., 300.);
                    feed.rebuild_layout(false, true, |_| None);
                    assert_matches_sim_server(&feed, &srv);
                }

                // Sweep down to true newer end.
                while let Some(cur) = feed.newer_cursor() {
                    let (list, o, n) = srv.page_after(cur, 2);
                    feed.insert_edge_page(FeedDir::Newer, list, o, n);
                    feed.rebuild_layout(false, true, |_| None);
                    let bottom = (feed.total_height - 200.).max(0.);
                    feed.trim_distant(bottom, 200.);
                    feed.rebuild_layout(false, true, |_| None);
                    assert_matches_sim_server(&feed, &srv);
                }
                assert_eq!(feed.newer_cursor(), None);

                // Sweep all the way back up to true older end.
                while let Some(cur) = feed.older_cursor() {
                    let (list, o, n) = srv.page_before(cur, 2);
                    feed.insert_edge_page(FeedDir::Older, list, o, n);
                    feed.rebuild_layout(false, true, |_| None);
                    feed.trim_distant(0., 200.);
                    feed.rebuild_layout(false, true, |_| None);
                    assert_matches_sim_server(&feed, &srv);
                }
                assert_eq!(feed.older_cursor(), None);
            }
        }

        // Verify all 6 permutations of concurrent (Before, Middle, After) + (Older, Newer)
        // completion orders produce the exact same play sequence and gap counts.
        let orders: [[u8; 5]; 6] = [
            [0, 1, 2, 3, 4],
            [2, 1, 0, 4, 3],
            [1, 0, 2, 3, 4],
            [3, 4, 1, 2, 0],
            [4, 2, 3, 0, 1],
            [1, 4, 0, 3, 2],
        ];
        for side in [MiddleSide::AfterLeft, MiddleSide::BeforeRight] {
            let mut expected_ids: Option<Vec<Vec<PlayId>>> = None;
            for order in orders {
                let mut feed = DayFeed {
                    what: what.clone(),
                    max_pages: 10,
                    max_plays: 500,
                    ..DayFeed::default()
                };
                let (init, older, newer) = srv.sessions_page(4..5);
                feed.set_initial_page(FeedTarget::simple_date(may5), init, older, newer);
                let s4_key = feed.pages[0].sessions[0].key;
                let ((bp, ba), mid_target, (mp, ma), (ap, aa)) = {
                    let fs = feed.session(s4_key).unwrap();
                    let mid_t = (1..fs.session.plays.len())
                        .find_map(|i| {
                            fs.middle_gap_at(i).map(|_| GapTarget::Middle {
                                left: fs.session.plays[i - 1].play.play.play_id,
                                right: fs.session.plays[i].play.play.play_id,
                                side,
                            })
                        })
                        .unwrap();
                    (
                        fs.expand_params(GapTarget::Before, None, 10).unwrap(),
                        mid_t,
                        fs.expand_params(mid_t, None, 10).unwrap(),
                        fs.expand_params(GapTarget::After, None, 10).unwrap(),
                    )
                };
                let p_before = srv.session_page(&bp);
                let p_mid = srv.session_page(&mp);
                let p_after = srv.session_page(&ap);
                let e_older = srv.page_before(older.unwrap(), 2);
                let e_newer = srv.page_after(newer.unwrap(), 2);

                for step in order {
                    match step {
                        0 => assert_eq!(
                            feed.session_mut(s4_key).unwrap().apply_page(
                                GapTarget::Before,
                                ba,
                                p_before.clone()
                            ),
                            ApplyOutcome::Applied
                        ),
                        1 => assert_eq!(
                            feed.session_mut(s4_key).unwrap().apply_page(
                                mid_target,
                                ma,
                                p_mid.clone()
                            ),
                            ApplyOutcome::Applied
                        ),
                        2 => assert_eq!(
                            feed.session_mut(s4_key).unwrap().apply_page(
                                GapTarget::After,
                                aa,
                                p_after.clone()
                            ),
                            ApplyOutcome::Applied
                        ),
                        3 => feed.insert_edge_page(
                            FeedDir::Older,
                            e_older.0.clone(),
                            e_older.1,
                            e_older.2,
                        ),
                        _ => feed.insert_edge_page(
                            FeedDir::Newer,
                            e_newer.0.clone(),
                            e_newer.1,
                            e_newer.2,
                        ),
                    }
                    feed.rebuild_layout(false, true, |_| None);
                    assert_matches_sim_server(&feed, &srv);
                }
                let got: Vec<Vec<PlayId>> = feed
                    .pages
                    .iter()
                    .flat_map(|p| p.sessions.iter())
                    .map(|s| {
                        s.session
                            .plays
                            .iter()
                            .map(|e| e.play.play.play_id)
                            .collect()
                    })
                    .collect();
                if let Some(exp) = &expected_ids {
                    assert_eq!(&got, exp, "side={side:?} order={order:?} diverged");
                } else {
                    expected_ids = Some(got);
                }
            }
        }
    }

    #[test]
    fn scoped_overnight_session_files_under_first_match_and_draws_continuation() {
        let d1 = CalendarDate::parse_ymd("2024-05-01").unwrap();
        let d2 = CalendarDate::parse_ymd("2024-05-02").unwrap();
        let d3 = CalendarDate::parse_ymd("2024-05-03").unwrap();
        let d4 = CalendarDate::parse_ymd("2024-05-04").unwrap();

        // Session A: only context plays on May 1, first match on May 2 -> files under May 2!
        let ses_a = mk_session(
            vec![
                mk_scoped_play(1, "2024-05-01", 23, 50, true, false, Some(0)),
                mk_scoped_play(2, "2024-05-02", 0, 5, false, true, Some(0)),
            ],
            Some(0),
            Some(0),
        );
        // Session B: match on May 2 (23:45) AND match on May 3 (00:10) with a middle gap ->
        // files under May 2 AND draws DayHeading(May 3) + SessionContinuation!
        let ses_b = mk_session(
            vec![
                mk_scoped_play(10, "2024-05-02", 23, 45, true, true, Some(0)),
                mk_scoped_play(11, "2024-05-02", 23, 50, false, false, Some(0)),
                mk_scoped_play(12, "2024-05-03", 0, 10, false, true, Some(4)),
            ],
            Some(0),
            Some(0),
        );
        // Session C: match on May 3 (23:45), trailing context only on May 4 -> MidnightDivider.
        let ses_c = mk_session(
            vec![
                mk_scoped_play(20, "2024-05-03", 23, 45, true, true, Some(0)),
                mk_scoped_play(21, "2024-05-04", 0, 10, false, false, Some(0)),
            ],
            Some(0),
            Some(0),
        );

        let mut feed = DayFeed {
            what: test_subject_what(),
            ..DayFeed::default()
        };
        feed.set_initial_page(
            FeedTarget::simple_date(d2),
            vec![ses_a, ses_b, ses_c],
            None,
            None,
        );
        feed.rebuild_layout(false, true, |_| None);

        // No May 1 heading (Session A's first match is May 2).
        assert!(
            !feed
                .items
                .iter()
                .any(|i| matches!(i, FeedItem::DayHeading { date, .. } if *date == d1))
        );
        // May 3 has DayHeading + SessionContinuation.
        assert!(
            feed.items
                .iter()
                .any(|i| matches!(i, FeedItem::DayHeading { date, .. } if *date == d3))
        );
        assert!(feed.items.iter().any(|i| matches!(
            i,
            FeedItem::SessionContinuation { date, label }
                if *date == d3 && label.starts_with("Session continued from ")
        )));
        // May 4 has only a MidnightDivider (no matches on May 4).
        assert!(
            feed.items
                .iter()
                .any(|i| matches!(i, FeedItem::MidnightDivider { date } if *date == d4))
        );
        assert!(
            !feed
                .items
                .iter()
                .any(|i| matches!(i, FeedItem::SessionContinuation { date, .. } if *date == d4))
        );
    }

    #[test]
    fn trimming_across_middle_gap_preserves_exact_or_unknown_omitted_count() {
        let mut fs = mk_session(
            vec![
                mk_scoped_play(1, "2024-05-01", 10, 0, true, true, Some(0)),
                mk_scoped_play(2, "2024-05-01", 10, 5, false, true, Some(7)),
                mk_scoped_play(3, "2024-05-01", 10, 10, false, true, Some(3)),
            ],
            Some(2),
            Some(4),
        );
        // Drop first play across known gap of 7 -> omitted_before becomes 2 + 1 + 7 = 10,
        // and middle_gaps no longer contains the new leading play.
        fs.trim_front(1);
        assert_eq!(fs.session.omitted_before, Some(10));
        assert_eq!(fs.middle_gap_at(0), None);

        // Mark remaining middle gap unknown, then drop across it -> omitted_before becomes None!
        let p3_id = fs.session.plays[1].play.play.play_id;
        fs.set_middle_gap(p3_id, None);
        fs.trim_front(1);
        assert_eq!(fs.session.omitted_before, None);
        assert_eq!(fs.middle_gap_at(0), None);
    }

    #[test]
    fn middle_gap_uses_server_omitted_and_supports_both_sides_and_unknown_counts() {
        let left = mk_scoped_play(1, "2024-05-01", 10, 0, true, true, Some(0));
        let mut right = mk_scoped_play(10, "2024-05-01", 10, 30, false, true, Some(4));
        right.play.play.played_at_ms = None;
        right.position = None;
        let left_id = left.play.play.play_id;
        let right_id = right.play.play.play_id;
        let target_fwd = GapTarget::Middle {
            left: left_id,
            right: right_id,
            side: MiddleSide::AfterLeft,
        };

        // 1. Non-terminal page that repeats sent anchor errors and leaves session intact.
        let mut fs_same = mk_session(vec![left.clone(), right.clone()], Some(0), Some(0));
        let mid1 = mk_scoped_play(2, "2024-05-01", 10, 5, false, false, None);
        let (_, anchor) = fs_same.expand_params(target_fwd, None, 2).unwrap();
        let res = fs_same.apply_page(
            target_fwd,
            anchor,
            HistorySessionPage {
                session_start_play_id: Some(left_id),
                play_count: None,
                matched_count: None,
                started_at_ms: None,
                started_date: None,
                started_utc_offset_minutes: None,
                ended_at_ms: None,
                omitted_before: None,
                omitted_after: Some(3),
                plays: vec![mid1.clone()],
                older_play_id: None,
                newer_play_id: anchor,
                library_revision: 1,
            },
        );
        assert_eq!(
            res,
            ApplyOutcome::NoProgress,
            "repeated anchor on middle gap must return NoProgress"
        );
        assert_eq!(fs_same.session.plays.len(), 2);

        // 2. Unknown count from server (`omitted_after: None`, non-null `newer_play_id`)
        //    is preserved directly as `Some(None)` (never guessed via client arithmetic),
        //    even when `right` is undated; closing from the opposite side (`BeforeRight`)
        //    sends `beforePlayId = right, untilPlayId = new_left` and closes cleanly.
        let mut fs = mk_session(vec![left, right], Some(0), Some(0));
        let mid2 = mk_scoped_play(3, "2024-05-01", 10, 10, false, false, None);
        let mid2_id = mid2.play.play.play_id;
        let (params_fwd, anchor_fwd) = fs.expand_params(target_fwd, None, 2).unwrap();
        assert_eq!(params_fwd.after_play_id, Some(left_id));
        assert_eq!(params_fwd.until_play_id, Some(right_id));
        assert_eq!(
            fs.apply_page(
                target_fwd,
                anchor_fwd,
                HistorySessionPage {
                    session_start_play_id: Some(left_id),
                    play_count: None,
                    matched_count: None,
                    started_at_ms: None,
                    started_date: None,
                    started_utc_offset_minutes: None,
                    ended_at_ms: None,
                    omitted_before: None,
                    omitted_after: None,
                    plays: vec![mid1, mid2],
                    older_play_id: None,
                    newer_play_id: Some(mid2_id),
                    library_revision: 1,
                },
            ),
            ApplyOutcome::Applied
        );
        assert_eq!(fs.session.plays.len(), 4);
        assert_eq!(fs.middle_gap_at(3), Some(None));

        let mid3 = mk_scoped_play(4, "2024-05-01", 10, 15, false, false, None);
        let target_bwd = GapTarget::Middle {
            left: mid2_id,
            right: right_id,
            side: MiddleSide::BeforeRight,
        };
        let (params_bwd, anchor_bwd) = fs.expand_params(target_bwd, None, 2).unwrap();
        assert_eq!(params_bwd.before_play_id, Some(right_id));
        assert_eq!(params_bwd.until_play_id, Some(mid2_id));
        assert_eq!(
            fs.apply_page(
                target_bwd,
                anchor_bwd,
                HistorySessionPage {
                    session_start_play_id: Some(left_id),
                    play_count: Some(5),
                    matched_count: Some(2),
                    started_at_ms: None,
                    started_date: None,
                    started_utc_offset_minutes: None,
                    ended_at_ms: None,
                    omitted_before: Some(0),
                    omitted_after: None,
                    plays: vec![mid3],
                    older_play_id: None,
                    newer_play_id: None,
                    library_revision: 1,
                },
            ),
            ApplyOutcome::Applied
        );
        assert_eq!(fs.session.plays.len(), 5);
        assert_eq!(fs.middle_gap_at(4), None);
    }

    #[test]
    fn continuation_label_uses_started_date_and_offset_across_dst() {
        // Session started 2024-11-02 at 23:30 EDT (-240 min = 2024-11-03 03:30 UTC),
        // leading plays omitted, first returned play is 2024-11-03 at 01:15 EST (-300 min).
        let start_utc_ms = jiff::tz::Offset::UTC
            .to_timestamp(jiff::civil::date(2024, 11, 3).at(3, 30, 0, 0))
            .unwrap()
            .as_millisecond();
        let mut p_est = mk_scoped_play(5, "2024-11-03", 1, 15, false, true, None);
        p_est.play.play.utc_offset_minutes = Some(-300);
        let fs = FeedSession::from_wire(HistorySession {
            session_start_play_id: Some(Id::from_bytes([1; 16]).into()),
            play_count: Some(12),
            matched_count: Some(2),
            started_at_ms: Some(start_utc_ms),
            started_date: Some("2024-11-02".into()),
            started_utc_offset_minutes: Some(-240),
            ended_at_ms: p_est.play.play.played_at_ms,
            omitted_before: Some(10),
            omitted_after: Some(0),
            plays: vec![p_est],
        })
        .unwrap();
        assert_eq!(fs.filed_date(), CalendarDate::parse_ymd("2024-11-02"));
        assert_eq!(
            fs.continuation_label(true),
            "Session continued from Nov 2, 11:30 pm"
        );
        assert_eq!(
            fs.continuation_label(false),
            "Session continued from Nov 2, 23:30"
        );
    }

    #[test]
    fn trim_front_preserves_first_match_date_on_scoped_overnight_session() {
        let dec31 = CalendarDate::parse_ymd("2024-12-31").unwrap();
        let mut fs = mk_session(
            vec![
                mk_scoped_play(1, "2024-12-31", 23, 50, true, false, None),
                mk_scoped_play(2, "2024-12-31", 23, 55, false, true, None),
                mk_scoped_play(3, "2025-01-01", 0, 10, false, true, None),
            ],
            Some(0),
            Some(0),
        );
        assert_eq!(fs.filed_date_for(true), Some(dec31));

        // Evict the Dec 31 plays, leaving only the Jan 1 match: filing date must stay Dec 31.
        fs.trim_front(2);
        assert_eq!(fs.session.plays.len(), 1);
        assert_eq!(fs.filed_date_for(true), Some(dec31));

        // Also verify trim_front saves `first_match_date` when it was not pre-populated.
        let mut uncached = mk_session(
            vec![
                mk_scoped_play(11, "2024-12-31", 23, 55, true, true, None),
                mk_scoped_play(12, "2025-01-01", 0, 10, false, true, None),
            ],
            Some(0),
            Some(0),
        );
        uncached.first_match_date = None;
        uncached.trim_front(1);
        assert_eq!(uncached.first_match_date, Some(dec31));
        assert_eq!(uncached.filed_date_for(true), Some(dec31));
    }

    #[test]
    fn randomized_gap_expand_trim_and_late_answers_never_drop_plays() {
        // True server session of 50 plays (1..=50) with two initial middle gaps
        // so Before, After, and Middle (AfterLeft + BeforeRight) are all exercised
        // under interleaved trims and out-of-order late answers.
        let total = 50usize;
        let base_ms = 1_715_335_200_000_i64;
        let all_plays: Vec<HistorySessionPlay> = (1..=total)
            .map(|i| {
                let mut p = mk_play(i as u8, "2024-05-10", 10, (i % 60) as u32, i == 1);
                p.play.play.played_at_ms = Some(base_ms + (i as i64) * 60_000);
                p
            })
            .collect();
        let play_idx = |id: PlayId| -> usize { id.as_bytes()[15] as usize - 1 };

        // Start with three islands: [10..13], [22..25], [35..38] (0-based indices).
        let mut init_plays = Vec::new();
        init_plays.extend(all_plays[10..13].iter().cloned());
        let mut p22 = all_plays[22].clone();
        p22.omitted_before = Some(9);
        init_plays.push(p22);
        init_plays.extend(all_plays[23..25].iter().cloned());
        let mut p35 = all_plays[35].clone();
        p35.omitted_before = Some(10);
        init_plays.push(p35);
        init_plays.extend(all_plays[36..38].iter().cloned());

        let init = HistorySession {
            session_start_play_id: Some(pid(1)),
            started_at_ms: Some(base_ms + 60_000),
            started_date: Some("2024-05-10".to_owned()),
            started_utc_offset_minutes: Some(0),
            ended_at_ms: Some(base_ms + (total as i64) * 60_000),
            play_count: Some(total as u64),
            matched_count: None,
            omitted_before: Some(10),
            omitted_after: Some((total - 38) as u64),
            plays: init_plays,
        };
        let mut fs = FeedSession::from_wire(init).unwrap();

        let make_page = |target: GapTarget, anchor: PlayId, limit: usize| -> HistorySessionPage {
            let mut page = HistorySessionPage {
                session_start_play_id: Some(pid(1)),
                started_at_ms: Some(base_ms + 60_000),
                started_date: Some("2024-05-10".to_owned()),
                started_utc_offset_minutes: Some(0),
                ended_at_ms: Some(base_ms + (total as i64) * 60_000),
                play_count: Some(total as u64),
                matched_count: None,
                plays: Vec::new(),
                older_play_id: None,
                newer_play_id: None,
                omitted_before: None,
                omitted_after: None,
                library_revision: 1,
            };
            match target {
                GapTarget::Before => {
                    let idx = play_idx(anchor);
                    let start = idx.saturating_sub(limit);
                    page.plays = all_plays[start..idx].to_vec();
                    page.older_play_id =
                        (start > 0).then(|| page.plays.first().unwrap().play.play.play_id);
                    page.omitted_before = Some(start as u64);
                }
                GapTarget::After => {
                    let idx = play_idx(anchor);
                    let start = idx + 1;
                    let end = (start + limit).min(total);
                    page.plays = all_plays[start..end].to_vec();
                    page.newer_play_id =
                        (end < total).then(|| page.plays.last().unwrap().play.play.play_id);
                    page.omitted_after = Some((total - end) as u64);
                }
                GapTarget::Middle {
                    left,
                    right,
                    side: MiddleSide::AfterLeft,
                } => {
                    let l = play_idx(left);
                    let r = play_idx(right);
                    let start = l + 1;
                    let end = (start + limit).min(r);
                    page.plays = all_plays[start..end].to_vec();
                    let rem = r.saturating_sub(end);
                    page.newer_play_id =
                        (rem > 0).then(|| page.plays.last().unwrap().play.play.play_id);
                    page.omitted_after = Some(rem as u64);
                }
                GapTarget::Middle {
                    left,
                    right,
                    side: MiddleSide::BeforeRight,
                } => {
                    let l = play_idx(left);
                    let r = play_idx(right);
                    let start = r.saturating_sub(limit).max(l + 1);
                    page.plays = all_plays[start..r].to_vec();
                    let rem = start.saturating_sub(l + 1);
                    page.older_play_id =
                        (rem > 0).then(|| page.plays.first().unwrap().play.play.play_id);
                    page.omitted_before = Some(rem as u64);
                }
            }
            page
        };

        let assert_invariants = |fs: &FeedSession| {
            assert!(!fs.session.plays.is_empty());
            let first = play_idx(fs.session.plays.first().unwrap().play.play.play_id);
            let last = play_idx(fs.session.plays.last().unwrap().play.play.play_id);
            assert_eq!(fs.session.omitted_before, Some(first as u64));
            assert_eq!(fs.session.omitted_after, Some((total - 1 - last) as u64));
            for i in 1..fs.session.plays.len() {
                let prev = play_idx(fs.session.plays[i - 1].play.play.play_id);
                let cur = play_idx(fs.session.plays[i].play.play.play_id);
                assert!(cur > prev, "plays must remain strictly ordered");
                let true_gap = (cur - prev - 1) as u64;
                if true_gap == 0 {
                    assert_eq!(
                        fs.middle_gap_at(i),
                        None,
                        "contiguous plays must not show a middle gap"
                    );
                } else {
                    assert_eq!(
                        fs.middle_gap_at(i),
                        Some(Some(true_gap)),
                        "missing plays between {prev} and {cur} must have exact middle gap"
                    );
                }
            }
        };

        let mut in_flight: Vec<(GapTarget, Option<PlayId>, HistorySessionPage)> = Vec::new();
        let mut rng = 0x5EED_CAFE_5678_u64;
        let mut next_u64 = || {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            rng >> 32
        };

        let mut stale_drops = 0usize;
        let mut applied_count = 0usize;

        for _ in 0..3_000 {
            match next_u64() % 5 {
                0 | 1 => {
                    // Collect all currently open gap targets (Before, After, and Middle).
                    let mut targets = Vec::new();
                    if fs.has_more(GapTarget::Before) {
                        targets.push(GapTarget::Before);
                    }
                    if fs.has_more(GapTarget::After) {
                        targets.push(GapTarget::After);
                    }
                    for i in 1..fs.session.plays.len() {
                        if fs.middle_gap_at(i).is_some() {
                            let left = fs.session.plays[i - 1].play.play.play_id;
                            let right = fs.session.plays[i].play.play.play_id;
                            let side = if next_u64() % 2 == 0 {
                                MiddleSide::AfterLeft
                            } else {
                                MiddleSide::BeforeRight
                            };
                            targets.push(GapTarget::Middle { left, right, side });
                        }
                    }
                    if !targets.is_empty() {
                        let target = targets[next_u64() as usize % targets.len()];
                        if let Some(anchor) = fs.expand_anchor(target) {
                            let limit = (next_u64() as usize % 4) + 1;
                            let page = make_page(target, anchor, limit);
                            in_flight.push((target, Some(anchor), page));
                        }
                    }
                }
                2 => {
                    if !in_flight.is_empty() {
                        let pick = next_u64() as usize % in_flight.len();
                        let (target, sent_anchor, page) = in_flight.swap_remove(pick);
                        let outcome = fs.apply_page(target, sent_anchor, page);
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
                    if fs.session.plays.len() > 5 {
                        let drop_n = (next_u64() as usize % (fs.session.plays.len() - 4)) + 1;
                        fs.trim_front(drop_n);
                    }
                }
                _ => {
                    if fs.session.plays.len() > 5 {
                        let drop_n = (next_u64() as usize % (fs.session.plays.len() - 4)) + 1;
                        fs.trim_back(drop_n);
                    }
                }
            }
            assert_invariants(&fs);
        }
        assert!(applied_count > 50, "expected real page applications");
        assert!(
            stale_drops > 20,
            "expected stale late answers across Before/After/Middle to be dropped"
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
            FeedTarget::simple_date(d),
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
            FeedTarget::simple_date(d),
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
            FeedTarget::simple_date(d),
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
            FeedTarget::simple_date(d),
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
            FeedTarget::simple_date(d),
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
            d,
        );
        assert_eq!(feed.pages[0].sessions.len(), 1);
        assert_eq!(feed.pages[0].sessions[0].session.plays.len(), 3);
        feed.apply_refresh_page(RefreshQuery::Newest, vec![], None, None, d);
        assert!(feed.pages.is_empty());
        assert_eq!(feed.empty_day, Some(d));

        // 7. Late play lands inside a session -> appears immediately.
        let mut feed = DayFeed::default();
        let before_late = vec![(1, base_ms + 60_000), (3, base_ms + 180_000)];
        feed.set_initial_page(
            FeedTarget::simple_date(d),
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
            FeedTarget::simple_date(d),
            vec![mk_session_from_plays(&old_s, 200)],
            None,
            None,
        );
        let newer_15: Vec<FeedSession> = (20..35_u32)
            .map(|i| mk_session_from_plays(&[(i, base_ms + i64::from(i) * 3_600_000)], 200))
            .collect();
        let older_cur = edge_cursor(newer_15.first().unwrap(), false);
        let outcome = feed.apply_refresh_page(RefreshQuery::Newest, newer_15, older_cur, None, d);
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
         -> (Vec<FeedSession>, Option<PageCursor>, Option<PageCursor>) {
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
                    let bound = cursor_key(c);
                    let matching: Vec<usize> = wired
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| s.end_chron_key(LOWEST_ID) < bound)
                        .map(|(i, _)| i)
                        .collect();
                    let start = matching.len().saturating_sub(PAGE_LIMIT);
                    matching[start..].to_vec()
                }
                RefreshQuery::After(c) => {
                    let bound = cursor_key(c);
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
                .then(|| edge_cursor(&wired[first_i], false))
                .flatten();
            let newer = (last_i + 1 < wired.len())
                .then(|| edge_cursor(&wired[last_i], true))
                .flatten();
            let res = slice_idx.into_iter().map(|i| wired[i].clone()).collect();
            (res, older, newer)
        };

        let mut feed = DayFeed::default();
        let initial_groups = group_sessions(&plays);
        let (init_s, init_o, init_n) = server_page(&initial_groups, RefreshQuery::Newest);
        feed.set_initial_page(FeedTarget::simple_date(d), init_s, init_o, init_n);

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
                        .find(|s| s.has_more(GapTarget::After))
                        && let Some(full) = groups.iter().find(|g| pid_u32(g[0].0) == fs.key)
                    {
                        let existing_len = fs.session.plays.len();
                        if full.len() > existing_len {
                            let rest: Vec<HistorySessionPlay> = full[existing_len..]
                                .iter()
                                .map(|&(id, ms)| mk_timed_play(id, ms, false))
                                .collect();
                            let sent = fs.expand_anchor(GapTarget::After);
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
                            feed.opened.add(fs.gap_stretch(GapTarget::After));
                            let _ = fs.apply_page(GapTarget::After, sent, page);
                            if fs.session.plays.len() > 3 && next_u64() % 2 == 0 {
                                fs.trim_front(1);
                            } else if fs.session.plays.len() > 3 {
                                fs.trim_back(1);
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
            let mut outcome = feed.apply_refresh_page(first_query, inc, o, n, d);
            if outcome.disjoint {
                let (re_s, re_o, re_n) = server_page(&groups, RefreshQuery::Newest);
                feed.set_initial_page(FeedTarget::simple_date(d), re_s, re_o, re_n);
            } else {
                let mut walk_older = outcome.has_before.then_some(o).flatten();
                let mut walk_newer = outcome.has_after.then_some(n).flatten();
                let mut steps = 0usize;
                while steps < 20 {
                    if let Some(c) = walk_older.take() {
                        let (p_s, p_o, p_n) = server_page(&groups, RefreshQuery::Before(c));
                        outcome =
                            feed.apply_refresh_page(RefreshQuery::Before(c), p_s, p_o, p_n, d);
                        walk_older = outcome.has_before.then_some(p_o).flatten();
                        steps += 1;
                    } else if let Some(c) = walk_newer.take() {
                        let (p_s, p_o, p_n) = server_page(&groups, RefreshQuery::After(c));
                        outcome = feed.apply_refresh_page(RefreshQuery::After(c), p_s, p_o, p_n, d);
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
                    if !feed.opened.meets(ds.stretch()) {
                        assert_eq!(ds.session.omitted_before, gt.session.omitted_before);
                        assert_eq!(ds.session.omitted_after, gt.session.omitted_after);
                        assert_eq!(ds.session.plays.len(), gt.session.plays.len());
                    }
                }
            }
        }
    }

    #[test]
    fn randomized_scoped_refresh_sweep_matches_fresh_read_with_middle_gaps_and_trims() {
        const PAGE_SESSIONS: usize = 3;
        const GAP_MS: i64 = 30 * 60 * 1000;
        let d = CalendarDate::parse_ymd("2024-03-01").unwrap();
        let base_ms = 1_709_251_200_000_i64;

        let mut rng: u64 = 0x5c09_ed99_beef_4321;
        let mut next_u64 = || {
            rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            rng >> 16
        };

        // Timeline: (id, at_ms, matched)
        let mut plays: Vec<(u32, i64, bool)> = Vec::new();
        let mut next_id = 1_u32;
        for s in 0..7_i64 {
            let start = base_ms + s * (2 * GAP_MS);
            for k in 0..8_i64 {
                let matched = k == 1 || k == 6;
                plays.push((next_id, start + k * 60_000, matched));
                next_id += 1;
            }
        }

        let group_scoped = |all: &[(u32, i64, bool)]| -> Vec<Vec<(u32, i64, bool)>> {
            let mut sorted = all.to_vec();
            sorted.sort_by_key(|&(id, ms, _)| (ms, pid_u32(id)));
            let mut groups: Vec<Vec<(u32, i64, bool)>> = Vec::new();
            for p in sorted {
                if let Some(last_g) = groups.last_mut()
                    && p.1 - last_g.last().unwrap().1 < GAP_MS
                {
                    last_g.push(p);
                } else {
                    groups.push(vec![p]);
                }
            }
            groups
                .into_iter()
                .filter(|g| g.iter().any(|p| p.2))
                .collect()
        };

        // Server scoped session projection: return matched plays only (so unmatched
        // stretches form before/middle/after gaps), matching `omitted_before`/`omitted_after`.
        let make_scoped_session = |g: &[(u32, i64, bool)]| -> FeedSession {
            let matched_idxs: Vec<usize> = g
                .iter()
                .enumerate()
                .filter_map(|(i, p)| p.2.then_some(i))
                .collect();
            let first_m = matched_idxs[0];
            let last_m = *matched_idxs.last().unwrap();
            let mut wire_plays = Vec::with_capacity(matched_idxs.len());
            for (pos, &idx) in matched_idxs.iter().enumerate() {
                let (id, ms, _) = g[idx];
                let mut wp = mk_timed_play(id, ms, idx == 0);
                wp.matched = Some(true);
                if pos > 0 {
                    let prev_idx = matched_idxs[pos - 1];
                    let gap = idx - prev_idx - 1;
                    if gap > 0 {
                        wp.omitted_before = Some(gap as u64);
                    }
                }
                wire_plays.push(wp);
            }
            FeedSession::from_wire(HistorySession {
                session_start_play_id: Some(pid_u32(g[0].0)),
                play_count: Some(g.len() as u64),
                matched_count: Some(matched_idxs.len() as u64),
                started_at_ms: Some(g[0].1),
                started_date: Some("2024-03-01".into()),
                started_utc_offset_minutes: Some(0),
                ended_at_ms: Some(g.last().unwrap().1),
                omitted_before: Some(first_m as u64),
                omitted_after: Some((g.len() - 1 - last_m) as u64),
                plays: wire_plays,
            })
            .unwrap()
        };

        let server_page = |groups: &[Vec<(u32, i64, bool)>],
                           query: RefreshQuery|
         -> (Vec<FeedSession>, Option<PageCursor>, Option<PageCursor>) {
            let slice: &[Vec<(u32, i64, bool)>] = match query {
                RefreshQuery::Newest | RefreshQuery::Date(_) => {
                    let start = groups.len().saturating_sub(PAGE_SESSIONS);
                    &groups[start..]
                }
                RefreshQuery::Before(cur) => {
                    let bound = cursor_key(cur);
                    let end = groups
                        .iter()
                        .position(|g| chron_key(Some(g[0].1), pid_u32(g[0].0)) >= bound)
                        .unwrap_or(groups.len());
                    let start = end.saturating_sub(PAGE_SESSIONS);
                    &groups[start..end]
                }
                RefreshQuery::After(cur) => {
                    let bound = cursor_key(cur);
                    let start = groups
                        .iter()
                        .position(|g| {
                            chron_key(Some(g.last().unwrap().1), pid_u32(g.last().unwrap().0))
                                > bound
                        })
                        .unwrap_or(groups.len());
                    let end = (start + PAGE_SESSIONS).min(groups.len());
                    &groups[start..end]
                }
                RefreshQuery::AroundPlay(pid) => {
                    let idx = groups
                        .iter()
                        .position(|g| g.iter().any(|p| pid_u32(p.0) == pid))
                        .unwrap_or_else(|| groups.len().saturating_sub(1));
                    let start = idx.saturating_sub(PAGE_SESSIONS / 2);
                    let end = (start + PAGE_SESSIONS).min(groups.len());
                    &groups[start..end]
                }
            };
            let sessions: Vec<FeedSession> = slice.iter().map(|g| make_scoped_session(g)).collect();
            let older = slice.first().and_then(|first_g| {
                let pos = groups.iter().position(|g| g[0].0 == first_g[0].0)?;
                (pos > 0).then(|| edge_cursor(sessions.first().unwrap(), false).unwrap())
            });
            let newer = slice.last().and_then(|last_g| {
                let pos = groups.iter().position(|g| g[0].0 == last_g[0].0)?;
                (pos + 1 < groups.len())
                    .then(|| edge_cursor(sessions.last().unwrap(), true).unwrap())
            });
            (sessions, older, newer)
        };

        let mut feed = DayFeed {
            what: HistoryWhat::Subject(std::sync::Arc::new(super::super::ChosenMusic::new(
                HistorySubject::Artist {
                    artist_id: Some(ritornel_contract::EntityId::from_bytes([7; 16])),
                    key: None,
                },
                "Alder".to_owned(),
                None,
                None,
            ))),
            ..DayFeed::default()
        };
        let init_groups = group_scoped(&plays);
        let (init_s, init_o, init_n) = server_page(&init_groups, RefreshQuery::Newest);
        feed.set_initial_page(FeedTarget::simple_date(d), init_s, init_o, init_n);

        for _round in 0..200 {
            // Randomly load edge pages, expand a middle/after gap, and trim either end.
            match next_u64() % 5 {
                0 if feed.older_cursor().is_some() => {
                    let groups = group_scoped(&plays);
                    let c = feed.older_cursor().unwrap();
                    let (s, o, n) = server_page(&groups, RefreshQuery::Before(c));
                    feed.insert_edge_page(FeedDir::Older, s, o, n);
                }
                1 if feed.newer_cursor().is_some() => {
                    let groups = group_scoped(&plays);
                    let c = feed.newer_cursor().unwrap();
                    let (s, o, n) = server_page(&groups, RefreshQuery::After(c));
                    feed.insert_edge_page(FeedDir::Newer, s, o, n);
                }
                2 => {
                    let groups = group_scoped(&plays);
                    if let Some(fs) = feed
                        .pages
                        .iter_mut()
                        .flat_map(|p| p.sessions.iter_mut())
                        .find(|s| !s.middle_gaps.is_empty())
                        && let Some(full) = groups.iter().find(|g| pid_u32(g[0].0) == fs.key)
                    {
                        let right_id = fs.middle_gaps[0].0;
                        if let Some(r_idx) = fs
                            .session
                            .plays
                            .iter()
                            .position(|p| p.play.play.play_id == right_id)
                            && r_idx > 0
                        {
                            let left_id = fs.session.plays[r_idx - 1].play.play.play_id;
                            let target = GapTarget::Middle {
                                left: left_id,
                                right: right_id,
                                side: MiddleSide::AfterLeft,
                            };
                            let l_pos = full.iter().position(|p| pid_u32(p.0) == left_id).unwrap();
                            let r_pos = full.iter().position(|p| pid_u32(p.0) == right_id).unwrap();
                            let fill: Vec<HistorySessionPlay> = full[(l_pos + 1)..r_pos]
                                .iter()
                                .map(|&(id, ms, m)| {
                                    let mut wp = mk_timed_play(id, ms, false);
                                    wp.matched = Some(m);
                                    wp
                                })
                                .collect();
                            let sent = fs.expand_anchor(target);
                            let page = HistorySessionPage {
                                session_start_play_id: Some(fs.key),
                                play_count: Some(full.len() as u64),
                                matched_count: Some(full.iter().filter(|p| p.2).count() as u64),
                                started_at_ms: Some(full[0].1),
                                started_date: None,
                                started_utc_offset_minutes: Some(0),
                                ended_at_ms: Some(full.last().unwrap().1),
                                omitted_before: None,
                                omitted_after: Some(0),
                                plays: fill,
                                older_play_id: None,
                                newer_play_id: None,
                                library_revision: 1,
                            };
                            feed.opened.add(fs.gap_stretch(target));
                            let _ = fs.apply_page(target, sent, page);
                            if fs.session.plays.len() > 3 && next_u64() % 2 == 0 {
                                fs.trim_front(1);
                            } else if fs.session.plays.len() > 3 {
                                fs.trim_back(1);
                            }
                        }
                    }
                }
                _ => {}
            }

            // Mutate timeline: add unmatched/matched tail, bridge sessions, split, remove plays.
            let groups_before = group_scoped(&plays);
            match next_u64() % 8 {
                0 if !groups_before.is_empty() => {
                    // Add unmatched or matched play at tail of an existing session.
                    let g = &groups_before[next_u64() as usize % groups_before.len()];
                    let t = g.last().unwrap().1 + 60_000;
                    let matched = next_u64() % 2 == 0;
                    plays.push((next_id, t, matched));
                    next_id += 1;
                }
                1 if groups_before.len() >= 2 => {
                    // Bridge two adjacent scoped sessions.
                    let idx = next_u64() as usize % (groups_before.len() - 1);
                    let mut t = groups_before[idx].last().unwrap().1 + 15 * 60_000;
                    let target_t = groups_before[idx + 1][0].1;
                    while t < target_t {
                        plays.push((next_id, t, next_u64() % 3 == 0));
                        next_id += 1;
                        t += 15 * 60_000;
                    }
                }
                2 if !plays.is_empty() => {
                    // Remove a random play (may remove last match and drop whole session!).
                    let idx = next_u64() as usize % plays.len();
                    plays.remove(idx);
                }
                3 if !groups_before.is_empty() => {
                    // Insert a late play in the middle of a session.
                    let g = &groups_before[next_u64() as usize % groups_before.len()];
                    let t = g[0].1 + 30_000;
                    plays.push((next_id, t, next_u64() % 2 == 0));
                    next_id += 1;
                }
                4 => {
                    // Append a new scoped session at the newest end.
                    let max_t = plays.iter().map(|p| p.1).max().unwrap_or(base_ms);
                    let start = max_t + 2 * GAP_MS;
                    plays.push((next_id, start, true));
                    next_id += 1;
                    plays.push((next_id, start + 60_000, false));
                    next_id += 1;
                }
                _ => {}
            }

            let groups_after = group_scoped(&plays);
            let first_query = if feed.newer_cursor().is_none() {
                RefreshQuery::Newest
            } else if let Some(p) = feed
                .pages
                .front()
                .and_then(|pg| pg.sessions.first())
                .and_then(|s| s.session.plays.first())
            {
                RefreshQuery::AroundPlay(p.play.play.play_id)
            } else {
                RefreshQuery::Newest
            };
            let (s0, o0, n0) = server_page(&groups_after, first_query);
            let out0 = feed.apply_refresh_page(first_query, s0, o0, n0, d);
            if out0.disjoint {
                let (rs, ro, rn) = server_page(&groups_after, RefreshQuery::Newest);
                feed.set_initial_page(FeedTarget::simple_date(d), rs, ro, rn);
            } else {
                let mut walk_older = out0.has_before.then_some(o0).flatten();
                let mut walk_newer = out0.has_after.then_some(n0).flatten();
                let mut steps = 0;
                while steps < 20 {
                    if let Some(cur) = walk_older.take() {
                        let q = RefreshQuery::Before(cur);
                        let (s, o, n) = server_page(&groups_after, q);
                        let out = feed.apply_refresh_page(q, s, o, n, d);
                        walk_older = out.has_before.then_some(o).flatten();
                        steps += 1;
                    } else if let Some(cur) = walk_newer.take() {
                        let q = RefreshQuery::After(cur);
                        let (s, o, n) = server_page(&groups_after, q);
                        let out = feed.apply_refresh_page(q, s, o, n, d);
                        walk_newer = out.has_after.then_some(n).flatten();
                        steps += 1;
                    } else {
                        break;
                    }
                }
            }

            // Verify drawn feed matches a fresh server read of the same session range.
            let loaded: Vec<&FeedSession> =
                feed.pages.iter().flat_map(|p| p.sessions.iter()).collect();
            if groups_after.is_empty() {
                assert!(loaded.is_empty());
                continue;
            }
            assert!(!loaded.is_empty());
            let first_idx = groups_after
                .iter()
                .position(|g| pid_u32(g[0].0) == loaded[0].key)
                .unwrap();
            let expected_slice = &groups_after[first_idx..first_idx + loaded.len()];
            for (actual, truth_g) in loaded.iter().zip(expected_slice.iter()) {
                let fresh = make_scoped_session(truth_g);
                assert_eq!(actual.key, fresh.key);
                assert_eq!(actual.session.play_count, fresh.session.play_count);
                assert_eq!(actual.session.matched_count, fresh.session.matched_count);
                assert_eq!(actual.session.started_at_ms, fresh.session.started_at_ms);
                assert_eq!(actual.session.ended_at_ms, fresh.session.ended_at_ms);
                assert_eq!(
                    actual
                        .session
                        .plays
                        .iter()
                        .map(|p| (p.play.play.play_id, p.matched))
                        .collect::<Vec<_>>(),
                    fresh
                        .session
                        .plays
                        .iter()
                        .map(|p| (p.play.play.play_id, p.matched))
                        .collect::<Vec<_>>()
                );
                assert_eq!(actual.middle_gaps, fresh.middle_gaps);
            }
        }
    }

    #[test]
    fn page_cut_by_refresh_never_becomes_an_end_of_the_feed() {
        let day = |n: u8| {
            let play = mk_play(n, &format!("2024-06-{n:02}"), 10, 0, true);
            mk_session(vec![play], Some(0), Some(0))
        };
        let at = |n: u8| Some(issued(Some(i64::from(n)), Id::from_bytes([n; 16]).into()));
        let date = CalendarDate::parse_ymd("2024-06-02").unwrap();
        let mut feed = DayFeed {
            max_pages: 1,
            trim_guard: 0.,
            ..DayFeed::default()
        };
        let loaded = (1..5).map(day).collect();
        feed.set_initial_page(FeedTarget::simple_date(date), loaded, at(10), at(11));
        // A refresh answers for the second day alone, cutting the page in three.
        let query = RefreshQuery::AroundPlay(day(2).key);
        feed.apply_refresh_page(query, vec![day(2)], at(12), at(13), date);
        let edges: Vec<_> = feed.pages.iter().map(|p| (p.older, p.newer)).collect();
        assert_eq!(edges, [(at(10), None), (at(12), at(13)), (None, at(11))]);

        for n in 5..8 {
            feed.insert_edge_page(FeedDir::Newer, vec![day(n)], at(n + 20), at(n + 30));
        }
        feed.rebuild_layout(false, false, |_| None);
        assert!(feed.trim_distant(feed.total_height, 0.));
        assert_eq!(
            feed.older_cursor(),
            at(12),
            "a cut edge has no cursor, and would read as the start of history"
        );
    }

    #[test]
    fn session_header_shows_both_times_when_two_zones_read_alike() {
        let hour = 3_600_000;
        let nine_east = 1_710_043_200_000;
        let header = |last_ms: i64, last_offset: i32| {
            let mut plays = vec![
                mk_timed_play(1, nine_east, true),
                mk_timed_play(2, last_ms, false),
            ];
            plays[0].play.play.utc_offset_minutes = Some(300);
            plays[1].play.play.utc_offset_minutes = Some(last_offset);
            let session = mk_session(plays, Some(0), Some(0)).session;
            session_time_range(&session, None, true, false)
        };
        let shown = |s: &str| Some(s.to_owned());
        assert_eq!(header(nine_east + hour, 240), shown("9:00 am – 9:00 am"));
        assert_eq!(header(nine_east + 40_000, 300), shown("9:00 am"));
    }

    #[test]
    fn refresh_after_session_with_hidden_end_keeps_it() {
        let hour = 3_600_000;
        let date = CalendarDate::parse_ymd("2024-03-01").unwrap();
        let start = 1_700_000_000_000;
        // Its last play, hidden behind the cap, has an ID below the last shown.
        let mut long = mk_session(vec![mk_timed_play(9, start, true)], Some(0), Some(3));
        long.session.ended_at_ms = Some(start + hour);
        let next = || {
            mk_session(
                vec![mk_timed_play(20, start + 9 * hour, true)],
                Some(0),
                Some(0),
            )
        };
        let mut feed = DayFeed::default();
        let loaded = vec![long.clone(), next()];
        feed.set_initial_page(FeedTarget::simple_date(date), loaded, None, None);
        let end = issued(Some(start + hour), pid_u32(2));
        let from = issued(Some(start + 9 * hour), pid_u32(20));
        let query = RefreshQuery::After(end);
        feed.apply_refresh_page(query, vec![next()], Some(from), None, date);
        assert!(feed.has_session(&long));
    }

    #[test]
    fn play_joined_as_the_hidden_end_of_a_session_leaves_no_copy() {
        let start = 1_700_000_000_000;
        let joined_at = start + 3_600_000;
        let date = CalendarDate::parse_ymd("2024-03-01").unwrap();
        let alone = mk_session(vec![mk_timed_play(5, joined_at, true)], Some(0), Some(0));
        let first = mk_session(vec![mk_timed_play(1, start, true)], Some(0), Some(0));
        let mut joined = mk_session(vec![mk_timed_play(1, start, true)], Some(0), Some(3));
        joined.session.ended_at_ms = Some(joined_at);
        let mut feed = DayFeed::default();
        feed.set_initial_page(
            FeedTarget::simple_date(date),
            vec![first, alone],
            None,
            None,
        );
        let query = RefreshQuery::AroundPlay(pid_u32(1));
        let newer = issued(Some(joined_at), pid_u32(5));
        feed.apply_refresh_page(query, vec![joined], None, Some(newer), date);
        let left: Vec<PlayId> = feed.pages[0].sessions.iter().map(|s| s.key).collect();
        assert_eq!((feed.pages.len(), left), (1, vec![pid_u32(1)]));
    }
}
