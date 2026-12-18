//! Period routes, calendar math, session grouping, and quick-date parsing
//! for History navigation.

use std::collections::HashMap;
use std::ops::Range;

use ritornel_contract::{
    AlbumRef, ArtistId, HeardAlbum, HeardArtist, HeardOrder, HeardSong, HistoryArtistParams,
    HistoryPlay, HistorySubject, Play, PlayId, RecordingId, ReleaseGroupId,
};

use super::flow::{FULL_MONTHS, SHORT_MONTHS};

/// Weekday names indexed by `0 = Sunday .. 6 = Saturday`.
const FULL_WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// Abbreviated weekday names indexed by `0 = Sunday .. 6 = Saturday`.
const SHORT_WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// A navigable time span within History.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum HistoryPeriod {
    /// Whole listening history.
    #[default]
    Lifetime,
    /// One calendar year.
    Year(i32),
    /// One calendar month (`month` in `1..=12`).
    Month(i32, u8),
    /// One calendar day (`month` in `1..=12`, `day` in `1..=31`).
    Day(i32, u8, u8),
}

impl HistoryPeriod {
    pub(crate) fn is_lifetime(self) -> bool {
        matches!(self, Self::Lifetime)
    }

    pub(crate) fn year(self) -> Option<i32> {
        match self {
            Self::Lifetime => None,
            Self::Year(y) | Self::Month(y, _) | Self::Day(y, _, _) => Some(y),
        }
    }

    /// Whether this period requires Contract 20 period reads (`history.span` / `history.plays`).
    pub(crate) fn needs_v20(self) -> bool {
        matches!(self, Self::Month(..) | Self::Day(..))
    }

    /// The immediately broader period, or `None` for Lifetime.
    pub(crate) fn parent(self) -> Option<Self> {
        match self {
            Self::Lifetime => None,
            Self::Year(_) => Some(Self::Lifetime),
            Self::Month(y, _) => Some(Self::Year(y)),
            Self::Day(y, m, _) => Some(Self::Month(y, m)),
        }
    }

    /// Inclusive `(from_date, to_date)` bounds as `YYYY-MM-DD`, or `(None, None)` for Lifetime.
    pub(crate) fn date_range(self) -> (Option<String>, Option<String>) {
        match self {
            Self::Lifetime => (None, None),
            Self::Year(y) => (Some(format!("{y:04}-01-01")), Some(format!("{y:04}-12-31"))),
            Self::Month(y, m) => {
                let last = days_in_month(y, m);
                (
                    Some(format!("{y:04}-{m:02}-01")),
                    Some(format!("{y:04}-{m:02}-{last:02}")),
                )
            }
            Self::Day(y, m, d) => {
                let iso = format!("{y:04}-{m:02}-{d:02}");
                (Some(iso.clone()), Some(iso))
            }
        }
    }

    /// Display heading for this period.
    pub(crate) fn title(self) -> String {
        match self {
            Self::Lifetime => "History".to_owned(),
            Self::Year(y) => y.to_string(),
            Self::Month(y, m) => format!("{} {y}", full_month(m)),
            Self::Day(y, m, d) => format_full_date(y, m, d),
        }
    }

    /// Compact label used in breadcrumbs and jump chips.
    pub(crate) fn short_label(self) -> String {
        match self {
            Self::Lifetime => "Lifetime".to_owned(),
            Self::Year(y) => y.to_string(),
            Self::Month(y, m) => format!("{} {y}", full_month(m)),
            Self::Day(y, m, d) => format!("{} {d}, {y}", short_month(m)),
        }
    }

    /// Label shown on the top-left back link, if this period has a parent.
    pub(crate) fn parent_label(self) -> Option<String> {
        self.parent().map(Self::short_label)
    }

    /// Canonical ISO key (`YYYY`, `YYYY-MM`, or `YYYY-MM-DD`) for scripts and logs.
    pub(crate) fn iso_key(self) -> Option<String> {
        match self {
            Self::Lifetime => None,
            Self::Year(y) => Some(format!("{y:04}")),
            Self::Month(y, m) => Some(format!("{y:04}-{m:02}")),
            Self::Day(y, m, d) => Some(format!("{y:04}-{m:02}-{d:02}")),
        }
    }
}

/// Optional album-name filter when narrowing a Song history via "Heard on".
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SongAlbumFilter {
    pub name: String,
    pub release_group_id: Option<ReleaseGroupId>,
}

