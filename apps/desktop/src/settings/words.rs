//! What Settings says, worked out from what the server reports: times as a
//! person reads them, and one line for a scan, an import and a zone. Pure,
//! so that the tests can hold the wording.
//!
//! Times are formatted in the system's zone via `jiff`, and the locale is
//! reduced to the two things these lines show of it: whether the clock has
//! twelve hours or twenty-four, and whether the month comes before the
//! day (`Style`).

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use ritornel_contract::{
    CoverageFailure, CoverageMeasure, CoverageOf, CoverageState, CredentialState, ImagesImported,
    ImportSchedule, Job, JobState, Provider, ProviderCapability, ProviderWaitCause, ScanSummary,
    SetBy, TimeZonePeriod, WatchState, WatchedFolder, WatchedKind,
};

use crate::words::thousands;

/// What gave a setting that a call may not change.
pub(super) fn set_by(set_by: &SetBy) -> Option<String> {
    match set_by {
        SetBy::File => Some("Set in config.toml".to_owned()),
        of => place(of).map(|at| format!("Set {at}")),
    }
}

/// Where something is that a call may not change.
fn place(set_by: &SetBy) -> Option<&'static str> {
    match set_by {
        SetBy::Default | SetBy::Call => None,
        SetBy::File => Some("in the server’s data folder"),
        SetBy::Environment => Some("in the server’s environment"),
        SetBy::Flag => Some("on the server’s command line"),
        SetBy::Unrecognized(_) => Some("on the server"),
    }
}

/// A word this version does not know, as it came.
fn spaced(word: &str) -> String {
    word.replace('_', " ")
}

/// What a provider is asked for, and what keeps it from being asked.
pub(super) fn provider(of: &Provider, clock: &Clock) -> String {
    let asked_for = of.capabilities.iter().map(|of| match of {
        ProviderCapability::Identification => "Matches".to_owned(),
        ProviderCapability::Credits => "Credits".to_owned(),
        ProviderCapability::Covers => "Covers".to_owned(),
        ProviderCapability::Portraits => "Portraits".to_owned(),
        ProviderCapability::Headers => "Headers".to_owned(),
        of => spaced(of.as_str()),
    });
    let mut said = vec![asked_for.collect::<Vec<_>>().join(", ")];
    if of.pause {
        said.push("Paused".to_owned());
    }
    said.extend(of.credential.as_ref().and_then(|held| {
        let place = place(&held.set_by);
        let set = place.map(|at| format!(", set {at}")).unwrap_or_default();
        match &held.state {
            CredentialState::Set => place.map(|at| format!("Token {at}")),
            CredentialState::None => Some("Token missing".to_owned()),
            CredentialState::Unusable => Some(format!("Token unreadable{set}")),
            CredentialState::Refused => Some(format!("Token refused{set}")),
            state => Some(format!("Token {}", spaced(state.as_str()))),
        }
    }));
    said.extend(of.waits.iter().map(|wait| {
        let at = until(wait.ends_at_ms, clock);
        match wait.cause {
            ProviderWaitCause::Search => format!("Searches resume {at}"),
            ProviderWaitCause::Global => format!("Rate limited · Next try {at}"),
            ProviderWaitCause::Hub => format!("Not answering · Next try {at}"),
            _ => format!("Next try {at}"),
        }
    }));
    said.extend(set_by(&of.on.set_by));
    said.join(" · ")
}

fn until(ms: u64, clock: &Clock) -> String {
    when(i64::try_from(ms).unwrap_or(i64::MAX), clock)
}

pub(super) fn measure(of: &CoverageMeasure) -> String {
    match of {
        CoverageMeasure::Identification => "Album matches".to_owned(),
        CoverageMeasure::Credits => "Credits".to_owned(),
        CoverageMeasure::Covers => "Covers".to_owned(),
        CoverageMeasure::Portraits => "Artist portraits".to_owned(),
        CoverageMeasure::Headers => "Artist headers".to_owned(),
        of => spaced(of.as_str()),
    }
}

pub(super) fn state(state: &CoverageState, of: &CoverageMeasure) -> String {
    let is_match = *of == CoverageMeasure::Identification;
    let said = match state {
        CoverageState::Local => "Your files",
        CoverageState::Chosen => "Your choice",
        CoverageState::Fetched if is_match => "Matched",
        CoverageState::Fetched => "Found online",
        CoverageState::Review => "Needs review",
        CoverageState::Waiting => "Not looked up yet",
        CoverageState::Failed => "Failed",
        CoverageState::Paused => "Paused",
        CoverageState::Blocked => match of {
            CoverageMeasure::Identification => "Not enough to look up",
            CoverageMeasure::Portraits | CoverageMeasure::Headers => "Needs an artist ID",
            _ => "Needs a match first",
        },
        CoverageState::NoCredential => "Token missing",
        CoverageState::CredentialRefused => "Token refused",
        CoverageState::Off => "Lookups off",
        CoverageState::Unreadable => "Unreadable reply",
        CoverageState::Absent if is_match => "No match",
        CoverageState::Absent => "Nothing found",
        CoverageState::Unrecognized(word) => return spaced(word),
    };
    said.to_owned()
}

