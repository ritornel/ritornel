//! What the pages say and how they take their room: counts, lengths, the
//! line of facts beside the actions, the picture of your years, an album's
//! credits, and the columns on artist and album pages. Their tests come with
//! them.

use ritornel_contract::{
    AlbumPage, DominantColor, HistoryOf, RecordType, Shelf, YearPlays, YearSpan,
};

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
    use ritornel_client::Error;
    use ritornel_contract::{
        CreditEntry, CreditHeading, CreditProvider, CreditState, ErrorCode, IdentificationOutcome,
        MatchedRelease, TrackSpan,
    };

    use super::plural;

    pub(crate) const TITLE: &str = "Credits";
    pub(crate) const SHOW_LESS: &str = "Show less";
    pub(crate) const NOT_THIS: &str = "Not this album";
    pub(crate) const REMOVED: &str = "Match removed";
    pub(crate) const UNDO: &str = "Undo";
    pub(crate) const SOURCES: &str = "Sources:";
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
            CreditHeading::Unrecognized(_) => return None,
        })
    }

    pub(crate) fn show_all(count: usize) -> String {
        format!("Show all {}", super::thousands(count as u64))
    }

    pub(crate) fn show_later(count: usize) -> String {
        format!("Show {}", plural(count as u64, "more credit"))
    }

    /// The entries that the server left out.
    pub(crate) fn left_out(count: u32) -> Option<String> {
        (count > 0).then(|| format!("and {} more", super::thousands(count.into())))
    }

    /// How many tracks some spans hold, each counted once. They come in order.
    fn held(spans: &[TrackSpan]) -> u64 {
        let mut next = 0;
        let mut count = 0;
        for span in spans {
            let end = u64::from(span.last) + 1;
            count += end.saturating_sub(next.max(span.first.into()));
            next = next.max(end);
        }
        count
    }

    /// Whether they are some of an album's tracks: not all of them, and not
    /// none, which is that nobody knows which.
    fn some_of(spans: &[TrackSpan], total: usize) -> bool {
        !spans.is_empty() && held(spans) < total as u64
    }

    /// "3 of 12 tracks", for somebody who is not on all of them.
    pub(crate) fn coverage(spans: &[TrackSpan], total: usize) -> Option<String> {
        some_of(spans, total)
            .then(|| format!("{} of {}", held(spans), plural(total as u64, "track")))
    }

    /// "track 3" or "tracks 1–2, 4", by their places on the album from 1.
    fn places(spans: &[TrackSpan]) -> String {
        let number = |place: u32| u64::from(place) + 1;
        let each: Vec<String> = spans
            .iter()
            .map(|span| match (number(span.first), number(span.last)) {
                (first, last) if first == last => first.to_string(),
                (first, last) => format!("{first}–{last}"),
            })
            .collect();
        let noun = if held(spans) == 1 { "track" } else { "tracks" };
        format!("{noun} {}", each.join(", "))
    }

    /// What somebody did, each role with its tracks where those are not all of
    /// the album's, and how many more roles there are.
    pub(crate) fn roles(entry: &CreditEntry, total: usize) -> String {
        let mut said: Vec<String> = entry
            .roles
            .iter()
            .map(|role| {
                if some_of(&role.tracks, total) {
                    format!("{} ({})", role.text, places(&role.tracks))
                } else {
                    role.text.clone()
                }
            })
            .collect();
        if entry.more_roles > 0 {
            said.push(format!("+{}", entry.more_roles));
        }
        said.join(" · ")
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
            CreditState::Waiting => Some("Looking up credits…".to_owned()),
            CreditState::Failed => Some(format!("Couldn't reach {name}. It will be tried again.")),
            CreditState::TokenRefused => Some(format!("{name} refused the token.")),
            CreditState::Unreadable => Some(format!("Couldn't read what {name} sent.")),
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

    pub(crate) fn not_removed(error: &Error) -> String {
        format!("Couldn't remove the match: {}", reason(error))
    }

    pub(crate) fn not_undone(error: &Error) -> String {
        format!("Couldn't undo: {}", reason(error))
    }

    /// Why the server did not do it, in its own words, but for the one refusal
    /// that is worded for a list.
    fn reason(error: &Error) -> String {
        match error {
            Error::Call(refused) if refused.kind() == ErrorCode::PlanStale => {
                "the album has changed. Try again.".to_owned()
            }
            Error::Call(refused) => format!("{}.", refused.message.trim_end_matches('.')),
            other => format!("{other}."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::artist::*;
    use super::*;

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
    fn names_the_primary_release_types() {
        assert_eq!(release_type(RecordType::Album), "Album");
        assert_eq!(release_type(RecordType::Ep), "EP");
        assert_eq!(release_type(RecordType::Single), "Single");
        assert_eq!(release_type(RecordType::Other), "Other");
        assert_eq!(release_type(RecordType::Broadcast), "Broadcast");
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
        CreditEntry, CreditHeading, CreditProvider, CreditState, ErrorCode, IdentificationOutcome,
        MatchedRelease, RpcError, TrackSpan,
    };
    use serde_json::json;

    use super::credits::*;

    fn spans(of: &[(u32, u32)]) -> Vec<TrackSpan> {
        let span = |&(first, last): &(u32, u32)| TrackSpan { first, last };
        of.iter().map(span).collect()
    }

    fn entry(roles: &[(&str, &[(u32, u32)])], more: u32) -> CreditEntry {
        let role = |(text, on): &(&str, &[(u32, u32)])| ritornel_contract::CreditRole {
            text: (*text).to_owned(),
            tracks: spans(on),
            implied: false,
        };
        CreditEntry {
            name: "Ada Quill".to_owned(),
            tracks: Vec::new(),
            roles: roles.iter().map(role).collect(),
            more_roles: more,
        }
    }

    #[test]
    fn role_says_its_tracks_unless_it_is_on_all_or_nobody_knows() {
        let said = |on: &[(u32, u32)]| roles(&entry(&[("Cello", on)], 0), 12);
        assert_eq!(said(&[(0, 11)]), "Cello");
        assert_eq!(said(&[(0, 5), (6, 11)]), "Cello");
        assert_eq!(said(&[]), "Cello");
        assert_eq!(said(&[(2, 2)]), "Cello (track 3)");
        assert_eq!(said(&[(0, 1)]), "Cello (tracks 1–2)");
        assert_eq!(
            said(&[(0, 2), (4, 4), (10, 11)]),
            "Cello (tracks 1–3, 5, 11–12)"
        );
        assert_eq!(said(&[(0, 10)]), "Cello (tracks 1–11)");
    }

    #[test]
    fn roles_follow_one_another_as_they_came() {
        let two = [("Viola", &[(0, 3)][..]), ("Alto", &[(1, 1)][..])];
        assert_eq!(roles(&entry(&two, 0), 4), "Viola · Alto (track 2)");
        assert_eq!(roles(&entry(&two, 7), 4), "Viola · Alto (track 2) · +7");
        assert_eq!(roles(&entry(&[], 0), 4), "");
    }

    /// The server's own word for somebody is shown as any other.
    #[test]
    fn implied_role_is_worded_as_any_other() {
        let mut of = entry(&[("Performer", &[(0, 0)])], 0);
        of.roles.iter_mut().for_each(|role| role.implied = true);
        assert_eq!(roles(&of, 2), "Performer (track 1)");
    }

    #[test]
    fn coverage_counts_each_track_once() {
        let said = |on: &[(u32, u32)], total| coverage(&spans(on), total);
        assert_eq!(said(&[(0, 0)], 12).as_deref(), Some("1 of 12 tracks"));
        assert_eq!(
            said(&[(0, 2), (5, 5)], 12).as_deref(),
            Some("4 of 12 tracks")
        );
        assert_eq!(
            said(&[(0, 4), (2, 5)], 12).as_deref(),
            Some("6 of 12 tracks")
        );
        assert_eq!(said(&[(0, 11)], 12), None);
        assert_eq!(said(&[(0, 7), (4, 11)], 12), None);
        assert_eq!(said(&[(0, 0)], 1), None);
        // Nobody knows which, which is not the whole album.
        assert_eq!(said(&[], 12), None);
    }

    #[test]
    fn headings_have_their_words_and_an_unknown_one_has_none() {
        let words: Vec<_> = CreditHeading::ALL.iter().filter_map(heading).collect();
        let expected = [
            "Performers",
            "Writing",
            "Production and sound",
            "Assistants",
            "Artwork",
            "Business",
        ];
        assert_eq!(words, expected);
        assert_eq!(heading(&CreditHeading::parse("liner_notes")), None);
    }

    #[test]
    fn counts_agree_with_their_nouns() {
        assert_eq!(show_all(9), "Show all 9");
        assert_eq!(show_later(1), "Show 1 more credit");
        assert_eq!(show_later(1200), "Show 1,200 more credits");
        assert_eq!(left_out(0), None);
        assert_eq!(left_out(40).as_deref(), Some("and 40 more"));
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
            line("Couldn't reach Discogs. It will be tried again.")
        );
        assert_eq!(
            said(CreditState::TokenRefused),
            line("Discogs refused the token.")
        );
        assert_eq!(
            said(CreditState::Unreadable),
            line("Couldn't read what Discogs sent.")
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
            Some("Couldn't read what MusicBrainz sent. Looking up credits…")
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
            "Couldn't remove the match: that release has no files."
        );
        assert_eq!(
            not_undone(&busy),
            "Couldn't undo: that release has no files."
        );
        let stale = refused(ErrorCode::PlanStale, "list it again");
        assert_eq!(
            not_removed(&stale),
            "Couldn't remove the match: the album has changed. Try again."
        );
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