/// An artist, album, or song whose history is being inspected (matched or outside the library).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HistorySubjectRef {
    Artist {
        name: String,
        artist_id: Option<ArtistId>,
        key: Option<String>,
    },
    Album {
        name: String,
        artist_name: String,
        release_group_id: Option<ReleaseGroupId>,
        artist_key: String,
        key: String,
    },
    Song {
        title: String,
        artist_name: String,
        recording_id: Option<RecordingId>,
        artist_key: String,
        title_key: String,
        album_filter: Option<SongAlbumFilter>,
    },
}

impl HistorySubjectRef {
    pub(crate) fn from_artist(a: &HeardArtist) -> Self {
        Self::Artist {
            name: a.name.clone(),
            artist_id: a.artist_id,
            key: Some(a.key.clone()),
        }
    }

    pub(crate) fn from_album(a: &HeardAlbum) -> Self {
        Self::Album {
            name: a.name.clone(),
            artist_name: a.artist_name.clone(),
            release_group_id: a.release_group_id,
            artist_key: a.artist_key.clone(),
            key: a.key.clone(),
        }
    }

    pub(crate) fn from_song(s: &HeardSong) -> Self {
        Self::Song {
            title: s.title.clone(),
            artist_name: s.artist_name.clone(),
            recording_id: s.recording_id,
            artist_key: s.artist_key.clone(),
            title_key: s.title_key.clone(),
            album_filter: None,
        }
    }

    pub(crate) fn title(&self) -> &str {
        match self {
            Self::Artist { name, .. } | Self::Album { name, .. } => name,
            Self::Song { title, .. } => title,
        }
    }

    pub(crate) fn kind_eyebrow(&self) -> String {
        match self {
            Self::Artist { .. } => "Artist history".to_owned(),
            Self::Album { artist_name, .. } => {
                if artist_name.is_empty() {
                    "Album history".to_owned()
                } else {
                    format!("Album history · {artist_name}")
                }
            }
            Self::Song { artist_name, .. } => {
                if artist_name.is_empty() {
                    "Track history".to_owned()
                } else {
                    format!("Track history · {artist_name}")
                }
            }
        }
    }

    pub(crate) fn full_history_label(&self) -> &'static str {
        match self {
            Self::Artist { .. } => "Full artist history",
            Self::Album { .. } => "Full album history",
            Self::Song { .. } => "Full track history",
        }
    }

    /// Converts to the Contract 20 [`HistorySubject`] wire parameter.
    pub(crate) fn to_contract(&self) -> HistorySubject {
        match self {
            Self::Artist { artist_id, key, .. } => HistorySubject::Artist {
                artist_id: *artist_id,
                key: artist_id.is_none().then(|| key.clone()).flatten(),
            },
            Self::Album {
                release_group_id,
                artist_key,
                key,
                ..
            } => HistorySubject::Album {
                album: release_group_id.map(|id| AlbumRef::ReleaseGroup { id }),
                artist_key: release_group_id.is_none().then(|| artist_key.clone()),
                key: release_group_id.is_none().then(|| key.clone()),
            },
            Self::Song {
                recording_id,
                artist_key,
                title_key,
                ..
            } => HistorySubject::Song {
                recording_id: *recording_id,
                artist_key: recording_id.is_none().then(|| artist_key.clone()),
                title_key: recording_id.is_none().then(|| title_key.clone()),
            },
        }
    }

    /// Artist filter parameter for `history.albums` / `history.songs`, when scoped to an artist.
    pub(crate) fn artist_filter(&self) -> Option<HistoryArtistParams> {
        match self {
            Self::Artist { artist_id, key, .. } => Some(HistoryArtistParams {
                artist_id: *artist_id,
                key: artist_id.is_none().then(|| key.clone()).flatten(),
            }),
            Self::Album { .. } | Self::Song { .. } => None,
        }
    }
}

/// Which searchable "All" directory is open for a History period or subject.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectoryKind {
    Artists,
    Albums,
    Songs,
}

impl DirectoryKind {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Artists => "Artists",
            Self::Albums => "Albums",
            Self::Songs => "Tracks",
        }
    }

    pub(crate) fn singular(self) -> &'static str {
        match self {
            Self::Artists => "artist",
            Self::Albums => "album",
            Self::Songs => "track",
        }
    }

    pub(crate) fn placeholder(self) -> &'static str {
        match self {
            Self::Artists => "Find artists",
            Self::Albums => "Find albums",
            Self::Songs => "Find tracks",
        }
    }
}