/// How many are still to be looked up, and when those that failed are.
pub(super) fn left(of: &CoverageOf, clock: &Clock) -> Option<String> {
    let left = thousands(of.outstanding.into());
    let next = |at| format!("{left} to look up · Next try {}", until(at, clock));
    let left = (of.outstanding > 0).then(|| format!("{left} to look up"));
    left.map(|left| of.earliest_retry_at_ms.map_or(left, next))
}

/// Why the last try failed, and when the next one is.
pub(super) fn failure(of: &CoverageFailure, clock: &Clock) -> String {
    let next = format!("Next try {}", until(of.retry_at_ms, clock));
    match &of.reason {
        Some(reason) => format!("{} · {next}", reason.trim_end_matches('.')),
        None => next,
    }
}

/// How a locale writes a time and a day, as far as these lines show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Style {
    /// "2:02 PM" rather than "14:02".
    pub hour12: bool,
    /// "Nov 17" rather than "17 Nov".
    pub month_first: bool,
}

impl Style {
    /// British English's, as the tests write.
    #[cfg(test)]
    pub(crate) const BRITISH: Self = Self {
        hour12: false,
        month_first: false,
    };

    /// The style of a BCP 47 language tag, as `Intl` would write it: the
    /// United States put the month first and count twelve hours, as do the
    /// few other places listed; everywhere else, the day first and
    /// twenty-four hours.
    pub(crate) fn of_locale(tag: &str) -> Self {
        let mut parts = tag.split(['-', '_']);
        let language = parts.next().unwrap_or("").to_ascii_lowercase();
        let region = parts
            .find(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_alphabetic()))
            .map(str::to_ascii_uppercase);
        let region = region.as_deref();
        // A bare "en" is American English, as `Intl` takes it.
        let american = language == "en" && matches!(region, None | Some("US"));
        Self {
            hour12: american
                || matches!(
                    region,
                    Some("CA" | "AU" | "NZ" | "IN" | "PH" | "PK" | "EG" | "SA")
                ),
            month_first: american || (language == "en" && region == Some("PH")),
        }
    }
}

/// How to write times: now, the zone they are read in, and the style.
#[derive(Debug, Clone)]
pub(crate) struct Clock {
    /// Unix milliseconds.
    pub now: i64,
    pub zone: TimeZone,
    pub style: Style,
}

impl Clock {
    /// The day `ms` falls on in the clock's zone.
    fn date(&self, ms: i64) -> Option<Date> {
        Some(
            Timestamp::from_millisecond(ms)
                .ok()?
                .to_zoned_datetime(self.zone.clone())
                .date(),
        )
    }
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn month(date: Date) -> &'static str {
    MONTHS
        .get(usize::try_from(date.month() - 1).unwrap_or(0))
        .copied()
        .unwrap_or("")
}

/// A day of the month and its month, with its year or not: "17 Nov",
/// "Nov 17, 2025".
fn written_day(date: Date, year: bool, style: Style) -> String {
    match (style.month_first, year) {
        (true, true) => format!("{} {}, {}", month(date), date.day(), date.year()),
        (true, false) => format!("{} {}", month(date), date.day()),
        (false, true) => format!("{} {} {}", date.day(), month(date), date.year()),
        (false, false) => format!("{} {}", date.day(), month(date)),
    }
}

fn time_of_day(at: jiff::civil::Time, style: Style) -> String {
    if style.hour12 {
        let hour = match at.hour() % 12 {
            0 => 12,
            hour => hour,
        };
        let half = if at.hour() < 12 { "AM" } else { "PM" };
        // `Intl` puts a narrow space before AM and PM; WebKit writes a
        // plain one, for the pages that read times back.
        format!("{hour}:{:02} {half}", at.minute())
    } else {
        format!("{}:{:02}", at.hour(), at.minute())
    }
}

/// A moment, near now: "today at 14:02", "yesterday at 9:15", "17 Nov at
/// 14:02", "17 Nov 2025 at 14:02".
pub(crate) fn when(ms: i64, clock: &Clock) -> String {
    let Ok(at) = Timestamp::from_millisecond(ms) else {
        return String::new();
    };
    let at = at.to_zoned_datetime(clock.zone.clone());
    let time = time_of_day(at.time(), clock.style);
    let day = at.date();
    let today = clock.date(clock.now).unwrap_or(day);
    let days = today.until(day).map_or(0, |span| span.get_days());
    match days {
        0 => format!("today at {time}"),
        -1 => format!("yesterday at {time}"),
        1 => format!("tomorrow at {time}"),
        _ => {
            let date = written_day(day, day.year() != today.year(), clock.style);
            format!("{date} at {time}")
        }
    }
}

