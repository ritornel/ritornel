//! What the pages say and how they take their room: counts, lengths, the
//! line of facts beside the actions, the picture of your years, an album's
//! credits, and the columns on artist and album pages. Their tests come with
//! them.

use ritornel_contract::{
    AlbumPage, DominantColor, HistoryOf, RecordType, Shelf, YearPlays, YearSpan,
};

/// Why a call was not answered while the hub is away.
pub(crate) const HUB_SILENT: &str = "The hub doesn’t answer.";

/// A count with its thousands set apart: "1,200".
pub(crate) fn thousands(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A count and its noun: "1 album", "12 albums".
pub(crate) fn plural(count: u64, one: &str) -> String {
    format!(
        "{} {}{}",
        thousands(count),
        one,
        if count == 1 { "" } else { "s" }
    )
}

/// A track's length, as a clock: "4:05".
pub(crate) fn clock(ms: u64) -> String {
    let seconds = (ms + 500) / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// A record's length: "48 min", "1 h 12 min", "2 h".
pub(crate) fn length(ms: u64) -> String {
    if ms < 60_000 {
        return clock(ms);
    }
    let minutes = (ms + 30_000) / 60_000;
    if minutes < 60 {
        return format!("{minutes} min");
    }
    let hours = minutes / 60;
    if minutes.is_multiple_of(60) {
        format!("{hours} h")
    } else {
        format!("{hours} h {} min", minutes % 60)
    }
}

/// The primary type on the album link and in the release type filter.
pub(crate) fn release_type(kind: RecordType) -> &'static str {
    match kind {
        RecordType::Album => "Album",
        RecordType::Ep => "EP",
        RecordType::Single => "Single",
        RecordType::Broadcast => "Broadcast",
        RecordType::Other => "Other",
    }
}

/// What a release says that was put together of this many discs.
pub(crate) fn joined_from(discs: usize) -> String {
    format!("Joined from {}", plural(discs as u64, "disc"))
}

/// The heading of a disc, with the title it has of its own. One that only says which disc
/// it is adds nothing.
pub(crate) fn disc_heading(disc: i64, title: Option<&str>) -> String {
    let number = format!("Disc {disc}");
    match title {
        Some(title) if !title.trim().eq_ignore_ascii_case(&number) => {
            format!("{number} · {title}")
        }
        _ => number,
    }
}

/// The facts under an album's name, after its type link: its
/// tracks and its length.
pub(crate) fn album_facts(page: &AlbumPage) -> String {
    let mut parts: Vec<String> = Vec::new();
    if page.shelf == Shelf::Live {
        parts.push("Live".to_owned());
    }
    parts.push(plural(page.tile.track_count, "track"));
    if page.tile.duration_ms > 0 {
        parts.push(length(page.tile.duration_ms));
    }
    parts.join(" · ")
}

/// One year of the picture of your years.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Bar {
    pub year: i32,
    /// How tall, as a share of the tallest, from 3 to 100; 0 for a year with no plays.
    pub height: f32,
    /// The year played most: the first of those that tie.
    pub peak: bool,
}

/// A bar for every year of `span`, each as tall as the square root of its
/// share of the most, so that the quiet years still show.
pub(crate) fn bars(years: &[YearPlays], span: YearSpan) -> Vec<Bar> {
    let most = years
        .iter()
        .map(|year| year.plays)
        .max()
        .unwrap_or(0)
        .max(1);
    let peak = years
        .iter()
        .find(|year| year.plays == most)
        .map(|year| year.year);
    (span.from_year..=span.to_year)
        .map(|year| {
            let played = years
                .iter()
                .find(|each| each.year == year)
                .map_or(0, |each| each.plays);
            Bar {
                year,
                height: if played == 0 {
                    0.
                } else {
                    ((played as f32 / most as f32).sqrt() * 100.).max(3.)
                },
                peak: played > 0 && Some(year) == peak,
            }
        })
        .collect()
}

/// What the axis under the picture says: its first year, the one between and its last.
pub(crate) fn axis(span: YearSpan) -> [String; 3] {
    let middle = (f64::from(span.from_year) + f64::from(span.to_year)) / 2.;
    [
        span.from_year.to_string(),
        (middle.round() as i32).to_string(),
        span.to_year.to_string(),
    ]
}

/// The hue a picture borrows from the artwork beside it, its strength held
/// down so that it tints and does not shout. `None` keeps the accent.
pub(crate) fn tint(color: Option<DominantColor>) -> Option<(u16, u8)> {
    color.map(|color| (color.hue, color.saturation.clamp(18, 58)))
}

/// Whether a page has a picture of its years to show: dated plays, of a
/// history that has begun.
pub(crate) fn pictured(history: Option<&HistoryOf>) -> Option<(&HistoryOf, YearSpan)> {
    let history = history?;
    let span = history.span?;
    (!history.years.is_empty()).then_some((history, span))
}

/// Where an album's cover goes, and how large it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AlbumColumns {
    /// Whether the cover stays beside the scrolling tracks.
    pub beside: bool,
    pub cover: u32,
}

/// The tracks take up to 900 points and the cover has the rest, from 280
/// to 440; too narrow for two columns, the cover goes under the banner.
pub(crate) fn album_columns(content: f32) -> AlbumColumns {
    if content < 820. {
        return AlbumColumns {
            beside: false,
            cover: 240,
        };
    }
    AlbumColumns {
        beside: true,
        cover: (content * 0.27)
            .max(content - 964.)
            .clamp(280., 440.)
            .round() as u32,
    }
}

/// The gap between the tracks and the cover's column.
pub(crate) const COLUMN_GAP: f32 = 64.;

/// An artist's page: its words and how it takes its room.
pub(crate) mod artist {
    use ritornel_contract::{HistoryOf, Shelf};

    use super::{pictured, plural};