/// Which screen is shown within the active History period.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum HistoryScreen {
    /// Standard period view (Lifetime, Year, Month, or Day).
    #[default]
    Period,
    /// Single play opened in its surrounding chronological timeline.
    PlayContext { play_id: PlayId },
    /// Searchable, sortable "All" list scoped to the active period and optional subject.
    Directory {
        kind: DirectoryKind,
        query: String,
        order: HeardOrder,
    },
}

impl HistoryScreen {
    /// Whether two screens represent the same route on the Back/Forward stack
    /// (ignoring transient search query and sort order edits within the same directory).
    pub(crate) fn same_route(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Period, Self::Period) => true,
            (Self::PlayContext { play_id: a }, Self::PlayContext { play_id: b }) => a == b,
            (Self::Directory { kind: a, .. }, Self::Directory { kind: b, .. }) => a == b,
            _ => false,
        }
    }
}

/// One navigable visit inside History, kept on Shell's Back/Forward stack.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HistoryVisit {
    /// Active time period (Lifetime, Year, Month, or Day).
    pub period: HistoryPeriod,
    /// Optional subject (Artist, Album, or Song) scoped to `period`.
    pub subject: Option<HistorySubjectRef>,
    /// Screen inside that period.
    pub screen: HistoryScreen,
    /// Saved vertical scroll position for Back/Forward restoration.
    pub top: f32,
    /// Session indices expanded on a Day view.
    pub expanded_sessions: Vec<usize>,
    /// Whether "Show all plays" is active on a multi-session Day view.
    pub expand_all_sessions: bool,
    /// Number of loaded directory rows to restore on Back/Forward.
    pub dir_loaded: u32,
    /// Number of loaded subject plays to restore on Back/Forward.
    pub subject_plays_loaded: u32,
}

impl HistoryVisit {
    /// Convenience constructor for a period + optional subject visit starting at the top.
    pub(crate) fn of(period: HistoryPeriod, subject: Option<HistorySubjectRef>) -> Self {
        Self {
            period,
            subject,
            ..Self::default()
        }
    }

    /// Convenience constructor for opening a single play in context.
    pub(crate) fn play_context(
        period: HistoryPeriod,
        subject: Option<HistorySubjectRef>,
        play_id: PlayId,
    ) -> Self {
        Self {
            period,
            subject,
            screen: HistoryScreen::PlayContext { play_id },
            ..Self::default()
        }
    }

    /// Convenience constructor for opening a searchable directory.
    pub(crate) fn directory(
        period: HistoryPeriod,
        subject: Option<HistorySubjectRef>,
        kind: DirectoryKind,
    ) -> Self {
        Self {
            period,
            subject,
            screen: HistoryScreen::Directory {
                kind,
                query: String::new(),
                order: HeardOrder::Plays,
            },
            ..Self::default()
        }
    }

    /// Whether two visits address the same screen (ignoring scroll, search, sort, and disclosure).
    pub(crate) fn same_view(&self, other: &Self) -> bool {
        self.period == other.period
            && self.subject == other.subject
            && self.screen.same_route(&other.screen)
    }

    /// Whether this visit is the root Lifetime overview.
    pub(crate) fn is_lifetime(&self) -> bool {
        self.period.is_lifetime()
            && self.subject.is_none()
            && matches!(self.screen, HistoryScreen::Period)
    }
}

/// Finds the contiguous run of plays by the same artist surrounding `focal_idx`,
/// stopping at session boundaries or artist changes.
pub(crate) fn compute_artist_run(plays: &[HistoryPlay], focal_idx: usize) -> Range<usize> {
    let Some(focal) = plays.get(focal_idx) else {
        return 0..0;
    };
    let focal_artist = focal
        .play
        .track
        .artist
        .as_deref()
        .unwrap_or_default()
        .trim();
    if focal_artist.is_empty() {
        return focal_idx..focal_idx + 1;
    }
    let same_artist = |hp: &HistoryPlay| {
        hp.play
            .track
            .artist
            .as_deref()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case(focal_artist)
    };
    let mut start = focal_idx;
    while start > 0 {
        let Some(curr) = plays.get(start) else { break };
        if curr.session_start {
            break;
        }
        let Some(prev) = plays.get(start - 1) else {
            break;
        };
        if !same_artist(prev) {
            break;
        }
        start -= 1;
    }
    let mut end = focal_idx + 1;
    while end < plays.len() {
        let Some(next) = plays.get(end) else { break };
        if next.session_start || !same_artist(next) {
            break;
        }
        end += 1;
    }
    start..end
}