/// The same, starting a sentence.
pub(crate) fn when_capital(ms: i64, clock: &Clock) -> String {
    capital(&when(ms, clock))
}

/// A span of days, collapsed when both ends share a year or month:
/// "Today", "28–30 Nov", "28–30 Nov 2025", "Nov 28–30, 2025",
/// "28 Nov – 2 Dec 2025", "28 Nov – today".
pub(crate) fn day_range(from_ms: i64, to_ms: i64, clock: &Clock) -> String {
    let (start_ms, end_ms) = if from_ms <= to_ms {
        (from_ms, to_ms)
    } else {
        (to_ms, from_ms)
    };
    let (Some(from), Some(to)) = (clock.date(start_ms), clock.date(end_ms)) else {
        return String::new();
    };
    let today = clock.date(clock.now).unwrap_or(to);
    let relative = |date: Date| match today.until(date).map_or(99, |span| span.get_days()) {
        0 => Some("today"),
        -1 => Some("yesterday"),
        1 => Some("tomorrow"),
        _ => None,
    };
    let word = |date: Date, year: bool| {
        relative(date)
            .map(str::to_owned)
            .unwrap_or_else(|| written_day(date, year, clock.style))
    };
    if from == to {
        return capital(&word(from, from.year() != today.year()));
    }
    let (rel_from, rel_to) = (relative(from), relative(to));
    if rel_from.is_none() && rel_to.is_none() && from.year() == to.year() {
        let year = from.year() != today.year();
        if from.month() == to.month() {
            return match (clock.style.month_first, year) {
                (true, true) => {
                    format!(
                        "{} {}–{}, {}",
                        month(from),
                        from.day(),
                        to.day(),
                        from.year()
                    )
                }
                (true, false) => format!("{} {}–{}", month(from), from.day(), to.day()),
                (false, true) => {
                    format!(
                        "{}–{} {} {}",
                        from.day(),
                        to.day(),
                        month(from),
                        from.year()
                    )
                }
                (false, false) => format!("{}–{} {}", from.day(), to.day(), month(from)),
            };
        }
        let a = written_day(from, false, clock.style);
        let b = written_day(to, year, clock.style);
        return format!("{a} – {b}");
    }
    let a = word(from, from.year() != today.year());
    let b = word(to, to.year() != today.year());
    format!("{} – {b}", capital(&a))
}

pub(crate) fn capital(said: &str) -> String {
    let mut chars = said.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn ended(state: JobState) -> bool {
    state.ended()
}

/// What a scan found, as one line: "4,812 files: 12 new, 3 changed".
pub(crate) fn scan_found(summary: &ScanSummary) -> String {
    let changes = [
        (summary.new, "new"),
        (summary.changed, "changed"),
        (summary.moved, "moved"),
        (summary.returned, "back"),
        (summary.missing, "missing"),
        (summary.unreadable, "unreadable"),
    ];
    let said: Vec<String> = changes
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, word)| format!("{} {word}", thousands(*n)))
        .collect();
    let files = format!(
        "{} {}",
        thousands(summary.files),
        if summary.files == 1 { "file" } else { "files" }
    );
    if said.is_empty() {
        format!("{files}, none changed")
    } else {
        format!("{files}: {}", said.join(", "))
    }
}

/// How a scan that is running is getting on: "Reading 1,234 of 5,000 files".
pub(crate) fn scan_progress(job: &Job) -> String {
    match (job.state, job.total) {
        (JobState::Queued, _) => "Waiting to start".to_owned(),
        (JobState::Canceling, _) => "Stopping".to_owned(),
        (_, None) => "Looking for files".to_owned(),
        (_, Some(total)) => format!(
            "Reading {} of {} files",
            thousands(job.done),
            thousands(total)
        ),
    }
}

/// How a scan that has ended came out, as one line.
pub(crate) fn scan_ended(job: &Job, clock: &Clock) -> String {
    let at = job
        .finished_at_ms
        .map_or(String::new(), |at| format!(" {}", when(at, clock)));
    match job.state {
        JobState::Failed => format!(
            "The last scan failed{at}{}",
            job.error
                .as_ref()
                .map_or(String::new(), |error| format!(": {error}"))
        ),
        JobState::Canceled => format!("The last scan was stopped{at}"),
        _ => format!(
            "Last scanned{at}{}",
            job.scan
                .as_ref()
                .map_or(String::new(), |scan| format!(". {}", scan_found(scan)))
        ),
    }
}

