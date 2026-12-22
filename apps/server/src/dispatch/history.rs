//! The history calls: recent listening, "on this day", and the rebuild.
//! See "Queries" and "Incremental updates and rebuilds" in
//! docs/internals/history.md.
//!
//! Direct history queries serve history reads without opening a list view
//! (see "Large lists" in docs/internals/contract.md).

use ritornel_contract::methods::{HistoryRebuild, HistorySetTimeZones, Method};
use ritornel_contract::{
    ErrorCode, HeardAlbums, HeardArtists, HeardListParams, HeardSongs, HistoryAlbumParams,
    HistoryArtistParams, HistoryNeighborsParams, HistoryOf, HistoryPlay, HistoryPlays,
    HistoryPlaysParams, HistoryRebuildParams, HistoryRebuilt, HistoryRecentParams,
    HistorySearchParams, HistorySearchResults, HistorySession, HistorySessionPage,
    HistorySessionParams, HistorySessionPlay, HistorySessions, HistorySessionsParams, HistorySpan,
    HistorySpanParams, HistoryStream, NeighborSongs, OnThisDay, OnThisDayParams, Play, PlayCursor,
    PlayOutcome, PlayedCapture, PlayedTrack, Receipt, RecentPlays, RecordingHistory,
    RecordingHistoryParams, RpcError, SetTimeZonesParams, TimeZonePeriod, TimeZonePeriods,
    TimeZonesSet, TrackDetail, TrackGetParams, TrackLove,
};
use ritornel_engine::{Id, LibraryStore, PlayRow, Today, ZonePeriodRow, unsigned};
use ritornel_playback::{SystemTimekeeper, Timekeeper, undelivered_listens};

use super::playback::{refused, signed};
use super::{Core, Stores, command_write};
use crate::session::Session;

/// The most plays one call returns.
const MAX_PLAYS: u32 = 500;

/// A local date as `YYYY-MM-DD`.
fn date(yyyymmdd: i64) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        yyyymmdd / 10_000,
        yyyymmdd / 100 % 100,
        yyyymmdd % 100
    )
}

/// A play as the contract carries it.
fn play(row: PlayRow) -> Play {
    Play {
        play_id: row.play_id.into(),
        played_at_ms: row.at_ms,
        local_date: row.local_date.map(date),
        local_hour: row.local_hour.and_then(|hour| u32::try_from(hour).ok()),
        zone_name: row.zone_name,
        utc_offset_minutes: row
            .offset_minutes
            .and_then(|minutes| i32::try_from(minutes).ok()),
        clock_basis: row.clock_basis,
        track: PlayedTrack {
            track_id: row.appearance.map(Into::into),
            recording_id: row.recording.map(Into::into),
            title: row.title,
            artist: row.artist,
            album: row.album,
            song_subject: row.song_subject,
            artist_subject: row.artist_subject,
            album_subject: row.album_subject,
            image_id: row.image_id,
            dominant_color: row.dominant_color,
        },
        played_ms: row.played_ms.map(unsigned),
        duration_ms: row.track_duration_ms.map(unsigned),
        outcome: match row.outcome.as_str() {
            "listened" => PlayOutcome::Listened,
            "skipped" => PlayOutcome::Skipped,
            "partial" => PlayOutcome::Partial,
            _ => PlayOutcome::Unknown,
        },
        counts: row.counts,
        excluded: row.excluded,
        captures: row
            .listens
            .into_iter()
            .map(|listen| PlayedCapture {
                observation_id: listen.listen_id.into(),
                started_at_ms: listen.started_at_ms,
                ended_at_ms: listen.ended_at_ms,
                start_reason: listen.start_reason,
                end_reason: listen.end_reason,
                start_position_ms: unsigned(listen.start_position_ms),
                end_position_ms: unsigned(listen.end_position_ms),
                played_ms: unsigned(listen.played_ms),
                continues_observation_id: listen.continues.map(Into::into),
                zone_name: listen.zone_name,
            })
            .collect(),
    }
}