/// One listening session on a Day view, grouped by server `session_start` boundaries.
#[derive(Clone, Debug)]
pub(crate) struct DaySession {
    /// Indices into the day's chronological `plays` slice.
    pub play_indices: Vec<usize>,
    /// Start minute of local day (`0.0..1440.0`).
    pub start_minute: f32,
    /// End minute of local day (`0.0..1440.0`).
    pub end_minute: f32,
    /// Formatted start clock time (e.g. `"10:24 AM"`).
    pub start_clock: String,
    /// Formatted end clock time (e.g. `"4:37 PM"`).
    pub end_clock: String,
    /// Top artists in this session by play count, up to 3.
    pub top_artists: Vec<(String, u64)>,
    /// Top albums in this session by play count, up to 3.
    pub top_albums: Vec<(String, u64)>,
}

impl DaySession {
    /// Clock range string (`"10:24 AM – 4:37 PM"`, or single time for a 1-play session).
    pub(crate) fn range_label(&self) -> String {
        if self.play_indices.len() <= 1 || self.start_clock == self.end_clock {
            self.start_clock.clone()
        } else {
            format!("{} – {}", self.start_clock, self.end_clock)
        }
    }
}

/// Groups chronological `HistoryPlay` rows into listening sessions using `session_start`.
pub(crate) fn group_sessions(plays: &[HistoryPlay]) -> Vec<DaySession> {
    if plays.is_empty() {
        return Vec::new();
    }
    let mut raw: Vec<Vec<usize>> = Vec::new();
    for (idx, item) in plays.iter().enumerate() {
        if raw.is_empty() || item.session_start {
            raw.push(vec![idx]);
        } else if let Some(last) = raw.last_mut() {
            last.push(idx);
        }
    }
    raw.into_iter()
        .filter_map(|indices| {
            let first = &plays.get(*indices.first()?)?.play;
            let last = &plays.get(*indices.last()?)?.play;
            let (start_clock, start_minute) = format_clock_from_play(first);
            let (end_clock, end_minute) = format_clock_from_play(last);
            let mut artist_counts: HashMap<String, u64> = HashMap::new();
            let mut album_counts: HashMap<String, u64> = HashMap::new();
            for &idx in &indices {
                let Some(item) = plays.get(idx) else {
                    continue;
                };
                if let Some(artist) = item.play.track.artist.as_deref()
                    && !artist.is_empty()
                {
                    *artist_counts.entry(artist.to_owned()).or_insert(0) += 1;
                }
                if let Some(album) = item.play.track.album.as_deref()
                    && !album.is_empty()
                {
                    *album_counts.entry(album.to_owned()).or_insert(0) += 1;
                }
            }
            let top_artists = top_counted(artist_counts, 3);
            let top_albums = top_counted(album_counts, 3);
            Some(DaySession {
                play_indices: indices,
                start_minute,
                end_minute: end_minute.max(start_minute),
                start_clock,
                end_clock,
                top_artists,
                top_albums,
            })
        })
        .collect()
}

fn top_counted(map: HashMap<String, u64>, limit: usize) -> Vec<(String, u64)> {
    let mut items: Vec<(String, u64)> = map.into_iter().collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    items.truncate(limit);
    items
}

/// Full English month name for `month` (`1..=12`).
pub(crate) fn full_month(month: u8) -> &'static str {
    FULL_MONTHS
        .get(usize::from(month.saturating_sub(1)))
        .copied()
        .unwrap_or("")
}

/// Short English month name for `month` (`1..=12`).
pub(crate) fn short_month(month: u8) -> &'static str {
    SHORT_MONTHS
        .get(usize::from(month.saturating_sub(1)))
        .copied()
        .unwrap_or("")
}

/// Number of days in calendar month `(year, month)` (`month` in `1..=12`).
pub(crate) fn days_in_month(year: i32, month: u8) -> u8 {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 30,
    }
}