/// How changes to a folder are noticed: "Watching", "Polling (no events)",
/// "Offline", or nothing when a newer hub's state comes with no words.
pub(crate) fn watch_state(folder: &WatchedFolder) -> Option<String> {
    Some(match &folder.state {
        WatchState::Watching => "Watching".to_owned(),
        WatchState::Offline => "Offline".to_owned(),
        WatchState::Polling => match &folder.detail {
            Some(detail) => format!("Polling ({detail})"),
            None => "Polling".to_owned(),
        },
        // From a newer hub: what it says of it, if anything.
        WatchState::Unrecognized(_) => folder.detail.clone().filter(|d| !d.trim().is_empty())?,
    })
}

/// The last rescan or import a folder had on its own: "Rescanned on its own today at 1:40".
pub(crate) fn last_auto(folder: &WatchedFolder, clock: &Clock) -> Option<String> {
    let run = folder.last_auto.as_ref()?;
    let music = folder.kind == WatchedKind::Music;
    let did = if music { "Rescanned" } else { "Imported" };
    let at = when(run.finished_at_ms.unwrap_or(run.started_at_ms), clock);
    Some(match run.state {
        JobState::Failed => format!("{did} on its own {at}, and failed"),
        JobState::Queued | JobState::Running => {
            let doing = if music { "Rescanning" } else { "Importing" };
            format!("{doing} on its own")
        }
        _ => format!("{did} on its own {at}"),
    })
}

/// What an import of pictures found: "182 of 240 artists have a picture".
pub(crate) fn pictures_found(imported: &ImagesImported) -> String {
    let pictured = imported.by_mbid + imported.by_name;
    let mut said = format!(
        "{} of {} artists have a picture",
        thousands(pictured),
        thousands(imported.artists)
    );
    if imported.unreadable > 0 {
        said.push_str(&format!(
            "; {} could not be read",
            thousands(imported.unreadable)
        ));
    }
    said
}

/// When the history is next imported: "Today at 20:02", "Importing now",
/// or why only by hand.
pub(crate) fn next_import(schedule: &ImportSchedule, clock: &Clock) -> String {
    if schedule.running {
        return "Importing now".to_owned();
    }
    if let Some(off) = &schedule.off {
        return format!("Only by hand: {off}");
    }
    match schedule.next_at_ms {
        Some(next) => when_capital(next, clock),
        None => "Not planned".to_owned(),
    }
}

/// How the last import of the history came out.
pub(crate) fn last_import(schedule: &ImportSchedule, clock: &Clock) -> String {
    let Some(last) = &schedule.last else {
        return "Never".to_owned();
    };
    let at = when_capital(last.ended_at_ms, clock);
    match last.state {
        JobState::Failed => format!(
            "{at}, failed{}",
            last.failure
                .as_ref()
                .map_or(String::new(), |failure| format!(": {failure}"))
        ),
        JobState::Canceled => format!("{at}, stopped"),
        _ => at,
    }
}

/// A day as `YYYY-MM-DD`, written for a person: "1 Jun 2009".
pub(crate) fn day(date: &str, style: Style) -> String {
    match date.parse::<Date>() {
        Ok(parsed) => written_day(parsed, true, style),
        Err(_) => date.to_owned(),
    }
}

/// The day before `YYYY-MM-DD`.
pub(crate) fn day_before(date: &str) -> String {
    date.parse::<Date>()
        .ok()
        .and_then(|parsed| parsed.yesterday().ok())
        .map_or_else(|| date.to_owned(), |before| before.to_string())
}

/// The days a zone holds: "Always", "From 1 Jun 2009", "Up to 31 May
/// 2009", "1 Jun 2009 to 31 May 2010".
pub(crate) fn zone_span(period: &TimeZonePeriod, style: Style) -> String {
    let from = period.from_date.as_deref().map(|from| day(from, style));
    let to = period
        .until_date
        .as_deref()
        .map(|until| day(&day_before(until), style));
    match (from, to) {
        (None, None) => "Always".to_owned(),
        (Some(from), None) => format!("From {from}"),
        (None, Some(to)) => format!("Up to {to}"),
        (Some(from), Some(to)) => format!("{from} to {to}"),
    }
}

/// Today in the clock's zone, as `YYYY-MM-DD`.
pub(crate) fn today(clock: &Clock) -> String {
    clock
        .date(clock.now)
        .map_or_else(String::new, |date| date.to_string())
}

/// Whether `text` is a day as the server takes one: `YYYY-MM-DD`, on the
/// calendar, from the year 1.
pub(crate) fn is_day(text: &str) -> bool {
    let shaped = text.len() == 10
        && text.bytes().enumerate().all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    shaped
        && text
            .parse::<jiff::civil::Date>()
            .is_ok_and(|day| day.year() > 0)
}