    /// Whether an artist's page has history with them to show: a picture
    /// of the years, or the records played most, which undated plays rank
    /// too.
    pub(crate) fn has_history(history: Option<&HistoryOf>) -> bool {
        pictured(history).is_some() || history.is_some_and(|history| !history.records.is_empty())
    }

    /// The facts under an artist's name: their albums and their other
    /// records, or their records, and their songs. The records of others they
    /// appear on are not theirs to count.
    pub(crate) fn artist_facts(shelves: &[(Option<Shelf>, u64)], songs: u64) -> String {
        let theirs = shelves
            .iter()
            .filter(|(shelf, _)| *shelf != Some(Shelf::AppearsOn));
        let records: u64 = theirs.clone().map(|(_, count)| count).sum();
        let albums = theirs
            .clone()
            .find(|(shelf, _)| *shelf == Some(Shelf::Albums))
            .map_or(0, |(_, count)| *count);
        let said = if albums > 0 {
            let mut said = plural(albums, "album");
            if records > albums {
                said.push_str(&format!(
                    " and {}",
                    plural(records - albums, "other record")
                ));
            }
            said
        } else {
            plural(records, "record")
        };
        if songs > 0 {
            format!("{said} · {}", plural(songs, "song"))
        } else {
            said
        }
    }

    /// The first kind of record has larger covers than the rest.
    pub(crate) const FIRST_CARD: f32 = 172.;
    pub(crate) const CARD: f32 = 132.;
    const FIRST_STEP: f32 = FIRST_CARD + 20.;
    const STEP: f32 = CARD + 20.;
    pub(crate) const SHELF_GAP: f32 = 56.;
    const HISTORY: f32 = 340.;
    pub(crate) const HISTORY_GAP: f32 = 52.;
    const WIDE: f32 = 1500.;
    /// Under the records, from this width the picture and the records played
    /// most sit side by side.
    pub(crate) const HISTORY_ACROSS: f32 = 1000.;

    /// How wide the records of each kind need to be laid side by side, each
    /// kind taking only the room it needs.
    pub(crate) fn records_width(counts: &[usize]) -> f32 {
        let kinds: Vec<usize> = counts.iter().copied().filter(|count| *count > 0).collect();
        if kinds.is_empty() {
            return 0.;
        }
        let shelves: f32 = kinds
            .iter()
            .enumerate()
            .map(|(at, count)| *count as f32 * if at == 0 { FIRST_STEP } else { STEP } - 20.)
            .sum();
        shelves + (kinds.len() - 1) as f32 * SHELF_GAP
    }

    /// Whether your history with an artist stands in a column beside their
    /// records: when there is history to show, and the window is wide or the
    /// records leave the room.
    pub(crate) fn history_beside(content: f32, counts: &[usize], history: bool) -> bool {
        history
            && (content + 80. >= WIDE || records_width(counts) <= content - HISTORY_GAP - HISTORY)
    }

    /// How wide that column is: about a quarter of the page, from 340 to 430 points.
    pub(crate) fn history_column(content: f32) -> f32 {
        (content * 0.23).clamp(HISTORY, 430.).round()
    }

    /// How many columns a list of songs takes across `content` points: a
    /// second from 1,040, and more as they fit at 480, 56 apart.
    pub(crate) fn song_columns(content: f32) -> usize {
        if content < 1040. {
            return 1;
        }
        (((content + 56.) / (480. + 56.)).floor() as usize).max(1)
    }
}

/// An album's credits: who is said to have done what, on which tracks, which
/// album it was matched to, and where the credits are from. See
/// docs/internals/album-credits.md for what the server sends.
pub(crate) mod credits {
    use std::collections::{HashMap, HashSet};

    use ritornel_client::Error;
    use ritornel_contract::{
        CreditEntry, CreditHeading, CreditProvider, CreditState, ErrorCode, ErrorReason,
        IdentificationOutcome, MatchComparisons, MatchedRelease, TrackId, TrackRow, TrackSpan,
    };

    use super::{HUB_SILENT, plural};

    pub(crate) const TITLE: &str = "Credits";
    pub(crate) const LOOKING: &str = "Looking up credits…";
    pub(crate) const SHOW_LESS: &str = "Show less";
    pub(crate) const HIDE_LATER: &str = "Hide more credits";
    pub(crate) const NOT_THIS: &str = "Not this album";
    pub(crate) const REMOVED: &str = "Match removed";
    pub(crate) const UNDO: &str = "Undo";
    pub(crate) const SOURCES: &str = "Sources:";
    pub(crate) const PORTRAITS: &str = "Portraits:";
    /// Discogs's terms ask for this sentence beside what came from it.
    pub(crate) const FROM_DISCOGS: &str = "Data provided by Discogs.";
    /// Discogs's terms ask for this notice in an application that uses its API.
    pub(crate) const ABOUT_DISCOGS: &str = "This application uses Discogs’ API but is not \
        affiliated with, sponsored or endorsed by Discogs. ‘Discogs’ is a trademark of Zink \
        Media, LLC.";