/// Day of week for `(year, month, day)` as `0 = Sunday .. 6 = Saturday`.
/// Uses Sakamoto's algorithm for proleptic Gregorian dates.
pub(crate) fn weekday_index(year: i32, month: u8, day: u8) -> usize {
    const TABLE: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let m = month.clamp(1, 12);
    let y = if m < 3 { year - 1 } else { year };
    let dow = (y + y.div_euclid(4) - y.div_euclid(100)
        + y.div_euclid(400)
        + TABLE.get(usize::from(m - 1)).copied().unwrap_or(0)
        + i32::from(day))
    .rem_euclid(7);
    dow as usize
}

/// Full weekday + date label, e.g. `"Friday, February 24, 2017"`.
pub(crate) fn format_full_date(year: i32, month: u8, day: u8) -> String {
    let wd = FULL_WEEKDAYS
        .get(weekday_index(year, month, day))
        .copied()
        .unwrap_or_default();
    format!("{wd}, {} {day}, {year}", full_month(month))
}

/// Short weekday + month + day label, e.g. `"Fri, Feb 24"`.
pub(crate) fn format_short_date(year: i32, month: u8, day: u8) -> String {
    let wd = SHORT_WEEKDAYS
        .get(weekday_index(year, month, day))
        .copied()
        .unwrap_or_default();
    format!("{wd}, {} {day}", short_month(month))
}

/// Parses an ISO `YYYY-MM-DD` local date string.
pub(crate) fn parse_ymd(iso: &str) -> Option<(i32, u8, u8)> {
    let mut parts = iso.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u8 = parts.next()?.parse().ok()?;
    let day: u8 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) {
        return None;
    }
    if day < 1 || day > days_in_month(year, month) {
        return None;
    }
    Some((year, month, day))
}

/// Formats a local clock time (`"10:24 AM"`) and returns local minute-of-day (`0.0..1440.0`).
pub(crate) fn format_clock_from_play(play: &Play) -> (String, f32) {
    if let Some(ms) = play.played_at_ms {
        let offset_min = i64::from(play.utc_offset_minutes.unwrap_or(0));
        let total_sec = ms.div_euclid(1000) + offset_min * 60;
        let sec_in_day = total_sec.rem_euclid(86_400);
        let hour = (sec_in_day / 3600) as u32;
        let min = ((sec_in_day % 3600) / 60) as u32;
        let minute_f = (sec_in_day as f32) / 60.;
        return (format_12h(hour, min), minute_f);
    }
    if let Some(hour) = play.local_hour {
        let h = hour.min(23);
        return (format_12h(h, 0), (h * 60) as f32);
    }
    ("–".to_owned(), 0.)
}

/// Formats an `(hour, minute)` in 12-hour clock (`"12:00 AM"`, `"1:05 PM"`).
pub(crate) fn format_12h(hour24: u32, minute: u32) -> String {
    let suffix = if hour24 < 12 { "AM" } else { "PM" };
    let h12 = match hour24 % 12 {
        0 => 12,
        h => h,
    };
    format!("{h12}:{minute:02} {suffix}")
}