/// A zone's name as the list writes it: "America/New York".
pub(crate) fn zone_name(zone: &str) -> String {
    zone.replace('_', " ")
}

/// The zone the system is in, by its IANA name.
pub(crate) fn system_zone() -> String {
    TimeZone::system()
        .iana_name()
        .map_or_else(|| "UTC".to_owned(), str::to_owned)
}

/// Every zone a person may choose, by its IANA name, sorted: the
/// canonical ones `Intl.supportedValuesOf('timeZone')` lists, without the
/// database's old aliases.
pub(crate) fn all_zones() -> Vec<String> {
    const AREAS: [&str; 10] = [
        "Africa/",
        "America/",
        "Antarctica/",
        "Arctic/",
        "Asia/",
        "Atlantic/",
        "Australia/",
        "Europe/",
        "Indian/",
        "Pacific/",
    ];
    let mut zones: Vec<String> = jiff::tz::db()
        .available()
        .map(|name| name.as_str().to_owned())
        .filter(|name| AREAS.iter().any(|area| name.starts_with(area)) || name == "UTC")
        .collect();
    zones.sort();
    zones.dedup();
    zones
}

/// The last part of a path, as a root's name.
pub(crate) fn folder_name(path: &str, otherwise: &str) -> String {
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if name.is_empty() {
        otherwise.to_owned()
    } else {
        name.chars().take(100).collect()
    }
}

/// `text` broken into lines where WebKit would break it, not where GPUI's
/// rules of Unicode would: a path wraps whole rather than at its folders
/// (a word joiner holds each slash to what follows), and may start a line
/// after a space (a zero-width space lets it). Neither takes any room.
pub(crate) fn unbroken_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '/' && out.ends_with(' ') {
            out.push('\u{200b}');
        }
        out.push(c);
        if c == '/' && chars.peek().is_some_and(|next| next.is_alphanumeric()) {
            out.push('\u{2060}');
        }
    }
    out
}

/// Read-only hub-locality wording for controls managed on the library hub.
pub(crate) fn managed_on_hub(hub: &str) -> String {
    format!("Managed on {hub}")
}

/// Guidance for configuring `lastfm.env` when connected to a hub as a satellite.
pub(crate) fn satellite_lastfm_setup(hub: &str) -> String {
    format!(
        "Put a Last.fm API key and secret in lastfm.env in {hub}’s data folder, readable only by \
         you, then restart Ritornel there."
    )
}

/// Wording when a satellite's hub was built without Last.fm, preserving the hub's casing.
pub(crate) fn satellite_lastfm_unavailable(hub: &str) -> String {
    if hub == "the hub" {
        "The hub was built without Last.fm.".to_owned()
    } else {
        format!("{hub} was built without Last.fm.")
    }
}