/// Reads `YYYY-MM-DD` as YYYYMMDD.
fn full_date(text: &str) -> Option<i64> {
    let mut parts = text.splitn(3, '-');
    let (year, month, day): (i64, i64, i64) = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    ((1..=9999).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day))
        .then_some(year * 10_000 + month * 100 + day)
}

/// The day an instant falls on in a zone, as `YYYY-MM-DD`.
fn day_of(at_ms: i64, zone: &str) -> Option<String> {
    ritornel_engine::local_time(at_ms, zone).map(|local| date(local.date))
}

/// The days of each month in a leap year: every day some year has.
const DAYS_IN: [i64; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

/// Reads `MM-DD` as MMDD, if some year has that day.
fn month_day(day: &str) -> Option<i64> {
    let (month, day) = day.split_once('-')?;
    let (month, day): (i64, i64) = (month.parse().ok()?, day.parse().ok()?);
    let days = DAYS_IN.get(usize::try_from(month.checked_sub(1)?).ok()?)?;
    (1..=*days).contains(&day).then_some(month * 100 + day)
}

impl Core {
    /// The listener history is read for: the library's first, which is the
    /// one the player plays for.
    fn listener(library: &LibraryStore) -> Result<Id, RpcError> {
        library
            .history()
            .default_listener()
            .map_err(refused)?
            .ok_or_else(|| RpcError::new(ErrorCode::Internal, "the library has no listener"))
    }

    pub(super) fn history_recent(
        &self,
        stores: &Stores,
        params: &HistoryRecentParams,
    ) -> Result<RecentPlays, RpcError> {
        let limit = params.limit.unwrap_or(20).clamp(1, MAX_PLAYS);
        let after = params.before.map(|cursor| ritornel_engine::PlayCursor {
            at_ms: cursor.played_at_ms,
            play_id: cursor.play_id.into(),
        });
        // Counted before the plays are read: a delivery commits to the
        // library before it leaves the outbox, so a closed listen not counted
        // here is in the plays. Counted after, one could be in neither.
        let undelivered = unsigned(undelivered_listens(stores.server()).map_err(refused)?);
        let plays = self.library(stores, |library| {
            library
                .history()
                .recent_plays(Self::listener(library)?, limit, after)
                .map_err(refused)
        })?;
        let full = plays.len() == usize::try_from(limit).unwrap_or(usize::MAX);
        let next = plays.last().filter(|_| full).map(|last| {
            let cursor = last.cursor();
            PlayCursor {
                played_at_ms: cursor.at_ms,
                play_id: cursor.play_id.into(),
            }
        });
        Ok(RecentPlays {
            plays: plays.into_iter().map(play).collect(),
            next,
            undelivered,
        })
    }

    pub(super) fn history_on_this_day(
        &self,
        stores: &Stores,
        params: &OnThisDayParams,
    ) -> Result<OnThisDay, RpcError> {
        let wanted = match &params.day {
            Some(day) => month_day(day).ok_or_else(|| {
                RpcError::new(
                    ErrorCode::Invalid,
                    "a day is written MM-DD, and is a day some year has",
                )
                .with_detail("field", "day")
            })?,
            // Today, where this server is.
            None => {
                let zone = SystemTimekeeper.zone().unwrap_or_else(|| "UTC".to_owned());
                ritornel_engine::local_time(self.clock.now_ms(), &zone)
                    .map_or(101, |local| local.month_day)
            }
        };
        let now_ms = self.clock.now_ms();
        let plays = self.library(stores, |library| {
            library
                .history()
                .plays_on_this_day(Self::listener(library)?, wanted, now_ms)
                .map_err(refused)
        })?;
        Ok(OnThisDay {
            day: format!("{:02}-{:02}", wanted / 100, wanted % 100),
            plays: plays.into_iter().map(play).collect(),
        })
    }

    /// Now, and the date it is where this server is: what a page's
    /// sentence and Lean back's facts are said against, and where History
    /// ends.
    fn today(&self) -> Today {
        let now_ms = self.clock.now_ms();
        let zone = SystemTimekeeper.zone().unwrap_or_else(|| "UTC".to_owned());
        let date =
            ritornel_engine::local_time(now_ms, &zone).map_or(19_700_101, |local| local.date);
        Today {
            now_ms,
            year: i32::try_from(date / 10_000).unwrap_or(1970),
            month: u32::try_from(date / 100 % 100).unwrap_or(1),
            date,
        }
    }

    pub(super) fn history_stream(&self, stores: &Stores) -> Result<HistoryStream, RpcError> {
        let today = self.today();
        let started = std::time::Instant::now();
        let stream = self.library(stores, |library| {
            library
                .history()
                .history_stream(Self::listener(library)?, today)
                .map_err(refused)
        })?;
        tracing::debug!(
            ms = started.elapsed().as_secs_f64() * 1000.0,
            months = stream.months,
            "read the history stream"
        );
        Ok(stream)
    }

    pub(super) fn history_artist(
        &self,
        stores: &Stores,
        params: &HistoryArtistParams,
    ) -> Result<HistoryOf, RpcError> {
        let today = self.today();
        self.library(stores, |library| {
            let listener = Self::listener(library)?;
            let found = match (params.artist_id, &params.key) {
                (Some(artist), None) => library.artist_history(listener, artist.into(), today),
                (None, Some(key)) => library.heard_artist_history(listener, key.clone(), today),
                _ => {
                    return Err(RpcError::new(
                        ErrorCode::Invalid,
                        "name the artist by its ID or by its key, and not both",
                    ));
                }
            };
            found
                .map_err(refused)?
                .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no such artist was heard"))
        })
    }

    pub(super) fn history_album(
        &self,
        stores: &Stores,
        params: &HistoryAlbumParams,
    ) -> Result<HistoryOf, RpcError> {
        let today = self.today();
        self.library(stores, |library| {
            let listener = Self::listener(library)?;
            let found = match (params.album, &params.artist_key, &params.key) {
                (Some(album), None, None) => {
                    library.history().album_history(listener, album, today)
                }
                (None, Some(artist), Some(key)) => library.history().heard_album_history(
                    listener,
                    artist.clone(),
                    key.clone(),
                    today,
                ),
                _ => {
                    return Err(RpcError::new(
                        ErrorCode::Invalid,
                        "name the album by its ref, or by its artist's key and its own",
                    ));
                }
            };
            found
                .map_err(refused)?
                .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no such album was heard"))
        })
    }

    pub(super) fn history_artists(
        &self,
        stores: &Stores,
        params: &HeardListParams,
    ) -> Result<HeardArtists, RpcError> {
        ritornel_engine::validate_history_artists(params).map_err(refused)?;
        let today = self.today();
        self.library(stores, |library| {
            library
                .history()
                .heard_artists(Self::listener(library)?, params.clone(), today)
                .map_err(refused)
        })
    }

    pub(super) fn history_albums(
        &self,
        stores: &Stores,
        params: &HeardListParams,
    ) -> Result<HeardAlbums, RpcError> {
        ritornel_engine::validate_history_albums(params).map_err(refused)?;
        let today = self.today();
        self.library(stores, |library| {
            library
                .history()
                .heard_albums(Self::listener(library)?, params.clone(), today)
                .map_err(refused)
        })
    }

    pub(super) fn history_songs(
        &self,
        stores: &Stores,
        params: &HeardListParams,
    ) -> Result<HeardSongs, RpcError> {
        ritornel_engine::validate_history_songs(params).map_err(refused)?;
        let today = self.today();
        self.library(stores, |library| {
            library
                .history()
                .heard_songs(Self::listener(library)?, params.clone(), today)
                .map_err(refused)
        })
    }

    pub(super) fn history_neighbors(
        &self,
        stores: &Stores,
        params: &HistoryNeighborsParams,
    ) -> Result<NeighborSongs, RpcError> {
        ritornel_engine::validate_history_neighbors(params).map_err(refused)?;
        let today = self.today();
        self.library(stores, |library| {
            library
                .history()
                .history_neighbors(Self::listener(library)?, params.clone(), today)
                .map_err(refused)
        })
    }

    pub(super) fn history_search(
        &self,
        stores: &Stores,
        params: &HistorySearchParams,
    ) -> Result<HistorySearchResults, RpcError> {
        ritornel_engine::validate_history_search(params).map_err(refused)?;
        let today = self.today();
        self.library(stores, |library| {
            library
                .history()
                .history_search(Self::listener(library)?, params.clone(), today)
                .map_err(refused)
        })
    }

    pub(super) fn history_span(
        &self,
        stores: &Stores,
        params: &HistorySpanParams,
    ) -> Result<HistorySpan, RpcError> {
        ritornel_engine::validate_history_span(params).map_err(refused)?;
        let today = self.today();
        self.library(stores, |library| {
            library
                .history()
                .history_span(Self::listener(library)?, params.clone(), today)
                .map_err(refused)
        })
    }

    pub(super) fn history_plays(
        &self,
        stores: &Stores,
        params: &HistoryPlaysParams,
    ) -> Result<HistoryPlays, RpcError> {
        ritornel_engine::validate_history_plays(params).map_err(refused)?;
        let today = self.today();
        let page = self.library(stores, |library| {
            library
                .history()
                .history_plays(Self::listener(library)?, params.clone(), today)
                .map_err(refused)
        })?;
        Ok(HistoryPlays {
            plays: page
                .plays
                .into_iter()
                .map(|entry| HistoryPlay {
                    play: play(entry.play),
                    session_start: entry.session_start,
                    session_start_play_id: entry.session_start_play_id.map(Into::into),
                    first_song_play: entry.first_song_play,
                    first_artist_play: entry.first_artist_play,
                })
                .collect(),
            older: page.older.map(|c| PlayCursor {
                played_at_ms: c.at_ms,
                play_id: c.play_id.into(),
            }),
            newer: page.newer.map(|c| PlayCursor {
                played_at_ms: c.at_ms,
                play_id: c.play_id.into(),
            }),
            library_revision: page.library_revision,
        })
    }

    pub(super) fn history_sessions(
        &self,
        stores: &Stores,
        params: &HistorySessionsParams,
    ) -> Result<HistorySessions, RpcError> {
        ritornel_engine::validate_history_sessions(params).map_err(refused)?;
        let today = self.today();
        let page = self.library(stores, |library| {
            library
                .history()
                .history_sessions(Self::listener(library)?, params.clone(), today)
                .map_err(refused)
        })?;
        Ok(HistorySessions {
            sessions: page
                .sessions
                .into_iter()
                .map(|s| HistorySession {
                    session_start_play_id: s.session_start_play_id.map(Into::into),
                    play_count: s.play_count,
                    matched_count: s.matched_count,
                    started_at_ms: s.started_at_ms,
                    started_date: s.started_date,
                    started_utc_offset_minutes: s.started_utc_offset_minutes,
                    ended_at_ms: s.ended_at_ms,
                    omitted_before: s.omitted_before,
                    omitted_after: s.omitted_after,
                    plays: s
                        .plays
                        .into_iter()
                        .map(|entry| HistorySessionPlay {
                            play: HistoryPlay {
                                play: play(entry.play.play),
                                session_start: entry.play.session_start,
                                session_start_play_id: entry
                                    .play
                                    .session_start_play_id
                                    .map(Into::into),
                                first_song_play: entry.play.first_song_play,
                                first_artist_play: entry.play.first_artist_play,
                            },
                            position: entry.position,
                            omitted_before: entry.omitted_before,
                            matched: entry.matched,
                        })
                        .collect(),
                })
                .collect(),
            older: page.older.map(|c| PlayCursor {
                played_at_ms: c.at_ms,
                play_id: c.play_id.into(),
            }),
            newer: page.newer.map(|c| PlayCursor {
                played_at_ms: c.at_ms,
                play_id: c.play_id.into(),
            }),
            library_revision: page.library_revision,
        })
    }

    pub(super) fn history_session(
        &self,
        stores: &Stores,
        params: &HistorySessionParams,
    ) -> Result<HistorySessionPage, RpcError> {
        ritornel_engine::validate_history_session(params).map_err(refused)?;
        let today = self.today();
        let page = self.library(stores, |library| {
            library
                .history()
                .history_session(Self::listener(library)?, params.clone(), today)
                .map_err(refused)
        })?;
        Ok(HistorySessionPage {
            session_start_play_id: page.session_start_play_id.map(Into::into),
            play_count: page.play_count,
            matched_count: page.matched_count,
            started_at_ms: page.started_at_ms,
            started_date: page.started_date,
            started_utc_offset_minutes: page.started_utc_offset_minutes,
            ended_at_ms: page.ended_at_ms,
            omitted_before: page.omitted_before,
            omitted_after: page.omitted_after,
            plays: page
                .plays
                .into_iter()
                .map(|entry| HistorySessionPlay {
                    play: HistoryPlay {
                        play: play(entry.play.play),
                        session_start: entry.play.session_start,
                        session_start_play_id: entry.play.session_start_play_id.map(Into::into),
                        first_song_play: entry.play.first_song_play,
                        first_artist_play: entry.play.first_artist_play,
                    },
                    position: entry.position,
                    omitted_before: entry.omitted_before,
                    matched: entry.matched,
                })
                .collect(),
            older_play_id: page.older_play_id.map(Into::into),
            newer_play_id: page.newer_play_id.map(Into::into),
            library_revision: page.library_revision,
        })
    }

    pub(super) fn history_track(
        &self,
        stores: &Stores,
        params: &RecordingHistoryParams,
    ) -> Result<RecordingHistory, RpcError> {
        let today = self.today();
        self.library(stores, |library| {
            library
                .history()
                .track_history(Self::listener(library)?, params.track_id.into(), today)
                .map_err(refused)?
                .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "the library has no such track"))
        })
    }

    pub(super) fn history_zones(&self, stores: &Stores) -> Result<TimeZonePeriods, RpcError> {
        let zones = self.library(stores, |library| {
            library
                .history()
                .zone_periods_of(Self::listener(library)?)
                .map_err(refused)
        })?;
        Ok(TimeZonePeriods {
            revision: unsigned(zones.revision),
            periods: zones
                .periods
                .into_iter()
                .map(|period| TimeZonePeriod {
                    from_date: period.from_ms.and_then(|at| day_of(at, &period.zone_name)),
                    until_date: period.to_ms.and_then(|at| day_of(at, &period.zone_name)),
                    zone_name: period.zone_name,
                })
                .collect(),
        })
    }

    pub(super) fn history_set_zones(
        &self,
        stores: &Stores,
        session: &Session,
        params: &SetTimeZonesParams,
    ) -> Result<TimeZonesSet, RpcError> {
        let invalid = |message: &str| {
            RpcError::new(ErrorCode::Invalid, message).with_detail("field", "periods")
        };
        let mut periods = Vec::with_capacity(params.periods.len());
        for period in &params.periods {
            if !ritornel_engine::known_zone(&period.zone_name) {
                return Err(invalid(
                    "a zone is an IANA name the zone database knows, such as Europe/London",
                ));
            }
            let bound = |day: &Option<String>| -> Result<Option<i64>, RpcError> {
                day.as_deref()
                    .map(|day| {
                        full_date(day)
                            .and_then(|day| {
                                ritornel_engine::start_of_day_ms(day, &period.zone_name)
                            })
                            .ok_or_else(|| invalid("a day is written YYYY-MM-DD"))
                    })
                    .transpose()
            };
            periods.push(ZonePeriodRow {
                zone_name: period.zone_name.clone(),
                from_ms: bound(&period.from_date)?,
                to_ms: bound(&period.until_date)?,
            });
        }
        let key = params.command_id;
        let request = command_write::<HistorySetTimeZones>(key, params, session)?;
        let expected = params.expected_revision.map(signed);
        let answer = self.library(stores, |library| {
            let listener = Self::listener(library)?;
            library
                .history()
                .set_zone_periods(request, listener, expected, periods, |changed| {
                    changed.to_string()
                })
                .map_err(refused)
        })?;
        Ok(TimeZonesSet {
            receipt: Receipt::done(key, None),
            changed: answer.parse().unwrap_or(0),
        })
    }

    pub(super) fn tracks_get(
        &self,
        stores: &Stores,
        params: &TrackGetParams,
    ) -> Result<TrackDetail, RpcError> {
        let found = self
            .library(stores, |library| {
                library
                    .history()
                    .track_detail(params.track_id.into())
                    .map_err(refused)
            })?
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "the library has no such track"))?;
        Ok(TrackDetail {
            track_id: found.appearance.into(),
            recording_id: found.recording.into(),
            title: found.title,
            artist: found.artist,
            album: found.album,
            plays: unsigned(found.plays),
            last_played_at_ms: found.last_played_ms,
            loves: found
                .loves
                .into_iter()
                .map(|love| TrackLove {
                    by: love.by,
                    loved_at_ms: love.at_ms,
                })
                .collect(),
        })
    }

    pub(super) fn history_rebuild(
        &self,
        stores: &Stores,
        session: &Session,
        params: &HistoryRebuildParams,
    ) -> Result<HistoryRebuilt, RpcError> {
        let key = params.command_id;
        let dry_run = params.dry_run;
        let request = command_write::<HistoryRebuild>(key, params, session)?;
        let answer = self.library(stores, |library| {
            library
                .history()
                .rebuild_history(request, dry_run, move |rebuilt| {
                    let answer = HistoryRebuilt {
                        receipt: Receipt::done(key, rebuilt.revision.map(unsigned)),
                        dry_run,
                        before: unsigned(rebuilt.before),
                        after: unsigned(rebuilt.after),
                        changed: unsigned(rebuilt.changed),
                    };
                    // These few fields always write.
                    serde_json::to_string(&answer).unwrap_or_default()
                })
                .map_err(refused)
        })?;
        serde_json::from_str(&answer).map_err(|error| {
            RpcError::new(
                ErrorCode::Internal,
                format!(
                    "the stored result of {} could not be read: {error}",
                    HistoryRebuild::NAME
                ),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_is_month_and_day_and_a_date_is_written_in_full() {
        assert_eq!(month_day("11-15"), Some(1115));
        assert_eq!(month_day("1-5"), Some(105));
        assert_eq!(month_day("02-29"), Some(229));
        assert_eq!(month_day("12-31"), Some(1231));
        for wrong in [
            "13-01", "00-10", "11-32", "02-30", "02-31", "04-31", "11-31", "1115", "11-", "nov-15",
        ] {
            assert_eq!(month_day(wrong), None, "{wrong}");
        }
        assert_eq!(date(20_261_115), "2026-11-15");
    }

    #[test]
    fn a_zone_boundary_on_a_day_its_zone_skipped_is_where_that_day_would_begin() {
        // Samoa skipped 30 December 2011, moving across the date line. A
        // period starting that day starts when the 29th ends, which is when
        // the 31st begins, and is read back as the 31st.
        let start = |date| ritornel_engine::start_of_day_ms(date, "Pacific/Apia").unwrap();
        let skipped = start(20_111_230);
        assert_eq!(skipped, start(20_111_231));
        assert_eq!(skipped - start(20_111_229), 86_400_000);
        assert_eq!(
            day_of(skipped, "Pacific/Apia").as_deref(),
            Some("2011-12-31")
        );
        // A day no year has is refused.
        assert_eq!(
            full_date("2026-02-31").and_then(|day| ritornel_engine::start_of_day_ms(day, "UTC")),
            None
        );
    }

    #[test]
    fn v20_history_dispatch_validates_request_before_library_or_listener_lookup() {
        use std::sync::Arc;

        use ritornel_contract::{
            HeardFilter, HistoryScope, NeighborDirection, SpanGranularity, SpanLayers,
        };
        use ritornel_engine::{OsEntropy, ServerStore, SystemClock};

        use crate::data_dir::DataDir;
        use crate::dispatch::{CoreServices, OpenedStores};

        let scratch = tempfile::tempdir().unwrap();
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let server =
            ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
                .unwrap();
        let (identity, issued) = server.ensure_identity("desk").unwrap();
        let (_, verifier) = crate::credential::ensure(&server, &dir.credential(), issued).unwrap();
        let core = Core::new(
            OpenedStores::new(server, None),
            &identity,
            &dir,
            verifier,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            CoreServices::default(),
        )
        .unwrap();

        core.with_stores(|stores| {
            // Invalid requests fail with Invalid before touching library/listener.
            assert_eq!(
                core.history_span(
                    stores,
                    &HistorySpanParams {
                        scope: None,
                        by: SpanGranularity::Month,
                        top: None,
                        layers: Some(SpanLayers::Albums),
                    },
                )
                .unwrap_err()
                .data
                .code,
                ErrorCode::Invalid
            );
            assert_eq!(
                core.history_songs(
                    stores,
                    &HeardListParams {
                        limit: Some(0),
                        ..HeardListParams::default()
                    },
                )
                .unwrap_err()
                .data
                .code,
                ErrorCode::Invalid
            );
            assert_eq!(
                core.history_artists(
                    stores,
                    &HeardListParams {
                        filter: Some(HeardFilter::New),
                        ..HeardListParams::default()
                    },
                )
                .unwrap_err()
                .data
                .code,
                ErrorCode::Invalid
            );
            assert_eq!(
                core.history_albums(
                    stores,
                    &HeardListParams {
                        filter: Some(HeardFilter::OnlyThen),
                        ..HeardListParams::default()
                    },
                )
                .unwrap_err()
                .data
                .code,
                ErrorCode::Invalid
            );
            assert_eq!(
                core.history_plays(
                    stores,
                    &HistoryPlaysParams {
                        limit: Some(0),
                        ..HistoryPlaysParams::default()
                    },
                )
                .unwrap_err()
                .data
                .code,
                ErrorCode::Invalid
            );
            assert_eq!(
                core.history_sessions(
                    stores,
                    &HistorySessionsParams {
                        limit: Some(0),
                        ..HistorySessionsParams::default()
                    },
                )
                .unwrap_err()
                .data
                .code,
                ErrorCode::Invalid
            );
            assert_eq!(
                core.history_session(stores, &HistorySessionParams::default())
                    .unwrap_err()
                    .data
                    .code,
                ErrorCode::Invalid
            );
            assert_eq!(
                core.history_neighbors(
                    stores,
                    &HistoryNeighborsParams {
                        scope: HistoryScope::default(),
                        direction: NeighborDirection::Next,
                        order: None,
                        limit: None,
                        offset: None,
                    },
                )
                .unwrap_err()
                .data
                .code,
                ErrorCode::Invalid
            );
            assert_eq!(
                core.history_search(
                    stores,
                    &HistorySearchParams {
                        query: "a".into(),
                        scope: None,
                        limit: Some(0),
                    },
                )
                .unwrap_err()
                .data
                .code,
                ErrorCode::Invalid
            );
            // A valid request proceeds past validation to `self.library`.
            assert_ne!(
                core.history_songs(stores, &HeardListParams::default())
                    .unwrap_err()
                    .data
                    .code,
                ErrorCode::Invalid
            );
        })
        .unwrap();
    }
}