/// Parses a quick-jump date query (`2017`, `17`, `2017-02`, `2017-02-24`,
/// `feb 2017`, `feb 24 2017`, `2/24/2017`) clamped to `first_year..=last_year`.
pub(crate) fn parse_quick_date(
    query: &str,
    first_year: i32,
    last_year: i32,
) -> Option<HistoryPeriod> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let in_span = |y: i32| y >= first_year && y <= last_year;

    // 1. Numeric ISO or slash format: YYYY-MM-DD, YYYY-MM, YYYY/M/D, M/D/YYYY.
    if let Some((y, m, d)) = parse_ymd(trimmed) {
        return in_span(y).then_some(HistoryPeriod::Day(y, m, d));
    }
    let parts: Vec<&str> = trimmed
        .split(['-', '/'])
        .filter(|s| !s.is_empty())
        .collect();
    if let [p0, p1, p2] = parts.as_slice()
        && let (Ok(a), Ok(b), Ok(c)) = (p0.parse::<i32>(), p1.parse::<i32>(), p2.parse::<i32>())
    {
        // YYYY-M-D or M/D/YYYY.
        let (y, m, d) = if a >= 1000 {
            (a, b, c)
        } else if c >= 1000 {
            (c, a, b)
        } else {
            return None;
        };
        if in_span(y) && (1..=12).contains(&m) {
            let m_u = m as u8;
            if (1..=i32::from(days_in_month(y, m_u))).contains(&d) {
                return Some(HistoryPeriod::Day(y, m_u, d as u8));
            }
        }
        return None;
    }
    if let [p0, p1] = parts.as_slice()
        && let (Ok(a), Ok(b)) = (p0.parse::<i32>(), p1.parse::<i32>())
    {
        if a >= 1000 && in_span(a) && (1..=12).contains(&b) {
            return Some(HistoryPeriod::Month(a, b as u8));
        }
        if b >= 1000 && in_span(b) && (1..=12).contains(&a) {
            return Some(HistoryPeriod::Month(b, a as u8));
        }
    }

    // 2. Named month queries: "feb 2017", "february 24 2017", "24 feb 2017", "feb 24, 2017".
    let tokens: Vec<String> = trimmed
        .split(|c: char| c.is_whitespace() || c == ',' || c == '-' || c == '/')
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if tokens.len() >= 2
        && let Some((m_idx, month)) = tokens
            .iter()
            .enumerate()
            .find_map(|(i, tok)| parse_month_name(tok).map(|m| (i, m)))
    {
        let nums: Vec<i32> = tokens
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != m_idx)
            .filter_map(|(_, tok)| tok.parse::<i32>().ok())
            .collect();
        if let [n0] = nums.as_slice() {
            let y = resolve_year(*n0, first_year, last_year)?;
            return Some(HistoryPeriod::Month(y, month));
        }
        if let [n0, n1] = nums.as_slice() {
            let (day, year_raw) = if *n1 >= 100 {
                (*n0, *n1)
            } else if *n0 >= 100 {
                (*n1, *n0)
            } else {
                (*n0, *n1)
            };
            let y = resolve_year(year_raw, first_year, last_year)?;
            if day >= 1 && day <= i32::from(days_in_month(y, month)) {
                return Some(HistoryPeriod::Day(y, month, day as u8));
            }
        }
    }

    // 3. Bare year query (exact, prefix, or 2-digit suffix).
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return match_year_digits(first_year, last_year, trimmed).map(HistoryPeriod::Year);
    }
    None
}

fn parse_month_name(tok: &str) -> Option<u8> {
    if tok.len() < 3 {
        return None;
    }
    for (idx, full) in FULL_MONTHS.iter().enumerate() {
        if full.to_ascii_lowercase().starts_with(tok) {
            return Some((idx + 1) as u8);
        }
    }
    None
}

fn resolve_year(raw: i32, first_year: i32, last_year: i32) -> Option<i32> {
    if raw >= first_year && raw <= last_year {
        return Some(raw);
    }
    if (0..100).contains(&raw) {
        let two = format!("{raw:02}");
        return (first_year..=last_year)
            .rev()
            .find(|y| format!("{y:04}").ends_with(&two));
    }
    None
}