/// Whether a job has ended.
pub(crate) fn is_ended(job: &Job) -> bool {
    ended(job.state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ritornel_contract::{AutoRun, AutoTrigger, Id, LastImport, Receipt};

    #[test]
    fn provider_line_says_what_it_is_for_and_what_is_in_the_way() {
        let mut of: Provider = serde_json::from_value(serde_json::json!({
            "key": "discogs", "name": "Discogs", "capabilities": ["credits", "covers"],
            "on": {"value": true, "setBy": "call"}, "url": {"setBy": "default"},
            "credential": {"state": "set", "setBy": "call"}, "paceMs": 1100, "options": {},
            "pause": false, "waits": [], "active": [],
        }))
        .unwrap_or_else(|error| unreachable!("a provider: {error}"));
        assert_eq!(provider(&of, &clock()), "Credits, Covers");
        of.pause = true;
        of.on.set_by = SetBy::File;
        if let Some(held) = &mut of.credential {
            held.state = CredentialState::Refused;
        }
        let ends_at_ms = u64::try_from(utc(2026, 11, 17, 16, 30)).unwrap_or(0);
        of.waits.push(ritornel_contract::ProviderWait {
            cause: ProviderWaitCause::Hub,
            ends_at_ms,
        });
        assert_eq!(
            provider(&of, &clock()),
            "Credits, Covers · Paused · Token refused · Not answering · Next try today at \
             16:30 · Set in config.toml"
        );
    }

    #[test]
    fn coverage_states_are_words_and_not_codes() {
        for of in CoverageMeasure::ALL {
            for each in CoverageState::ALL {
                assert!(!state(each, of).contains('_'), "{each:?}");
            }
        }
        let newer = CoverageState::parse("sent_away");
        assert_eq!(state(&newer, &CoverageMeasure::Covers), "sent away");
        let absent = CoverageState::Absent;
        assert_eq!(state(&absent, &CoverageMeasure::Identification), "No match");
        assert_eq!(state(&absent, &CoverageMeasure::Covers), "Nothing found");
        let blocked = |of| state(&CoverageState::Blocked, &of);
        assert_eq!(
            blocked(CoverageMeasure::Identification),
            "Not enough to look up"
        );
        assert_eq!(blocked(CoverageMeasure::Headers), "Needs an artist ID");
        assert_eq!(blocked(CoverageMeasure::Credits), "Needs a match first");
    }

    #[test]
    fn coverage_line_says_what_is_left() {
        let mut of: CoverageOf = serde_json::from_value(serde_json::json!({
            "measure": "covers", "unit": "release", "total": 1200, "covered": 1, "outstanding": 0,
            "states": [], "providers": [],
        }))
        .unwrap_or_else(|error| unreachable!("a measure: {error}"));
        assert_eq!(left(&of, &clock()), None);
        of.outstanding = 1199;
        assert_eq!(left(&of, &clock()).as_deref(), Some("1,199 to look up"));
        of.earliest_retry_at_ms = u64::try_from(utc(2026, 11, 17, 16, 30)).ok();
        assert_eq!(
            left(&of, &clock()).as_deref(),
            Some("1,199 to look up · Next try today at 16:30")
        );
    }

    /// The button for it is off then.
    #[test]
    fn provider_says_where_its_token_is_that_a_call_may_not_change() {
        let of = |set_by: &str, state: &str| -> String {
            let of = serde_json::from_value(serde_json::json!({
                "key": "discogs", "name": "Discogs", "capabilities": ["credits"],
                "on": {"value": true, "setBy": "default"}, "url": {"setBy": "default"},
                "credential": {"state": state, "setBy": set_by}, "paceMs": 1100, "options": {},
                "pause": false, "waits": [], "active": [],
            }));
            provider(
                &of.unwrap_or_else(|error| unreachable!("{error}")),
                &clock(),
            )
        };
        assert_eq!(of("call", "set"), "Credits");
        assert_eq!(
            of("environment", "set"),
            "Credits · Token in the server’s environment"
        );
        assert_eq!(
            of("file", "set"),
            "Credits · Token in the server’s data folder"
        );
        assert_eq!(of("call", "refused"), "Credits · Token refused");
        assert_eq!(
            of("environment", "refused"),
            "Credits · Token refused, set in the server’s environment"
        );
        assert_eq!(
            of("file", "unusable"),
            "Credits · Token unreadable, set in the server’s data folder"
        );
    }

    /// 17 November 2026, 15:00 in London.
    fn clock() -> Clock {
        Clock {
            now: utc(2026, 11, 17, 15, 0),
            zone: TimeZone::get("Europe/London").unwrap_or(TimeZone::UTC),
            style: Style::BRITISH,
        }
    }

    fn utc(year: i16, month: i8, day: i8, hour: i8, minute: i8) -> i64 {
        jiff::civil::date(year, month, day)
            .at(hour, minute, 0, 0)
            .to_zoned_datetime(TimeZone::UTC)
            .map_or(0, |zoned| zoned.timestamp().as_millisecond())
    }

    fn id(n: u8) -> Id {
        format!("00000000-0000-0000-0000-0000000000{n:02}")
            .parse()
            .unwrap_or_else(|_| Id::new_v7(0, [0; 10]))
    }

    fn job(state: JobState) -> Job {
        Job {
            job_id: id(1).into(),
            kind: "scan".to_owned(),
            target: None,
            state,
            done: 0,
            total: None,
            bytes: 0,
            failed: 0,
            skipped: 0,
            label: None,
            error: None,
            created_at_ms: 0,
            started_at_ms: None,
            finished_at_ms: None,
            scan: None,
            sync: None,
        }
    }

    #[test]
    fn is_day_takes_only_calendar_days_as_yyyy_mm_dd() {
        assert!(is_day("2024-02-29"));
        assert!(is_day("2000-02-29"));
        assert!(is_day("0001-01-01"));
        for text in [
            "2023-02-29",
            "1900-02-29",
            "2024-04-31",
            "2024-00-10",
            "2024-13-01",
            "２０２４-03-14",
            "٢٠٢٤-03-14",
            "2024-3-14",
            "14/03/2024",
            "20240314",
            "0000-01-01",
            "2024-03-14 ",
            "",
        ] {
            assert!(!is_day(text), "{text:?}");
        }
    }

    #[test]
    fn says_a_time_by_the_day_it_falls_on() {
        let clock = clock();
        assert_eq!(when(utc(2026, 11, 17, 14, 2), &clock), "today at 14:02");
        assert_eq!(when(utc(2026, 11, 16, 9, 15), &clock), "yesterday at 9:15");
        assert_eq!(when(utc(2026, 11, 18, 2, 2), &clock), "tomorrow at 2:02");
        assert_eq!(when(utc(2026, 3, 3, 12, 0), &clock), "3 Mar at 12:00");
        assert_eq!(
            when(utc(2025, 11, 17, 12, 0), &clock),
            "17 Nov 2025 at 12:00"
        );
    }

    #[test]
    fn writes_an_american_time_and_day_as_intl_does() {
        let clock = Clock {
            style: Style::of_locale("en-US"),
            ..clock()
        };
        assert_eq!(when(utc(2026, 11, 17, 14, 2), &clock), "today at 2:02 PM");
        assert_eq!(
            when(utc(2025, 11, 17, 0, 5), &clock),
            "Nov 17, 2025 at 12:05 AM"
        );
        assert_eq!(Style::of_locale("en-GB"), Style::BRITISH);
        assert_eq!(Style::of_locale("de-DE"), Style::BRITISH);
        assert!(Style::of_locale("en").month_first);
    }

    #[test]
    fn says_what_a_scan_changed_and_leaves_out_what_it_did_not() {
        let found = ScanSummary {
            files: 4812,
            new: 12,
            changed: 3,
            ..ScanSummary::default()
        };
        assert_eq!(scan_found(&found), "4,812 files: 12 new, 3 changed");
        let one = ScanSummary {
            files: 1,
            unchanged: 1,
            ..ScanSummary::default()
        };
        assert_eq!(scan_found(&one), "1 file, none changed");
        let ended = Job {
            finished_at_ms: Some(utc(2026, 11, 17, 14, 2)),
            scan: Some(ScanSummary {
                files: 20,
                missing: 2,
                ..ScanSummary::default()
            }),
            ..job(JobState::Succeeded)
        };
        assert_eq!(
            scan_ended(&ended, &clock()),
            "Last scanned today at 14:02. 20 files: 2 missing"
        );
        let failed = Job {
            error: Some("the folder is gone".to_owned()),
            ..job(JobState::Failed)
        };
        assert_eq!(
            scan_ended(&failed, &clock()),
            "The last scan failed: the folder is gone"
        );
    }

    #[test]
    fn counts_the_artists_with_a_picture() {
        let imported = ImagesImported {
            receipt: Receipt::done(id(2).into(), None),
            artists: 240,
            by_mbid: 150,
            by_name: 32,
            without: 58,
            unreadable: 0,
            dropped: 0,
            ambiguous: 0,
        };
        assert_eq!(
            pictures_found(&imported),
            "182 of 240 artists have a picture"
        );
        let unread = ImagesImported {
            unreadable: 3,
            ..imported
        };
        assert_eq!(
            pictures_found(&unread),
            "182 of 240 artists have a picture; 3 could not be read"
        );
    }

    #[test]
    fn says_when_the_history_was_and_will_be_imported() {
        let clock = clock();
        assert_eq!(last_import(&ImportSchedule::default(), &clock), "Never");
        let failed = ImportSchedule {
            last: Some(LastImport {
                ended_at_ms: utc(2026, 11, 17, 9, 0),
                state: JobState::Failed,
                failure: Some("Last.fm did not answer".to_owned()),
            }),
            ..ImportSchedule::default()
        };
        assert_eq!(
            last_import(&failed, &clock),
            "Today at 9:00, failed: Last.fm did not answer"
        );
        let running = ImportSchedule {
            running: true,
            ..ImportSchedule::default()
        };
        assert_eq!(next_import(&running, &clock), "Importing now");
        let off = ImportSchedule {
            off: Some("no zones".to_owned()),
            ..ImportSchedule::default()
        };
        assert_eq!(next_import(&off, &clock), "Only by hand: no zones");
        let next = ImportSchedule {
            next_at_ms: Some(utc(2026, 11, 17, 21, 0)),
            ..ImportSchedule::default()
        };
        assert_eq!(next_import(&next, &clock), "Today at 21:00");
    }

    #[test]
    fn says_how_a_folder_is_watched_and_what_it_last_had_on_its_own() {
        let clock = clock();
        let folder = WatchedFolder {
            name: "music".to_owned(),
            kind: WatchedKind::Music,
            state: WatchState::Watching,
            detail: None,
            pending_since_at_ms: None,
            last_auto: None,
        };
        assert_eq!(watch_state(&folder).as_deref(), Some("Watching"));
        let polling = WatchedFolder {
            state: WatchState::Polling,
            detail: Some("no events".to_owned()),
            ..folder.clone()
        };
        assert_eq!(
            watch_state(&polling).as_deref(),
            Some("Polling (no events)")
        );
        let offline = WatchedFolder {
            state: WatchState::Offline,
            ..folder.clone()
        };
        assert_eq!(watch_state(&offline).as_deref(), Some("Offline"));
        // A state from a newer hub decides nothing: what it says, or nothing.
        let unknown = WatchedFolder {
            state: WatchState::parse("dozing"),
            ..polling.clone()
        };
        assert_eq!(watch_state(&unknown).as_deref(), Some("no events"));
        let wordless = WatchedFolder {
            detail: None,
            ..unknown.clone()
        };
        assert_eq!(watch_state(&wordless), None);
        assert_eq!(last_auto(&folder, &clock), None);
        let run = AutoRun {
            trigger: AutoTrigger::Change,
            started_at_ms: utc(2026, 11, 17, 13, 40),
            finished_at_ms: None,
            state: JobState::Succeeded,
            job_id: None,
        };
        let rescanned = WatchedFolder {
            last_auto: Some(AutoRun {
                finished_at_ms: Some(utc(2026, 11, 17, 13, 41)),
                ..run.clone()
            }),
            ..folder.clone()
        };
        assert_eq!(
            last_auto(&rescanned, &clock).as_deref(),
            Some("Rescanned on its own today at 13:41")
        );
        let pictures = WatchedFolder {
            kind: WatchedKind::Images,
            last_auto: Some(run.clone()),
            ..folder.clone()
        };
        assert_eq!(
            last_auto(&pictures, &clock).as_deref(),
            Some("Imported on its own today at 13:40")
        );
        let running = WatchedFolder {
            last_auto: Some(AutoRun {
                state: JobState::Running,
                ..run
            }),
            ..folder
        };
        assert_eq!(
            last_auto(&running, &clock).as_deref(),
            Some("Rescanning on its own")
        );
    }

    #[test]
    fn says_the_days_a_zone_holds_the_last_of_them_included() {
        let style = Style::BRITISH;
        let period = |zone: &str, from: Option<&str>, until: Option<&str>| TimeZonePeriod {
            zone_name: zone.to_owned(),
            from_date: from.map(str::to_owned),
            until_date: until.map(str::to_owned),
        };
        assert_eq!(day_before("2009-06-01"), "2009-05-31");
        assert_eq!(
            zone_span(&period("Europe/London", None, None), style),
            "Always"
        );
        assert_eq!(
            zone_span(&period("Europe/Helsinki", Some("2009-06-01"), None), style),
            "From 1 Jun 2009"
        );
        assert_eq!(
            zone_span(&period("Europe/London", None, Some("2009-06-01")), style),
            "Up to 31 May 2009"
        );
        assert_eq!(
            zone_span(
                &period("Asia/Tokyo", Some("2009-06-01"), Some("2010-06-01")),
                style
            ),
            "1 Jun 2009 to 31 May 2010"
        );
    }

    #[test]
    fn names_a_folder_after_the_last_part_of_its_path() {
        assert_eq!(folder_name("/Users/pat/Music", "Music"), "Music");
        assert_eq!(folder_name("/Volumes/Archive/FLAC/", "Music"), "FLAC");
        assert_eq!(folder_name("/", "Music"), "Music");
        let long = format!("/x/{}", "n".repeat(140));
        assert_eq!(folder_name(&long, "Music").chars().count(), 100);
    }

    #[test]
    fn keeps_a_path_whole_where_webkit_would() {
        assert_eq!(unbroken_paths("at /a/b"), "at \u{200b}/\u{2060}a/\u{2060}b");
        assert_eq!(unbroken_paths("1/2 and / x"), "1/\u{2060}2 and \u{200b}/ x");
    }

    #[test]
    fn lists_the_zones_a_person_may_choose() {
        let zones = all_zones();
        assert!(zones.iter().any(|zone| zone == "Europe/London"));
        assert!(zones.iter().any(|zone| zone == "America/New_York"));
        assert!(!zones.iter().any(|zone| zone.starts_with("US/")));
        assert_eq!(zone_name("America/New_York"), "America/New York");
    }

    #[test]
    fn satellite_wording_names_hub_and_points_lastfm_env_at_hub() {
        assert_eq!(managed_on_hub("Studio Mac"), "Managed on Studio Mac");
        assert_eq!(managed_on_hub("the hub"), "Managed on the hub");

        let named = satellite_lastfm_setup("Studio Mac");
        assert!(named.contains("Studio Mac’s data folder"));
        assert!(named.contains("lastfm.env"));
        assert!(named.contains("restart Ritornel there"));
        assert!(!named.contains("is configured"));

        let fallback = satellite_lastfm_setup("the hub");
        assert!(fallback.contains("the hub’s data folder"));
        assert!(fallback.contains("lastfm.env"));

        assert_eq!(
            satellite_lastfm_unavailable("the hub"),
            "The hub was built without Last.fm."
        );
        assert_eq!(
            satellite_lastfm_unavailable("nas"),
            "nas was built without Last.fm."
        );
    }
}