    /// A heading, or `None` for one from a newer server, which has no words here.
    pub(crate) fn heading(of: &CreditHeading) -> Option<&'static str> {
        Some(match of {
            CreditHeading::Performers => "Performers",
            CreditHeading::Writing => "Writing",
            CreditHeading::ProductionAndSound => "Production and sound",
            CreditHeading::Assistants => "Assistants",
            CreditHeading::Artwork => "Artwork",
            CreditHeading::Business => "Business",
            CreditHeading::Pressing => "This pressing",
            CreditHeading::Unrecognized(_) => return None,
        })
    }

    pub(crate) fn show_all(count: usize) -> String {
        format!("Show all {}", super::thousands(count as u64))
    }

    pub(crate) fn show_later(count: usize) -> String {
        format!("Show {}", plural(count as u64, "more credit"))
    }

    /// The accessible name of a button that others beside it are labelled as.
    pub(crate) fn of_heading(label: &str, heading: &str) -> String {
        format!("{label}: {heading}")
    }

    /// The entries that the server left out.
    pub(crate) fn left_out(count: u32) -> Option<String> {
        (count > 0).then(|| format!("{} not shown", plural(count.into(), "more credit")))
    }

    /// The number and the disc that the page's track list has for each track of
    /// an answer, in the order of the answer.
    pub(crate) struct Printed {
        each: Vec<Option<(i64, i64)>>,
        several_discs: bool,
    }

    impl Printed {
        /// `None` when the answer is about other tracks than the page lists, as
        /// it can be for as long as only one of the two has been read again.
        pub(crate) fn of(answered: &[TrackId], listed: &[TrackRow]) -> Option<Self> {
            use crate::tracks::{disc, number};
            if listed.len() != answered.len() {
                return None;
            }
            let mut listed: HashMap<TrackId, &TrackRow> =
                listed.iter().map(|song| (song.track_id, song)).collect();
            let discs: HashSet<i64> = listed.values().map(|song| disc(song)).collect();
            let place = |id: &TrackId| {
                let song = listed.remove(id)?;
                Some(number(song).map(|number| (disc(song), number)))
            };
            let each: Option<Vec<_>> = answered.iter().map(place).collect();
            Some(Self {
                each: each.filter(|_| listed.is_empty())?,
                several_discs: discs.len() > 1,
            })
        }

        fn total(&self) -> usize {
            self.each.len()
        }

        /// How many tracks some spans hold, where they are some of the album's:
        /// not all of them, and not none, which is that nobody knows which.
        fn partial(&self, spans: &[TrackSpan]) -> Option<usize> {
            let held = |span: &TrackSpan| (span.last - span.first) as usize + 1;
            let count: usize = spans.iter().map(held).sum();
            (count > 0 && count < self.total()).then_some(count)
        }

        /// Some of the album's tracks as the list has them: "track 3", "tracks
        /// 1–2, 4", or "disc 1, track 3; disc 2, tracks 1–2". `None` for all of
        /// them, and where the list has no number for one.
        fn reference(&self, spans: &[TrackSpan]) -> Option<String> {
            self.partial(spans)?;
            let mut discs: Vec<(i64, Vec<(i64, i64)>)> = Vec::new();
            for place in spans.iter().flat_map(|span| span.first..=span.last) {
                let (disc, number) = (*self.each.get(place as usize)?)?;
                if discs.last().is_none_or(|last| last.0 != disc) {
                    discs.push((disc, Vec::new()));
                }
                let (_, runs) = discs.last_mut()?;
                match runs.last_mut() {
                    Some((_, last)) if *last + 1 == number => *last = number,
                    _ => runs.push((number, number)),
                }
            }
            let said = discs.iter().map(|(disc, runs)| {
                let each = runs.iter().map(|(first, last)| match first == last {
                    true => first.to_string(),
                    false => format!("{first}–{last}"),
                });
                let numbers = each.collect::<Vec<_>>().join(", ");
                let one = matches!(runs[..], [(first, last)] if first == last);
                let noun = if one { "track" } else { "tracks" };
                match self.several_discs {
                    true => format!("disc {disc}, {noun} {numbers}"),
                    false => format!("{noun} {numbers}"),
                }
            });
            Some(said.collect::<Vec<_>>().join("; "))
        }
    }

    /// "3 of 12 tracks", for somebody who is not on all of them, or that nobody
    /// knows which.
    pub(crate) fn coverage(entry: &CreditEntry, printed: &Printed) -> Option<String> {
        if entry.tracks.is_empty() {
            return Some("Tracks not known".to_owned());
        }
        let count = printed.partial(&entry.tracks)?;
        let total = plural(printed.total() as u64, "track");
        Some(format!("{count} of {total}"))
    }

    pub(crate) fn roles(entry: &CreditEntry) -> String {
        let mut said: Vec<_> = entry.roles.iter().map(|role| role.text.clone()).collect();
        if entry.more_roles > 0 {
            said.push(format!("+{}", entry.more_roles));
        }
        said.join(" · ")
    }

    /// Preserve the printed numbers and gaps. Where a song has no number, give
    /// the count for its role rather than invent a number.
    pub(super) fn assignment(printed: &Printed, spans: &[TrackSpan]) -> String {
        if spans.is_empty() {
            return "Tracks not known".into();
        }
        if let Some(count) = printed.partial(spans) {
            return printed
                .reference(spans)
                .unwrap_or_else(|| format!("{count} of {} tracks", printed.total()));
        }
        "All tracks".into()
    }

    pub(crate) fn breakdown(entry: &CreditEntry, printed: &Printed) -> Vec<String> {
        let different = entry.roles.iter().any(|role| role.tracks != entry.tracks);
        if !different && printed.partial(&entry.tracks).is_none() {
            return Vec::new();
        }
        let mut lines = Vec::new();
        // The union can include tracks that no named role accounts for.
        if printed.partial(&entry.tracks).is_some()
            && !entry.roles.iter().any(|role| role.tracks == entry.tracks)
        {
            lines.push(assignment(printed, &entry.tracks));
        }
        lines.extend(
            entry
                .roles
                .iter()
                .map(|role| format!("{} · {}", role.text, assignment(printed, &role.tracks))),
        );
        lines
    }

    pub(crate) fn details(of: &ritornel_contract::AlbumDetails) -> Vec<(&'static str, String)> {
        let labels = of.labels.iter().map(|label| match &label.catalogue_number {
            Some(number) => format!("{} ({number})", label.name),
            None => label.name.clone(),
        });
        [
            ("Labels", labels.collect::<Vec<_>>().join(" · ")),
            ("Genres", of.genres.join(" · ")),
            ("Styles", of.styles.join(" · ")),
        ]
        .into_iter()
        .filter(|(_, words)| !words.is_empty())
        .collect()
    }

    /// How a match that is in force was made. `None` for any other outcome,
    /// one that is only suggested included.
    pub(crate) fn how(outcome: &IdentificationOutcome) -> Option<&'static str> {
        match outcome {
            IdentificationOutcome::Attached => Some("Matched automatically"),
            IdentificationOutcome::Chosen => Some("Matched by hand"),
            _ => None,
        }
    }

    pub(crate) use ritornel_contract::identification_reason as reason;

    pub(crate) fn lookup(result: &MatchComparisons) -> Option<String> {
        if let Some(delta) = &result.near_delta {
            return Some(format!("Closest release · {delta}"));
        }
        result.explanation().map(str::to_owned)
    }

    fn cd(format: &str) -> bool {
        matches!(
            format.to_ascii_lowercase().as_str(),
            "cd" | "cd-r"
                | "8cm cd"
                | "8cm cd-r"
                | "8cm cd+g"
                | "hdcd"
                | "hqcd"
                | "uhqcd"
                | "shm-cd"
                | "blu-spec cd"
                | "blu-spec cd2"
                | "cd+g"
                | "dts cd"
                | "mixed mode cd"
                | "minimax cd"
                | "copy control cd"
                | "data cd"
                | "enhanced cd"
                | "sacd"
                | "hybrid sacd"
                | "hybrid sacd (cd layer)"
                | "shm-sacd"
                | "dualdisc"
                | "dualdisc (cd side)"
                | "vinyldisc"
                | "vinyldisc (cd side)"
                | "dvdplus (cd side)"
        )
    }

    fn artist_key(name: &str) -> String {
        name.to_lowercase()
            .replace('’', "'")
            .replace(" & ", " and ")
    }

    /// Extra context for the two columns, only where the artist or format differs.
    pub(crate) fn comparison_details(
        result: &MatchComparisons,
        candidate: &MatchedRelease,
    ) -> Option<(String, String)> {
        let credit = candidate.artist.trim();
        let artist = result
            .local_artist
            .as_deref()
            .map(str::trim)
            .filter(|name| {
                !name.is_empty() && !credit.is_empty() && artist_key(name) != artist_key(credit)
            });
        let formats = candidate
            .formats
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let different_format = result.local_has_disc_layout == Some(true)
            && formats.clone().next().is_some()
            && !formats.clone().any(cd);
        if artist.is_none() && !different_format {
            return None;
        }
        let mut local = vec!["Your files"];
        let mut theirs = vec!["MusicBrainz"];
        if different_format {
            local.push("CD rip");
            theirs.extend(formats);
        }
        if let Some(name) = artist {
            local.push(name);
            theirs.push(credit);
        }
        Some((local.join(" · "), theirs.join(" · ")))
    }

    pub(crate) fn match_status(row: &ritornel_contract::Identification) -> String {
        use ritornel_contract::MatchState;
        match row.state {
            Some(MatchState::Looking) => "Looking up album…".into(),
            Some(MatchState::Review) => {
                if let Some(album) = &row.matched {
                    let mut line = format!("Suggested · {}", album.title);
                    let facts = facts(album);
                    if !facts.is_empty() {
                        line.push_str(" · ");
                        line.push_str(&facts);
                    }
                    if let Some(why) = row.reason.as_deref().and_then(reason) {
                        line.push_str(" · ");
                        line.push_str(why);
                    }
                    line
                } else {
                    plural(row.tied.len() as u64, "possible album")
                }
            }
            Some(MatchState::Unmatched) => {
                if let Some(near) = &row.near {
                    return format!("No match · {} · {}", near.candidate.title, near.delta);
                }
                row.reason
                    .as_deref()
                    .and_then(reason)
                    .map_or_else(|| "No match".into(), |why| format!("No match · {why}"))
            }
            _ => "Match unavailable".into(),
        }
    }

    /// What tells an album at a service from another, after its title.
    pub(crate) fn facts(of: &MatchedRelease) -> String {
        [
            Some(of.artist.clone()),
            of.year.map(|year| year.to_string()),
            of.country.clone(),
            Some(of.formats.join(", ")),
        ]
        .into_iter()
        .flatten()
        .filter(|fact| !fact.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
    }

    /// What is still to come from a service, or went wrong there. The other
    /// states are nothing that the page has to say.
    fn state(of: &CreditProvider) -> Option<String> {
        let name = &of.name;
        match of.state {
            CreditState::Waiting => Some(LOOKING.to_owned()),
            CreditState::Failed => Some(format!(
                "Couldn’t get credits from {name}. Trying again within an hour."
            )),
            CreditState::TokenRefused => Some(format!(
                "{name} rejected the access token. Update it on the server and restart."
            )),
            CreditState::Unreadable => Some(format!("Couldn’t read the credits from {name}.")),
            _ => None,
        }
    }

    /// One line for all the services, which says the same thing once.
    pub(crate) fn states(providers: &[CreditProvider]) -> Option<String> {
        let mut said: Vec<String> = Vec::new();
        for state in providers.iter().filter_map(state) {
            if !said.contains(&state) {
                said.push(state);
            }
        }
        (!said.is_empty()).then(|| said.join(" "))
    }

    pub(crate) fn search_error(error: &Error) -> String {
        if matches!(error, Error::Call(call) if call.kind() == ErrorCode::Invalid) {
            return "Check the artist and album names.".into();
        }
        identify_error(error)
    }

    pub(crate) fn identify_error(error: &Error) -> String {
        let call = match error {
            Error::Call(call) => call,
            Error::Transport(_) | Error::Timeout { .. } => return HUB_SILENT.into(),
            _ => return "Couldn’t identify the album.".into(),
        };
        match call.reason() {
            Some(ErrorReason::HubUnreachable) => HUB_SILENT.into(),
            Some(ErrorReason::LookupsOff) => "MusicBrainz lookups are off.".into(),
            Some(ErrorReason::NotBuilt) => "MusicBrainz lookups aren’t available.".into(),
            Some(ErrorReason::Busy) => {
                let retry = call
                    .data
                    .details
                    .get("retryAfterMs")
                    .and_then(|ms| ms.as_u64());
                let wait = retry.map_or_else(
                    || "Try again later.".into(),
                    |ms| format!("Try again in {}.", plural(ms.div_ceil(1000), "second")),
                );
                format!("MusicBrainz is busy. {wait}")
            }
            _ if call.kind() == ErrorCode::Invalid => "Check the selected edition.".into(),
            _ if call.kind() == ErrorCode::Unavailable => "MusicBrainz isn’t answering.".into(),
            _ => failure("Couldn’t identify the album", error),
        }
    }

    pub(crate) fn not_removed(error: &Error) -> String {
        failure("Couldn’t remove the match", error)
    }

    pub(crate) fn not_undone(error: &Error) -> String {
        failure("Couldn’t undo", error)
    }

    /// Why a call about the match failed. The server's own words are for when it
    /// refused, and say nothing to a person of a row that is out of date or of a
    /// permission.
    fn failure(what: &str, error: &Error) -> String {
        match error {
            Error::Call(refused) if refused.kind() == ErrorCode::PlanStale => {
                "The match changed. Check the album and try again.".to_owned()
            }
            Error::Call(refused) if refused.kind() == ErrorCode::Forbidden => {
                format!("{what}: you don’t have permission to change the library.")
            }
            Error::Call(refused) if refused.reason() != Some(ErrorReason::HubUnreachable) => {
                format!("{what}: {}.", refused.message.trim_end_matches('.'))
            }
            _ => HUB_SILENT.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::artist::*;
    use super::*;

    #[test]
    fn disc_is_headed_by_its_number_and_a_title_of_its_own() {
        assert_eq!(disc_heading(2, None), "Disc 2");
        assert_eq!(disc_heading(2, Some("Night Side")), "Disc 2 · Night Side");
        assert_eq!(disc_heading(1, Some("disc 1")), "Disc 1");
        assert_eq!(disc_heading(1, Some("Disc 2")), "Disc 1 · Disc 2");
        assert_eq!(joined_from(2), "Joined from 2 discs");
    }

    #[test]
    fn counts_and_times_read_as_a_person_says_them() {
        assert_eq!(plural(1, "album"), "1 album");
        assert_eq!(plural(12, "album"), "12 albums");
        assert_eq!(plural(1200, "song"), "1,200 songs");
        assert_eq!(clock(245_000), "4:05");
        assert_eq!(clock(59_600), "1:00");
        assert_eq!(length(20_000), "0:20");
        assert_eq!(length(48 * 60_000), "48 min");
        assert_eq!(length(72 * 60_000), "1 h 12 min");
        assert_eq!(length(120 * 60_000), "2 h");
    }

    #[test]
    fn says_an_artists_albums_and_other_records_and_not_the_records_of_others() {
        let shelves = [
            (Some(Shelf::Albums), 6),
            (Some(Shelf::Singles), 3),
            (Some(Shelf::Live), 2),
            (None, 1),
            (Some(Shelf::AppearsOn), 3),
        ];
        assert_eq!(
            artist_facts(&shelves, 143),
            "6 albums and 6 other records · 143 songs"
        );
        assert_eq!(
            artist_facts(&[(Some(Shelf::Albums), 1)], 11),
            "1 album · 11 songs"
        );
        assert_eq!(
            artist_facts(&[(Some(Shelf::Singles), 2)], 3),
            "2 records · 3 songs"
        );
    }

    #[test]
    fn has_a_bar_for_every_year_eased_so_the_quiet_years_show() {
        let years = [
            YearPlays {
                year: 2010,
                plays: 100,
            },
            YearPlays {
                year: 2012,
                plays: 25,
            },
            YearPlays {
                year: 2013,
                plays: 100,
            },
            YearPlays {
                year: 2014,
                plays: 0,
            },
            YearPlays {
                year: 2015,
                plays: 1,
            },
        ];
        let shown = bars(
            &years,
            YearSpan {
                from_year: 2009,
                to_year: 2016,
            },
        );
        let heights: Vec<i32> = shown.iter().map(|bar| bar.height.round() as i32).collect();
        assert_eq!(heights, [0, 100, 0, 50, 100, 0, 10, 0]);
        let peaks: Vec<i32> = shown
            .iter()
            .filter(|bar| bar.peak)
            .map(|bar| bar.year)
            .collect();
        assert_eq!(peaks, [2010]);
        let quiet = bars(
            &[
                YearPlays {
                    year: 2020,
                    plays: 10_000,
                },
                YearPlays {
                    year: 2021,
                    plays: 1,
                },
            ],
            YearSpan {
                from_year: 2020,
                to_year: 2021,
            },
        );
        assert_eq!(quiet.get(1).map(|bar| bar.height), Some(3.));
    }

    #[test]
    fn says_the_first_year_the_one_between_and_the_last() {
        assert_eq!(
            axis(YearSpan {
                from_year: 2007,
                to_year: 2026
            }),
            ["2007", "2017", "2026"]
        );
    }

    #[test]
    fn borrows_the_artworks_hue_at_a_strength_that_tints() {
        assert_eq!(
            tint(Some(DominantColor {
                hue: 212,
                saturation: 90
            })),
            Some((212, 58))
        );
        assert_eq!(
            tint(Some(DominantColor {
                hue: 30,
                saturation: 4
            })),
            Some((30, 18))
        );
        assert_eq!(tint(None), None);
    }

    #[test]
    fn has_the_cover_beside_the_tracks_from_820_points() {
        let columns = |content| album_columns(content);
        assert_eq!(
            columns(780.),
            AlbumColumns {
                beside: false,
                cover: 240
            }
        );
        assert_eq!(
            columns(1020.),
            AlbumColumns {
                beside: true,
                cover: 280
            }
        );
        assert_eq!(
            columns(1200.),
            AlbumColumns {
                beside: true,
                cover: 324
            }
        );
        assert_eq!(
            columns(1360.),
            AlbumColumns {
                beside: true,
                cover: 396
            }
        );
        assert_eq!(
            columns(1400.),
            AlbumColumns {
                beside: true,
                cover: 436
            }
        );
    }

    #[test]
    fn reckons_the_room_each_kind_of_record_needs() {
        assert_eq!(records_width(&[]), 0.);
        assert_eq!(records_width(&[1]), 172.);
        assert_eq!(
            records_width(&[3, 2]),
            3. * 192. - 20. + 56. + 2. * 152. - 20.
        );
        assert_eq!(records_width(&[3, 0, 2]), records_width(&[3, 2]));
        assert!(history_beside(1420., &[22, 3, 2, 2, 3], true));
        assert!(history_beside(1020., &[3], true));
        assert!(!history_beside(1020., &[6, 3], true));
        assert!(!history_beside(1920., &[1], false));
        assert_eq!(song_columns(1020.), 1);
        assert_eq!(song_columns(1040.), 2);
        assert_eq!(song_columns(1920.), 3);
    }

    #[test]
    fn an_artist_played_only_without_dates_still_has_history() {
        use ritornel_contract::{AlbumRef, AlbumTile, Id, RecordPlayed};
        let of = |years: Vec<YearPlays>, span: Option<YearSpan>, records: usize| HistoryOf {
            plays: 12,
            first_played_date: None,
            last_played_date: None,
            last_year: 0,
            years,
            span,
            records: (0..records)
                .map(|at| RecordPlayed {
                    tile: AlbumTile {
                        play_count: None,
                        album: AlbumRef::ReleaseGroup {
                            id: (Id::from_bytes([at as u8; 16])).into(),
                        },
                        shown_release_id: None,
                        title: Some("Night".to_owned()),
                        artist_credit: None,
                        year: None,
                        track_count: 10,
                        duration_ms: 2_400_000,
                        version_count: 1,
                        image_id: None,
                        quality: None,
                    },
                    plays: 12,
                    peak_year: None,
                })
                .collect(),
            sentence: Vec::new(),
            library_revision: 1,
        };
        let span = Some(YearSpan {
            from_year: 2008,
            to_year: 2026,
        });
        let dated = vec![YearPlays {
            year: 2020,
            plays: 12,
        }];
        assert!(!has_history(None));
        assert!(!has_history(Some(&of(Vec::new(), None, 0))));
        assert!(!has_history(Some(&of(Vec::new(), span, 0))));
        assert!(has_history(Some(&of(Vec::new(), None, 2))));
        assert!(has_history(Some(&of(Vec::new(), span, 2))));
        assert!(has_history(Some(&of(dated, span, 0))));
    }
}

#[cfg(test)]
mod credit_tests {
    use ritornel_client::Error;
    use ritornel_contract::{
        CreditEntry, CreditProvider, CreditState, ErrorCode, IdentificationOutcome, MatchedRelease,
        RpcError, TrackId, TrackRow, TrackSpan,
    };
    use serde_json::json;

    use super::credits::*;

    /// Tracks by their places from 0, and a role with the ones it is on.
    type On<'a> = &'a [(u32, u32)];
    type OnTracks<'a> = (&'a str, On<'a>);

    fn spans(of: On<'_>) -> Vec<TrackSpan> {
        let span = |&(first, last): &(u32, u32)| TrackSpan { first, last };
        of.iter().map(span).collect()
    }

    fn entry(roles: &[OnTracks<'_>], more: u32) -> CreditEntry {
        let role = |(text, on): &OnTracks<'_>| ritornel_contract::CreditRole {
            text: (*text).to_owned(),
            tracks: spans(on),
            implied: false,
        };
        CreditEntry {
            name: "Ada Quill".to_owned(),
            tracks: Vec::new(),
            roles: roles.iter().map(role).collect(),
            more_roles: more,
            image_id: None,
            portrait_source: None,
            same_name: false,
            band_member: false,
        }
    }

    /// What the list has for an album of these discs and numbers.
    fn listed(songs: &[(Option<i64>, Option<i64>)]) -> Printed {
        let bytes = |n: usize| ritornel_contract::Id::from_bytes([n as u8; 16]);
        let row = |(n, (disc, track)): (usize, &(Option<i64>, Option<i64>))| {
            json!({
                "trackId": TrackId::from(bytes(n)), "disc": disc, "track": track,
                "recordingId": ritornel_contract::RecordingId::from(bytes(n)),
                "releaseId": ritornel_contract::ReleaseId::from(bytes(1)),
                "playCount": 0, "copies": [], "loved": false,
            })
        };
        let rows: Vec<serde_json::Value> = songs.iter().enumerate().map(row).collect();
        let rows: Vec<TrackRow> = serde_json::from_value(rows.into()).unwrap_or_default();
        assert_eq!(rows.len(), songs.len());
        let ids: Vec<TrackId> = rows.iter().map(|row| row.track_id).collect();
        let printed = Printed::of(&ids, &rows);
        // An answer about more tracks, or about others, is not of this list.
        let other = TrackId::from(bytes(99));
        assert!(Printed::of(&[&ids[..], &[other]].concat(), &rows).is_none());
        assert!(Printed::of(ids.get(1..).unwrap_or_default(), &rows).is_none());
        printed.unwrap_or_else(|| unreachable!("the list of these tracks"))
    }

    /// An album of this many tracks on one disc.
    fn one_disc(tracks: i64) -> Printed {
        let songs: Vec<_> = (1..=tracks).map(|n| (Some(1), Some(n))).collect();
        listed(&songs)
    }

    #[test]
    fn breakdown_names_tracks_only_on_request() {
        let said = |on: On<'_>| {
            let mut credit = entry(&[("Cello", on)], 0);
            credit.tracks = spans(on);
            breakdown(&credit, &one_disc(12))
        };
        assert!(said(&[(0, 11)]).is_empty());
        assert!(said(&[]).is_empty());
        assert_eq!(said(&[(2, 2)]), ["Cello · track 3"]);
        assert_eq!(said(&[(0, 1)]), ["Cello · tracks 1–2"]);
        assert_eq!(
            said(&[(0, 2), (4, 4), (10, 11)]),
            ["Cello · tracks 1–3, 5, 11–12"]
        );
        assert_eq!(said(&[(0, 10)]), ["Cello · tracks 1–11"]);
    }

    #[test]
    fn breakdown_says_that_only_a_role_has_no_known_tracks() {
        let mut of = entry(&[("Vocals", &[(0, 11)]), ("Cello", &[])], 0);
        of.tracks = spans(&[(0, 11)]);
        let said = breakdown(&of, &one_disc(12));
        assert_eq!(said, ["Vocals · All tracks", "Cello · Tracks not known"]);
        assert_eq!(coverage(&of, &one_disc(12)), None);
    }

    #[test]
    fn role_goes_by_the_numbers_of_the_track_list() {
        let on = |on: On<'_>, printed: &Printed| assignment(printed, &spans(on));
        let disc = |disc, tracks| (1..=tracks).map(move |n| (Some(disc), Some(n)));
        let two: Vec<_> = disc(1, 3).chain(disc(2, 5)).collect();
        let two = listed(&two);
        assert_eq!(on(&[(3, 6)], &two), "disc 2, tracks 1–4");
        assert_eq!(on(&[(1, 1)], &two), "disc 1, track 2");
        assert_eq!(on(&[(2, 4)], &two), "disc 1, track 3; disc 2, tracks 1–2");
        assert_eq!(on(&[(0, 7)], &two), "All tracks");
        // A folder that lacks the third song, on a disc that is only the second.
        let gap = listed(&[
            (Some(2), Some(1)),
            (Some(2), Some(2)),
            (Some(2), Some(4)),
            (Some(2), Some(5)),
        ]);
        assert_eq!(on(&[(1, 2)], &gap), "tracks 2, 4");
        // The list has a dot for a song without a number.
        let bare = listed(&[(None, Some(1)), (None, None), (None, Some(3))]);
        assert_eq!(on(&[(0, 0)], &bare), "track 1");
        assert_eq!(on(&[(0, 1)], &bare), "2 of 3 tracks");
    }

    #[test]
    fn roles_follow_one_another_as_they_came() {
        let two = [("Viola", &[(0, 3)][..]), ("Alto", &[(1, 1)][..])];

        assert_eq!(roles(&entry(&two, 0)), "Viola · Alto");
        assert_eq!(roles(&entry(&two, 7)), "Viola · Alto · +7");
        assert_eq!(roles(&entry(&[], 0)), "");
    }

    /// The server's own word for somebody is shown as any other.
    #[test]
    fn implied_role_is_worded_as_any_other() {
        let mut of = entry(&[("Performer", &[(0, 0)])], 0);
        of.roles.iter_mut().for_each(|role| role.implied = true);
        assert_eq!(roles(&of), "Performer");
    }

    #[test]
    fn coverage_counts_the_entry_once_across_roles() {
        let said = |on: On<'_>, roles: &[OnTracks<'_>]| {
            let mut entry = entry(roles, 0);
            entry.tracks = spans(on);
            coverage(&entry, &one_disc(12))
        };
        let count = |text: &str| Some(text.to_owned());
        let (some, all): (On<'_>, On<'_>) = (&[(2, 9)], &[(0, 11)]);
        assert_eq!(said(all, &[("Cello", all)]), None);
        // Tracks that nobody knows are not the whole album.
        assert_eq!(said(&[], &[("Cello", &[])]), count("Tracks not known"));
        assert_eq!(said(&[], &[]), count("Tracks not known"));
        assert_eq!(said(some, &[("Cello", some)]), count("8 of 12 tracks"));
        assert_eq!(
            said(some, &[("Cello", some), ("Viola", some)]),
            count("8 of 12 tracks")
        );
        assert_eq!(
            said(some, &[("Vocals", some), ("Piano", &[(2, 4), (8, 8)])]),
            count("8 of 12 tracks")
        );
        assert_eq!(
            said(&[(0, 1)], &[("Piano", &[(0, 0)]), ("Vocals", &[(0, 1)])]),
            count("2 of 12 tracks")
        );
        // No one role does.
        let apart: &[OnTracks<'_>] = &[("Cello", &[(0, 0)]), ("Oboe", &[(5, 5)])];
        assert_eq!(said(&[(0, 0), (5, 5)], apart), count("2 of 12 tracks"));
        // On the whole album, whatever one role was on.
        assert_eq!(said(all, &[("Bass", all), ("Cello", &[(0, 0)])]), None);
        // Nobody says for what on some of them.
        assert_eq!(said(some, &[("Cello", &[(2, 2)])]), count("8 of 12 tracks"));
        assert_eq!(said(some, &[]), count("8 of 12 tracks"));
    }

    #[test]
    fn coverage_stands_in_for_tracks_without_numbers() {
        let mut one = entry(&[("Cello", &[(1, 1)])], 0);
        one.tracks = spans(&[(1, 1)]);
        let bare = listed(&[(None, Some(1)), (None, None), (None, Some(3))]);
        assert_eq!(coverage(&one, &bare).as_deref(), Some("1 of 3 tracks"));
    }

    #[test]
    fn counts_agree_with_their_nouns() {
        assert_eq!(show_all(9), "Show all 9");
        assert_eq!(show_later(1), "Show 1 more credit");
        assert_eq!(show_later(1200), "Show 1,200 more credits");
        assert_eq!(left_out(0), None);
        assert_eq!(left_out(1).as_deref(), Some("1 more credit not shown"));
        assert_eq!(left_out(40).as_deref(), Some("40 more credits not shown"));
    }

    fn provider(name: &str, state: CreditState) -> CreditProvider {
        CreditProvider {
            key: name.to_lowercase(),
            name: name.to_owned(),
            state,
            pages: Vec::new(),
        }
    }

    #[test]
    fn only_some_states_have_a_line() {
        let said = |state| states(&[provider("Discogs", state)]);
        let line = |text: &str| Some(text.to_owned());
        assert_eq!(said(CreditState::Waiting), line("Looking up credits…"));
        assert_eq!(
            said(CreditState::Failed),
            line("Couldn’t get credits from Discogs. Trying again within an hour.")
        );
        assert_eq!(
            said(CreditState::TokenRefused),
            line("Discogs rejected the access token. Update it on the server and restart.")
        );
        assert_eq!(
            said(CreditState::Unreadable),
            line("Couldn’t read the credits from Discogs.")
        );
        for silent in [
            CreditState::Fetched,
            CreditState::Blocked,
            CreditState::LookupsOff,
            CreditState::NoToken,
            CreditState::Absent,
            CreditState::parse("resting"),
        ] {
            assert_eq!(said(silent.clone()), None, "{silent:?}");
        }
        assert_eq!(states(&[]), None);
    }

    #[test]
    fn two_services_that_wait_are_said_once() {
        let of =
            |first, second| states(&[provider("MusicBrainz", first), provider("Discogs", second)]);
        let waiting = of(CreditState::Waiting, CreditState::Waiting);
        assert_eq!(waiting.as_deref(), Some("Looking up credits…"));
        let mixed = of(CreditState::Unreadable, CreditState::Waiting);
        assert_eq!(
            mixed.as_deref(),
            Some("Couldn’t read the credits from MusicBrainz. Looking up credits…")
        );
    }

    #[test]
    fn match_says_how_it_was_made_only_while_in_force() {
        assert_eq!(
            how(&IdentificationOutcome::Attached),
            Some("Matched automatically")
        );
        assert_eq!(how(&IdentificationOutcome::Chosen), Some("Matched by hand"));
        for other in [
            IdentificationOutcome::Suggested,
            IdentificationOutcome::Tie,
            IdentificationOutcome::Nothing,
            IdentificationOutcome::Pending,
            IdentificationOutcome::parse("guessed"),
        ] {
            assert_eq!(how(&other), None, "{other:?}");
        }
    }

    #[test]
    fn match_leaves_out_what_the_service_did_not_say() {
        let of = |more: serde_json::Value| {
            let mut release = json!({
                "title": "Tin Weather", "artist": "Moss Arcade", "formats": [], "trackCount": 4,
            });
            if let (Some(all), Some(more)) = (release.as_object_mut(), more.as_object()) {
                all.extend(more.clone());
            }
            let release: Option<MatchedRelease> = serde_json::from_value(release).ok();
            release.as_ref().map(facts)
        };
        let whole = json!({"year": 1987, "country": "JP", "formats": ["CD", "DVD"]});
        assert_eq!(
            of(whole).as_deref(),
            Some("Moss Arcade · 1987 · JP · CD, DVD")
        );
        assert_eq!(of(json!({})).as_deref(), Some("Moss Arcade"));
        assert_eq!(of(json!({"artist": ""})).as_deref(), Some(""));
    }

    #[test]
    fn refusal_is_said_in_the_words_of_the_server() {
        let refused = |code, words: &str| Error::Call(Box::new(RpcError::new(code, words)));
        let busy = refused(ErrorCode::Invalid, "that release has no files");
        assert_eq!(
            not_removed(&busy),
            "Couldn’t remove the match: that release has no files."
        );
        assert_eq!(
            not_undone(&busy),
            "Couldn’t undo: that release has no files."
        );
        let stale = refused(ErrorCode::PlanStale, "list it again");
        assert_eq!(
            not_removed(&stale),
            "The match changed. Check the album and try again."
        );
        let words = "identification.refuse requires library:write";
        assert_eq!(
            not_removed(&refused(ErrorCode::Forbidden, words)),
            "Couldn’t remove the match: you don’t have permission to change the library."
        );
    }

    /// Nothing of the call itself is for a person to read.
    #[test]
    fn call_that_got_no_answer_says_so_plainly() {
        let slow = Error::Timeout {
            method: "identification.refuse".to_owned(),
            timeout: std::time::Duration::from_secs(10),
        };
        for lost in [slow, Error::Transport("broken pipe".to_owned())] {
            assert_eq!(not_removed(&lost), "The hub doesn’t answer.");
            assert_eq!(not_undone(&lost), "The hub doesn’t answer.");
        }
    }

    #[test]
    fn button_that_others_are_labelled_as_is_told_apart_by_its_heading() {
        assert_eq!(of_heading(&show_all(9), "Writing"), "Show all 9: Writing");
        assert_eq!(of_heading(SHOW_LESS, "Artwork"), "Show less: Artwork");
    }

    /// Discogs's terms ask for exactly these.
    #[test]
    fn discogs_is_named_as_its_terms_ask() {
        assert_eq!(FROM_DISCOGS, "Data provided by Discogs.");
        assert_eq!(
            ABOUT_DISCOGS,
            "This application uses Discogs’ API but is not affiliated with, sponsored or \
             endorsed by Discogs. ‘Discogs’ is a trademark of Zink Media, LLC."
        );
    }
}