/// Matches a typed year query (`"2017"`, `"17"`, `"201"`) against `first_year..=last_year`.
pub(crate) fn match_year_digits(first_year: i32, last_year: i32, query: &str) -> Option<i32> {
    if query.is_empty() {
        return None;
    }
    if let Ok(exact) = query.parse::<i32>()
        && exact >= first_year
        && exact <= last_year
    {
        return Some(exact);
    }
    if query.len() <= 2 {
        let suffix_hit = (first_year..=last_year)
            .rev()
            .find(|year| year.to_string().ends_with(query));
        if suffix_hit.is_some() {
            return suffix_hit;
        }
    }
    (first_year..=last_year)
        .rev()
        .find(|year| year.to_string().starts_with(query))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ritornel_contract::{Id, PlayId, PlayOutcome, PlayedTrack};

    fn fake_play(ms: i64, offset_min: i32, artist: &str, session_start: bool) -> HistoryPlay {
        HistoryPlay {
            play: Play {
                play_id: PlayId::from(Id::from_bytes([1; 16])),
                played_at_ms: Some(ms),
                local_date: Some("2017-02-24".to_owned()),
                local_hour: None,
                zone_name: None,
                utc_offset_minutes: Some(offset_min),
                clock_basis: "source_utc".to_owned(),
                track: PlayedTrack {
                    track_id: None,
                    recording_id: None,
                    title: Some("Song".to_owned()),
                    artist: Some(artist.to_owned()),
                    album: Some("Album".to_owned()),
                },
                played_ms: None,
                duration_ms: None,
                outcome: PlayOutcome::Listened,
                counts: true,
                excluded: false,
                captures: Vec::new(),
            },
            session_start,
        }
    }

    #[test]
    fn calendar_math_handles_leap_years_and_weekdays() {
        assert_eq!(days_in_month(2016, 2), 29);
        assert_eq!(days_in_month(2017, 2), 28);
        assert_eq!(days_in_month(2000, 2), 29);
        assert_eq!(days_in_month(1900, 2), 28);
        assert_eq!(weekday_index(2017, 2, 24), 5); // Friday
        assert_eq!(format_full_date(2017, 2, 24), "Friday, February 24, 2017");
        assert_eq!(format_short_date(2017, 2, 24), "Fri, Feb 24");
    }

    #[test]
    fn parse_quick_date_resolves_years_months_and_days() {
        assert_eq!(
            parse_quick_date("2017", 2010, 2026),
            Some(HistoryPeriod::Year(2017))
        );
        assert_eq!(
            parse_quick_date("17", 2010, 2026),
            Some(HistoryPeriod::Year(2017))
        );
        assert_eq!(
            parse_quick_date("2017-02", 2010, 2026),
            Some(HistoryPeriod::Month(2017, 2))
        );
        assert_eq!(
            parse_quick_date("2017-02-24", 2010, 2026),
            Some(HistoryPeriod::Day(2017, 2, 24))
        );
        assert_eq!(
            parse_quick_date("feb 2017", 2010, 2026),
            Some(HistoryPeriod::Month(2017, 2))
        );
        assert_eq!(
            parse_quick_date("Feb 24, 2017", 2010, 2026),
            Some(HistoryPeriod::Day(2017, 2, 24))
        );
        assert_eq!(
            parse_quick_date("2/24/2017", 2010, 2026),
            Some(HistoryPeriod::Day(2017, 2, 24))
        );
        assert_eq!(parse_quick_date("2017-02-30", 2010, 2026), None);
        assert_eq!(parse_quick_date("1999-05-01", 2010, 2026), None);
    }

    #[test]
    fn clock_formatting_applies_utc_offset() {
        // 2017-02-24 15:24:00 UTC -> at UTC-5 (-300 min) is 10:24 AM.
        let ms = 1_487_949_840_000i64;
        let play = fake_play(ms, -300, "Alder", true);
        let (label, min) = format_clock_from_play(&play.play);
        assert_eq!(label, "10:24 AM");
        assert!((min - 624.).abs() < 0.01);
        assert_eq!(format_12h(0, 5), "12:05 AM");
        assert_eq!(format_12h(12, 0), "12:00 PM");
        assert_eq!(format_12h(16, 37), "4:37 PM");
    }

    #[test]
    fn group_sessions_respects_session_start_boundaries() {
        let base = 1_487_949_840_000i64;
        let plays = vec![
            fake_play(base, -300, "Alder", true),
            fake_play(base + 180_000, -300, "Alder", false),
            fake_play(base + 7_200_000, -300, "Briony", true),
        ];
        let sessions = group_sessions(&plays);
        assert_eq!(sessions.len(), 2);
        assert_eq!(
            sessions.first().map(|s| s.play_indices.as_slice()),
            Some([0, 1].as_slice())
        );
        assert_eq!(
            sessions.first().and_then(|s| s.top_artists.first()),
            Some(&("Alder".to_owned(), 2))
        );
        assert_eq!(
            sessions.get(1).map(|s| s.play_indices.as_slice()),
            Some([2].as_slice())
        );
        assert_eq!(
            sessions.get(1).and_then(|s| s.top_artists.first()),
            Some(&("Briony".to_owned(), 1))
        );
    }

    #[test]
    fn artist_run_stops_at_session_starts_and_artist_changes() {
        let base = 1_487_949_840_000i64;
        let plays = vec![
            fake_play(base, -300, "Alder", true),
            fake_play(base + 180_000, -300, "Alder", false),
            fake_play(base + 360_000, -300, "Alder", false),
            fake_play(base + 3_600_000, -300, "Alder", true),
            fake_play(base + 3_780_000, -300, "Briony", false),
        ];
        assert_eq!(compute_artist_run(&plays, 1), 0..3);
        assert_eq!(compute_artist_run(&plays, 3), 3..4);
        assert_eq!(compute_artist_run(&plays, 4), 4..5);
    }
}
