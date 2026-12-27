//! End-to-end tests for History reads (`history.span`, `history.songs`,
//! `history.plays`, extended `history.artists`/`history.albums`, `heard_artist`-
//! backed `history.stream`, unified counting, and `HistorySnapshotToken`
//! fail-closed behavior during rebuilds).

use ritornel_contract::{
    CAME_BACK_GAP_YEARS, DominantColor, GONE_QUIET_YEARS, HeardFilter, HeardListParams, HeardOrder,
    HistoryNeighborsParams, HistoryPlaysParams, HistoryScope, HistorySearchParams,
    HistorySessionParams, HistorySessionsParams, HistorySpanParams, HistorySubject,
    MAX_SERIES_LIMIT, NeighborDirection, NeighborOrder, ONLY_THEN_MIN_PLAYS, PeriodPlays,
    PlayCursor, PlayId, RecordingId, SpanGranularity, SpanLayers, SpanTopKind, SpanTopParams,
    TimeOfWeek, Weekday,
};
use ritornel_source::{Batch, Identifiers, ImportRecord, Span, TrackText};
use ritornel_store::{InvalidationSet, WriteScope};

use super::import_store_tests::{batch, record, rig};
use crate::invent::testing::NOW;
use crate::{Error, Id, Observations, Today, WriteRequest, ZonePeriodRow};

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

pub(super) const TODAY: Today = Today {
    now_ms: NOW,
    year: 2026,
    month: 11,
    date: 20261115,
};

pub(super) fn set_zone(library: &crate::LibraryStore, listener: Id, zone: &str) {
    library
        .history()
        .set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: None,
                client: None,
            },
            listener,
            None,
            vec![ZonePeriodRow {
                zone_name: zone.to_owned(),
                from_ms: None,
                to_ms: None,
            }],
            |changed| changed.to_string(),
        )
        .unwrap();
}

pub(super) fn scrobble(
    at_ms: i64,
    artist: &str,
    album: Option<&str>,
    title: &str,
    n: u64,
) -> ImportRecord {
    let mut key = b"hr".to_vec();
    key.extend_from_slice(&at_ms.to_be_bytes());
    key.extend_from_slice(&n.to_be_bytes());
    ImportRecord {
        source_key: key,
        played_at_ms: at_ms,
        track: TrackText {
            artist: artist.to_owned(),
            album: album.map(str::to_owned),
            title: title.to_owned(),
        },
        ids: Identifiers::default(),
        payload_json: format!("{{\"n\":{n}}}"),
    }
}

#[test]
fn history_reads_fail_closed_while_history_rebuild_pending() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");
    rig.ingest(&batch(
        vec![record(NOW - DAY, "Amber Window", "Plain Sight", 0)],
        NOW - 2 * DAY,
        NOW,
    ));

    rig.library
        .write(
            WriteRequest {
                method: "test.mark_rebuild",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            |write| {
                write.connection().execute(
                    "UPDATE library_meta SET history_rebuild_pending = 1 WHERE id = 1",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    assert!(matches!(
        history.heard_songs(listener, HeardListParams::default(), TODAY),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Month,
                top: None,
                layers: None,
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.history_plays(listener, HistoryPlaysParams::default(), TODAY),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("amber window".into())),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.history_session(
            listener,
            HistorySessionParams {
                play_id: Some(Id::from_bytes([1; 16]).into()),
                ..HistorySessionParams::default()
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(HistorySubject::song_keys(
                        "amber window".into(),
                        "plain sight".into(),
                    )),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.history_search(
            listener,
            HistorySearchParams {
                query: "amber".into(),
                scope: None,
                limit: None,
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.history_search(
            listener,
            HistorySearchParams {
                query: String::new(),
                scope: None,
                limit: None,
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));
}

#[test]
fn request_only_validation_returns_invalid_before_pending_rebuild_for_every_v20_read() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");
    rig.ingest(&batch(
        vec![record(NOW - DAY, "Amber Window", "Plain Sight", 0)],
        NOW - 2 * DAY,
        NOW,
    ));

    rig.library
        .write(
            WriteRequest {
                method: "test.mark_rebuild_for_validation",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            |write| {
                write.connection().execute(
                    "UPDATE library_meta SET history_rebuild_pending = 1 WHERE id = 1",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let missing_artist = HistorySubject::Artist {
        artist_id: Some(Id::from_bytes([0xAA; 16]).into()),
        key: None,
    };
    let missing_album = HistorySubject::Album {
        album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
            id: Id::from_bytes([0xAB; 16]).into(),
        }),
        artist_key: None,
        key: None,
    };
    let missing_song = HistorySubject::Song {
        recording_id: Some(Id::from_bytes([0xAC; 16]).into()),
        artist_key: None,
        title_key: None,
    };
    let bad_subjects = [
        HistorySubject::Artist {
            artist_id: None,
            key: Some(String::new()),
        },
        HistorySubject::Artist {
            artist_id: Some(Id::from_bytes([1; 16]).into()),
            key: Some("a".into()),
        },
        HistorySubject::Album {
            album: None,
            artist_key: Some(String::new()),
            key: Some("b".into()),
        },
        HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
                id: Id::from_bytes([2; 16]).into(),
            }),
            artist_key: Some("a".into()),
            key: None,
        },
        HistorySubject::Song {
            recording_id: None,
            artist_key: Some("a".into()),
            title_key: Some(String::new()),
        },
        HistorySubject::Song {
            recording_id: Some(Id::from_bytes([3; 16]).into()),
            artist_key: Some("a".into()),
            title_key: Some("t".into()),
        },
    ];
    let bad_time_of_weeks = [
        TimeOfWeek {
            weekdays: Some(Vec::new()),
            from_hour: None,
            to_hour: None,
        },
        TimeOfWeek {
            weekdays: None,
            from_hour: Some(10),
            to_hour: None,
        },
        TimeOfWeek {
            weekdays: None,
            from_hour: Some(24),
            to_hour: Some(25),
        },
    ];
    let dummy_cursor = ritornel_contract::PlayCursor {
        played_at_ms: Some(NOW),
        play_id: Id::from_bytes([9; 16]).into(),
    };

    // 1. history.span: every request-only refusal returns Invalid; valid requests
    //    (including unknown library IDs whose existence is checked inside the
    //    snapshot) return HistoryRebuilding.
    let mut bad_spans = vec![
        HistorySpanParams {
            scope: None,
            by: SpanGranularity::Year,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: Some(0),
            }),
            layers: None,
        },
        HistorySpanParams {
            scope: None,
            by: SpanGranularity::Year,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: Some(6),
            }),
            layers: None,
        },
        HistorySpanParams {
            scope: Some(HistoryScope {
                subject: Some(missing_artist.clone()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Month,
            top: None,
            layers: Some(SpanLayers::ArtistFirstPlayedYear),
        },
        HistorySpanParams {
            scope: None,
            by: SpanGranularity::Month,
            top: None,
            layers: Some(SpanLayers::Albums),
        },
        HistorySpanParams {
            scope: Some(HistoryScope {
                subject: Some(missing_artist.clone()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Month,
            top: None,
            layers: Some(SpanLayers::Songs),
        },
        HistorySpanParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-13-01".into()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Month,
            top: None,
            layers: None,
        },
        HistorySpanParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-06-02".into()),
                to_date: Some("2026-06-01".into()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Month,
            top: None,
            layers: None,
        },
        HistorySpanParams {
            scope: None,
            by: SpanGranularity::Day,
            top: None,
            layers: None,
        },
        HistorySpanParams {
            scope: Some(HistoryScope {
                from_date: Some("2025-01-01".into()),
                to_date: Some("2026-01-02".into()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Day,
            top: None,
            layers: None,
        },
        HistorySpanParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-01-01".into()),
                to_date: Some("2026-03-06".into()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::DayHour,
            top: None,
            layers: None,
        },
        HistorySpanParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-01-01".into()),
                to_date: Some("2026-03-06".into()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Day,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: None,
            }),
            layers: None,
        },
        HistorySpanParams {
            scope: Some(HistoryScope {
                from_date: Some("2020-01-01".into()),
                to_date: Some("2025-05-01".into()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Month,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: None,
            }),
            layers: None,
        },
        HistorySpanParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-01-01".into()),
                to_date: Some("2026-01-03".into()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::DayHour,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Songs,
                limit: None,
            }),
            layers: None,
        },
    ];
    for subj in &bad_subjects {
        bad_spans.push(HistorySpanParams {
            scope: Some(HistoryScope {
                subject: Some(subj.clone()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Year,
            top: None,
            layers: None,
        });
    }
    for tow in &bad_time_of_weeks {
        bad_spans.push(HistorySpanParams {
            scope: Some(HistoryScope {
                time_of_week: Some(tow.clone()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Year,
            top: None,
            layers: None,
        });
    }
    for bad in bad_spans {
        assert!(
            matches!(
                history.history_span(listener, bad.clone(), TODAY),
                Err(Error::Invalid(_))
            ),
            "span should refuse invalid params before pending rebuild: {bad:?}"
        );
    }
    assert!(matches!(
        history.history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(missing_artist.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Year,
                top: None,
                layers: Some(SpanLayers::Albums),
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));

    // 2. history.songs (+ v20 optional fields on artists/albums).
    let mut bad_songs = vec![
        HeardListParams {
            limit: Some(0),
            ..HeardListParams::default()
        },
        HeardListParams {
            limit: Some(501),
            ..HeardListParams::default()
        },
        HeardListParams {
            filter: Some(HeardFilter::New),
            ..HeardListParams::default()
        },
        HeardListParams {
            filter: Some(HeardFilter::CameBack),
            ..HeardListParams::default()
        },
        HeardListParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-01-01".into()),
                time_of_week: Some(TimeOfWeek {
                    weekdays: Some(vec![Weekday::Monday]),
                    from_hour: None,
                    to_hour: None,
                }),
                ..HistoryScope::default()
            }),
            filter: Some(HeardFilter::CameBack),
            ..HeardListParams::default()
        },
        HeardListParams {
            filter: Some(HeardFilter::OnlyThen),
            ..HeardListParams::default()
        },
        HeardListParams {
            limit: Some(101),
            series_by: Some(SpanGranularity::Year),
            ..HeardListParams::default()
        },
        HeardListParams {
            series_by: Some(SpanGranularity::Day),
            ..HeardListParams::default()
        },
        HeardListParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-01-01".into()),
                to_date: Some("2026-03-06".into()),
                ..HistoryScope::default()
            }),
            series_by: Some(SpanGranularity::DayHour),
            ..HeardListParams::default()
        },
        HeardListParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-06-05".into()),
                to_date: Some("2026-06-01".into()),
                ..HistoryScope::default()
            }),
            ..HeardListParams::default()
        },
    ];
    for subj in &bad_subjects {
        bad_songs.push(HeardListParams {
            scope: Some(HistoryScope {
                subject: Some(subj.clone()),
                ..HistoryScope::default()
            }),
            ..HeardListParams::default()
        });
    }
    for tow in &bad_time_of_weeks {
        bad_songs.push(HeardListParams {
            scope: Some(HistoryScope {
                time_of_week: Some(tow.clone()),
                ..HistoryScope::default()
            }),
            ..HeardListParams::default()
        });
    }
    for bad in bad_songs {
        assert!(
            matches!(
                history.heard_songs(listener, bad.clone(), TODAY),
                Err(Error::Invalid(_))
            ),
            "songs should refuse invalid params before pending rebuild: {bad:?}"
        );
    }
    assert!(matches!(
        history.heard_songs(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    subject: Some(missing_album.clone()),
                    ..HistoryScope::default()
                }),
                limit: Some(50),
                ..HeardListParams::default()
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));
    // Pre-v20 requests on artists/albums look at the snapshot first (HistoryRebuilding),
    // while invalid v20 scope/filter/seriesBy return Invalid before snapshot.
    for pre_v20 in [
        HeardListParams::default(),
        HeardListParams {
            limit: Some(0),
            ..HeardListParams::default()
        },
    ] {
        assert!(matches!(
            history.heard_artists(listener, pre_v20.clone(), TODAY),
            Err(Error::HistoryRebuilding)
        ));
        assert!(matches!(
            history.heard_albums(listener, pre_v20, TODAY),
            Err(Error::HistoryRebuilding)
        ));
    }
    let bad_v20_list = HeardListParams {
        filter: Some(HeardFilter::New),
        ..HeardListParams::default()
    };
    assert!(matches!(
        history.heard_artists(listener, bad_v20_list.clone(), TODAY),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.heard_albums(listener, bad_v20_list, TODAY),
        Err(Error::Invalid(_))
    ));

    // 3. history.plays.
    let mut bad_plays = vec![
        HistoryPlaysParams {
            limit: Some(0),
            ..HistoryPlaysParams::default()
        },
        HistoryPlaysParams {
            limit: Some(501),
            ..HistoryPlaysParams::default()
        },
        HistoryPlaysParams {
            before: Some(dummy_cursor),
            after: Some(dummy_cursor),
            ..HistoryPlaysParams::default()
        },
        HistoryPlaysParams {
            around_play_id: Some(Id::from_bytes([4; 16]).into()),
            before: Some(dummy_cursor),
            ..HistoryPlaysParams::default()
        },
        HistoryPlaysParams {
            around_play_id: Some(Id::from_bytes([4; 16]).into()),
            scope: Some(HistoryScope {
                from_date: Some("2026-01-01".into()),
                ..HistoryScope::default()
            }),
            ..HistoryPlaysParams::default()
        },
        HistoryPlaysParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-02-30".into()),
                ..HistoryScope::default()
            }),
            ..HistoryPlaysParams::default()
        },
    ];
    for subj in &bad_subjects {
        bad_plays.push(HistoryPlaysParams {
            scope: Some(HistoryScope {
                subject: Some(subj.clone()),
                ..HistoryScope::default()
            }),
            ..HistoryPlaysParams::default()
        });
    }
    for tow in &bad_time_of_weeks {
        bad_plays.push(HistoryPlaysParams {
            scope: Some(HistoryScope {
                time_of_week: Some(tow.clone()),
                ..HistoryScope::default()
            }),
            ..HistoryPlaysParams::default()
        });
    }
    for bad in bad_plays {
        assert!(
            matches!(
                history.history_plays(listener, bad.clone(), TODAY),
                Err(Error::Invalid(_))
            ),
            "plays should refuse invalid params before pending rebuild: {bad:?}"
        );
    }
    assert!(matches!(
        history.history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    subject: Some(missing_artist.clone()),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));

    // 4. history.sessions.
    let mut bad_sessions = vec![
        HistorySessionsParams {
            limit: Some(0),
            ..HistorySessionsParams::default()
        },
        HistorySessionsParams {
            limit: Some(51),
            ..HistorySessionsParams::default()
        },
        HistorySessionsParams {
            before: Some(dummy_cursor),
            after: Some(dummy_cursor),
            ..HistorySessionsParams::default()
        },
        HistorySessionsParams {
            around_play_id: Some(Id::from_bytes([5; 16]).into()),
            after: Some(dummy_cursor),
            ..HistorySessionsParams::default()
        },
        HistorySessionsParams {
            around_play_id: Some(Id::from_bytes([5; 16]).into()),
            scope: Some(HistoryScope {
                to_date: Some("2026-01-01".into()),
                ..HistoryScope::default()
            }),
            ..HistorySessionsParams::default()
        },
        HistorySessionsParams {
            before: Some(dummy_cursor),
            scope: Some(HistoryScope {
                from_date: Some("2026-01-01".into()),
                ..HistoryScope::default()
            }),
            ..HistorySessionsParams::default()
        },
        HistorySessionsParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-06-05".into()),
                to_date: Some("2026-06-01".into()),
                ..HistoryScope::default()
            }),
            ..HistorySessionsParams::default()
        },
    ];
    for subj in &bad_subjects {
        bad_sessions.push(HistorySessionsParams {
            scope: Some(HistoryScope {
                subject: Some(subj.clone()),
                ..HistoryScope::default()
            }),
            ..HistorySessionsParams::default()
        });
    }
    for tow in &bad_time_of_weeks {
        bad_sessions.push(HistorySessionsParams {
            scope: Some(HistoryScope {
                time_of_week: Some(tow.clone()),
                ..HistoryScope::default()
            }),
            ..HistorySessionsParams::default()
        });
    }
    for bad in bad_sessions {
        assert!(
            matches!(
                history.history_sessions(listener, bad.clone(), TODAY),
                Err(Error::Invalid(_))
            ),
            "sessions should refuse invalid params before pending rebuild: {bad:?}"
        );
    }
    assert!(matches!(
        history.history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(missing_artist.clone()),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));

    // 5. history.session.
    let pid = ritornel_contract::PlayId::from(Id::from_bytes([6; 16]));
    let pid2 = ritornel_contract::PlayId::from(Id::from_bytes([7; 16]));
    let mut bad_session = vec![
        HistorySessionParams {
            play_id: Some(pid),
            limit: Some(0),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            play_id: Some(pid),
            limit: Some(501),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            before_play_id: Some(pid),
            after_play_id: Some(pid2),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            play_id: Some(pid),
            after_play_id: Some(pid2),
            ..HistorySessionParams::default()
        },
        HistorySessionParams::default(),
        HistorySessionParams {
            play_id: Some(pid),
            until_play_id: Some(pid2),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            after_play_id: Some(pid),
            until_play_id: Some(pid),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            before_play_id: Some(pid),
            until_play_id: Some(pid),
            ..HistorySessionParams::default()
        },
    ];
    for subj in &bad_subjects {
        bad_session.push(HistorySessionParams {
            play_id: Some(pid),
            subject: Some(subj.clone()),
            ..HistorySessionParams::default()
        });
    }
    for bad in bad_session {
        assert!(
            matches!(
                history.history_session(listener, bad.clone(), TODAY),
                Err(Error::Invalid(_))
            ),
            "session should refuse invalid params before pending rebuild: {bad:?}"
        );
    }
    assert!(matches!(
        history.history_session(
            listener,
            HistorySessionParams {
                play_id: Some(pid),
                subject: Some(missing_song.clone()),
                ..HistorySessionParams::default()
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));

    // 6. history.neighbors.
    let mut bad_neighbors = vec![
        HistoryNeighborsParams {
            scope: HistoryScope {
                subject: Some(missing_song.clone()),
                ..HistoryScope::default()
            },
            direction: NeighborDirection::Next,
            order: None,
            limit: Some(0),
            offset: None,
        },
        HistoryNeighborsParams {
            scope: HistoryScope {
                subject: Some(missing_song.clone()),
                ..HistoryScope::default()
            },
            direction: NeighborDirection::Next,
            order: None,
            limit: Some(501),
            offset: None,
        },
        HistoryNeighborsParams {
            scope: HistoryScope::default(),
            direction: NeighborDirection::Next,
            order: None,
            limit: None,
            offset: None,
        },
        HistoryNeighborsParams {
            scope: HistoryScope {
                subject: Some(missing_artist.clone()),
                ..HistoryScope::default()
            },
            direction: NeighborDirection::Previous,
            order: None,
            limit: None,
            offset: None,
        },
        HistoryNeighborsParams {
            scope: HistoryScope {
                subject: Some(missing_album.clone()),
                ..HistoryScope::default()
            },
            direction: NeighborDirection::Next,
            order: None,
            limit: None,
            offset: None,
        },
        HistoryNeighborsParams {
            scope: HistoryScope {
                subject: Some(missing_song.clone()),
                from_date: Some("2026-06-05".into()),
                to_date: Some("2026-06-01".into()),
                ..HistoryScope::default()
            },
            direction: NeighborDirection::Next,
            order: None,
            limit: None,
            offset: None,
        },
    ];
    for subj in &bad_subjects {
        bad_neighbors.push(HistoryNeighborsParams {
            scope: HistoryScope {
                subject: Some(subj.clone()),
                ..HistoryScope::default()
            },
            direction: NeighborDirection::Next,
            order: None,
            limit: None,
            offset: None,
        });
    }
    for tow in &bad_time_of_weeks {
        bad_neighbors.push(HistoryNeighborsParams {
            scope: HistoryScope {
                subject: Some(missing_song.clone()),
                time_of_week: Some(tow.clone()),
                ..HistoryScope::default()
            },
            direction: NeighborDirection::Next,
            order: None,
            limit: None,
            offset: None,
        });
    }
    for bad in bad_neighbors {
        assert!(
            matches!(
                history.history_neighbors(listener, bad.clone(), TODAY),
                Err(Error::Invalid(_))
            ),
            "neighbors should refuse invalid params before pending rebuild: {bad:?}"
        );
    }
    assert!(matches!(
        history.history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(missing_song),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));

    // 7. history.search.
    let mut bad_searches = vec![
        HistorySearchParams {
            query: "amber".into(),
            scope: None,
            limit: Some(0),
        },
        HistorySearchParams {
            query: "amber".into(),
            scope: None,
            limit: Some(21),
        },
        HistorySearchParams {
            query: "amber".into(),
            scope: Some(HistoryScope {
                subject: Some(missing_artist),
                ..HistoryScope::default()
            }),
            limit: None,
        },
        HistorySearchParams {
            query: "amber".into(),
            scope: Some(HistoryScope {
                from_date: Some("not-a-date".into()),
                ..HistoryScope::default()
            }),
            limit: None,
        },
        HistorySearchParams {
            query: "amber".into(),
            scope: Some(HistoryScope {
                from_date: Some("2026-06-05".into()),
                to_date: Some("2026-06-01".into()),
                ..HistoryScope::default()
            }),
            limit: None,
        },
    ];
    for tow in &bad_time_of_weeks {
        bad_searches.push(HistorySearchParams {
            query: "amber".into(),
            scope: Some(HistoryScope {
                time_of_week: Some(tow.clone()),
                ..HistoryScope::default()
            }),
            limit: None,
        });
    }
    for bad in bad_searches {
        assert!(
            matches!(
                history.history_search(listener, bad.clone(), TODAY),
                Err(Error::Invalid(_))
            ),
            "search should refuse invalid params before pending rebuild: {bad:?}"
        );
    }
    assert!(matches!(
        history.history_search(
            listener,
            HistorySearchParams {
                query: "amber".into(),
                scope: None,
                limit: Some(10),
            },
            TODAY,
        ),
        Err(Error::HistoryRebuilding)
    ));
}

#[test]
fn artists_albums_and_songs_filter_by_period_artist_when_and_order_by_days() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    // 2026-08-01 is Saturday (dow 6); 2026-08-02 is Sunday (dow 0); 2026-08-03 is Monday (dow 1).
    let sat_20 = ritornel_domain::history::start_of_day_ms(20260801, "UTC").unwrap() + 20 * HOUR;
    let sun_21 = ritornel_domain::history::start_of_day_ms(20260802, "UTC").unwrap() + 21 * HOUR;
    let mon_10 = ritornel_domain::history::start_of_day_ms(20260803, "UTC").unwrap() + 10 * HOUR;
    let sep_15 = ritornel_domain::history::start_of_day_ms(20260915, "UTC").unwrap() + 19 * HOUR;

    // Artist A: 4 plays all on Monday morning (1 listening day).
    // Artist B: 2 plays across Saturday & Sunday evenings (2 listening days).
    // Artist C: 1 play in September, plus 1 future-dated play.
    let records = vec![
        scrobble(mon_10, "Artist A", Some("Album A1"), "Morning Song", 1),
        scrobble(
            mon_10 + 5 * MINUTE,
            "Artist A",
            Some("Album A1"),
            "Morning Song",
            2,
        ),
        scrobble(
            mon_10 + 10 * MINUTE,
            "Artist A",
            Some("Album A1"),
            "Morning Song",
            3,
        ),
        scrobble(
            mon_10 + 15 * MINUTE,
            "Artist A",
            Some("Album A2"),
            "Other Track",
            4,
        ),
        scrobble(
            sat_20,
            "Artist B",
            Some("Stone Harbor"),
            "Paper Lanterns",
            5,
        ),
        scrobble(
            sun_21,
            "Artist B",
            Some("Studio Session"),
            "Paper Lanterns!",
            6,
        ),
        scrobble(sep_15, "Artist C", Some("Autumn"), "Late Leaf", 7),
        scrobble(NOW + 5 * DAY, "Artist C", Some("Autumn"), "Future Track", 8),
    ];
    let _ = history
        .ingest(Observations::Imports {
            account: rig.account,
            batch: &Batch {
                records,
                span: Span {
                    from_ms: sat_20 - HOUR,
                    to_ms: NOW + 6 * DAY,
                },
                cursor: "{}".into(),
            },
            full: false,
        })
        .unwrap();

    // Order by days: Artist B (2d, 2 plays) beats Artist A (1d, 4 plays) and
    // Artist C (1d, 2 lifetime plays with 1 future).
    let by_days = history
        .heard_artists(
            listener,
            HeardListParams {
                order: Some(HeardOrder::Days),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let names: Vec<(&str, u64, Option<u64>)> = by_days
        .artists
        .iter()
        .map(|a| (a.name.as_str(), a.heard.plays, a.heard.days))
        .collect();
    assert_eq!(
        names,
        [
            ("Artist B", 2, Some(2)),
            ("Artist A", 4, Some(1)),
            ("Artist C", 2, Some(1)),
        ]
    );

    // Weekend evenings (Sat/Sun, 18-23) in August -> only Artist B!
    let weekend_evenings = HeardListParams {
        scope: Some(HistoryScope {
            from_date: Some("2026-08-01".into()),
            to_date: Some("2026-08-31".into()),
            time_of_week: Some(TimeOfWeek {
                weekdays: Some(vec![Weekday::Saturday, Weekday::Sunday]),
                from_hour: Some(18),
                to_hour: Some(23),
            }),
            subject: None,
        }),
        order: Some(HeardOrder::Days),
        ..HeardListParams::default()
    };
    let we_artists = history
        .heard_artists(listener, weekend_evenings.clone(), TODAY)
        .unwrap();
    assert_eq!(we_artists.total, 1);
    assert_eq!(we_artists.artists[0].name, "Artist B");
    assert_eq!(we_artists.artists[0].heard.days, Some(2));

    // `history.songs` merges unbound "Paper Lanterns" and "Paper Lanterns!"
    // across two albums ("Stone Harbor" and "Studio Session") into one row with two sources!
    let b_songs = history
        .heard_songs(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("artist b".into())),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(b_songs.total, 1);
    let song = &b_songs.songs[0];
    assert_eq!(
        song.subject,
        HistorySubject::song_keys("artist b".into(), "paper lanterns".into())
    );
    assert_eq!(song.heard.plays, 2);
    assert_eq!(song.heard.days, Some(2));
    assert_eq!(song.albums.len(), 2);
    let album_names: Vec<&str> = song.albums.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(album_names, ["Stone Harbor", "Studio Session"]);

    // Artist filter on `history.albums` returns only Artist A's two albums.
    let a_albums = history
        .heard_albums(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("artist a".into())),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(a_albums.total, 2);
    assert_eq!(a_albums.albums[0].name, "Album A1");
    assert_eq!(a_albums.albums[0].heard.plays, 3);
    assert_eq!(a_albums.albums[1].name, "Album A2");
    assert_eq!(a_albums.albums[1].heard.plays, 1);

    // `history.span` lifetime reports future-dated play as undated; bounded
    // span reports undated = 0.
    let life_span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Month,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(life_span.plays, 8);
    assert_eq!(life_span.undated, 1);
    assert_eq!(life_span.days, 4);
    assert_eq!(life_span.buckets.len(), 2);
    assert_eq!(life_span.buckets[0].period, "2026-08");
    assert_eq!(life_span.buckets[0].plays, 6);
    assert_eq!(life_span.buckets[1].period, "2026-09");
    assert_eq!(life_span.buckets[1].plays, 1);

    // Artist subject span carries album layers.
    let artist_span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("artist a".into())),
                    from_date: Some("2026-08-01".into()),
                    to_date: Some("2026-08-31".into()),
                    time_of_week: None,
                }),
                by: SpanGranularity::Day,
                top: None,
                layers: Some(SpanLayers::Albums),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(artist_span.plays, 4);
    assert_eq!(artist_span.days, 1);
    assert_eq!(artist_span.undated, 0);
    assert_eq!(artist_span.series.len(), 2);
    assert_eq!(artist_span.series[0].name, "Album A1");
    assert_eq!(artist_span.series[0].plays, 3);
    assert_eq!(artist_span.buckets.len(), 1);
    assert_eq!(artist_span.buckets[0].layers.len(), 2);

    // Album subject span carries song layers when requested explicitly.
    let album_span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::album_keys(
                        "artist a".into(),
                        "album a1".into(),
                    )),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: None,
                layers: Some(SpanLayers::Songs),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(album_span.plays, 3);
    assert_eq!(album_span.series.len(), 1);
    assert_eq!(album_span.series[0].name, "Morning Song");

    // Empty period returns zero plays and empty buckets.
    let empty = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-01-01".into()),
                    to_date: Some("2025-12-31".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!((empty.plays, empty.days, empty.undated), (0, 0, 0));
    assert!(empty.buckets.is_empty());

    // Legacy stream still excludes the future-dated play.
    let stream = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(stream.total.iter().sum::<u64>(), 7);
    assert!(!stream.artists.is_empty());
}

#[test]
fn history_plays_handles_around_midnight_sessions_and_bidirectional_cursors() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    // Session 1 crosses midnight from 2026-08-03 23:38 into 2026-08-04 00:05.
    // Session 2 starts 45 minutes later at 2026-08-04 00:50.
    // Includes two plays at the exact same timestamp (tie-break test).
    let aug3 = ritornel_domain::history::start_of_day_ms(20260803, "UTC").unwrap();
    let times = [
        aug3 + 23 * HOUR + 38 * MINUTE,
        aug3 + 23 * HOUR + 50 * MINUTE,
        aug3 + 24 * HOUR + 5 * MINUTE,
        aug3 + 24 * HOUR + 50 * MINUTE,
        aug3 + 24 * HOUR + 50 * MINUTE, // exact timestamp tie
        aug3 + 25 * HOUR + 5 * MINUTE,
    ];
    let records: Vec<ImportRecord> = times
        .iter()
        .enumerate()
        .map(|(i, &at)| {
            scrobble(
                at,
                "Night Artist",
                Some("Night Album"),
                &format!("Song {i}"),
                i as u64,
            )
        })
        .collect();
    let _ = history
        .ingest(Observations::Imports {
            account: rig.account,
            batch: &Batch {
                records,
                span: Span {
                    from_ms: aug3,
                    to_ms: aug3 + 26 * HOUR,
                },
                cursor: "{}".into(),
            },
            full: false,
        })
        .unwrap();

    // Full chronological list via forward cursor pagination (page size 2).
    let mut forward_ids = Vec::new();
    let mut after: Option<PlayCursor> = None;
    loop {
        let page = history
            .history_plays(
                listener,
                HistoryPlaysParams {
                    scope: Some(HistoryScope {
                        from_date: Some("2026-08-03".into()),
                        to_date: Some("2026-08-04".into()),
                        ..HistoryScope::default()
                    }),
                    after,
                    limit: Some(2),
                    ..HistoryPlaysParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert!(!page.plays.is_empty());
        forward_ids.extend(page.plays.iter().map(|e| e.play.play_id));
        after = page.newer.map(|c| PlayCursor {
            played_at_ms: c.at_ms,
            play_id: c.play_id.into(),
        });
        if after.is_none() {
            break;
        }
    }
    assert_eq!(forward_ids.len(), 6);

    // Reverse cursor pagination (page size 2) starting from the newest end
    // (no `from_date`) visits the exact same 6 plays with no gaps or duplicates.
    let mut backward_ids = Vec::new();
    let mut before: Option<PlayCursor> = None;
    loop {
        let page = history
            .history_plays(
                listener,
                HistoryPlaysParams {
                    scope: Some(HistoryScope {
                        to_date: Some("2026-08-04".into()),
                        ..HistoryScope::default()
                    }),
                    before,
                    limit: Some(2),
                    ..HistoryPlaysParams::default()
                },
                TODAY,
            )
            .unwrap();
        let mut chunk: Vec<Id> = page.plays.iter().map(|e| e.play.play_id).collect();
        chunk.reverse();
        backward_ids.extend(chunk);
        before = page.older.map(|c| PlayCursor {
            played_at_ms: c.at_ms,
            play_id: c.play_id.into(),
        });
        if before.is_none() {
            break;
        }
    }
    backward_ids.reverse();
    assert_eq!(backward_ids, forward_ids);

    // `aroundPlayId` centered on play 2 (2026-08-04 00:05) with limit 4 spans
    // across midnight and marks session boundaries accurately.
    let around = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                around_play_id: Some(forward_ids[2].into()),
                limit: Some(4),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(around.plays.len(), 4);
    assert!(around.older.is_some());
    assert!(around.newer.is_some());
    let flags: Vec<bool> = around.plays.iter().map(|e| e.session_start).collect();
    // Plays 1 (23:50), 2 (00:05), 3 (00:50), 4 (00:50):
    // Play 1 continues play 0 (23:38, 12m gap) -> false!
    // Play 2 continues play 1 (23:50 -> 00:05, 15m across midnight) -> false!
    // Play 3 starts a new session (00:05 -> 00:50, 45m gap) -> true!
    // Play 4 is at the same instant as play 3 -> false!
    assert_eq!(flags, [false, false, true, false]);

    // Day query for 2026-08-04 alone STILL knows 00:05 continues the 23:50 session from 2026-08-03!
    let aug4 = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-08-04".into()),
                    to_date: Some("2026-08-04".into()),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(aug4.plays.len(), 4);
    assert!(aug4.older.is_none());
    assert!(aug4.newer.is_none());
    let aug4_flags: Vec<bool> = aug4.plays.iter().map(|e| e.session_start).collect();
    assert_eq!(aug4_flags, [false, true, false, false]);
}

#[test]
fn history_reads_reject_invalid_dates_when_and_conflicting_play_params() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();

    for bad_date in ["2026-02-30", "2026-13-01", "2026-8-1", "not-a-date"] {
        let err = history.history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some(bad_date.into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Day,
                top: None,
                layers: None,
            },
            TODAY,
        );
        assert!(matches!(err, Err(Error::Invalid(_))), "{bad_date}: {err:?}");
    }

    assert!(matches!(
        history.heard_artists(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-09-01".into()),
                    to_date: Some("2026-08-01".into()),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));

    assert!(matches!(
        history.heard_artists(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    time_of_week: Some(TimeOfWeek {
                        weekdays: Some(Vec::new()),
                        from_hour: None,
                        to_hour: None,
                    }),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));

    assert!(matches!(
        history.heard_artists(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    time_of_week: Some(TimeOfWeek {
                        weekdays: None,
                        from_hour: Some(18),
                        to_hour: None,
                    }),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));

    assert!(matches!(
        history.history_plays(
            listener,
            HistoryPlaysParams {
                around_play_id: Some(Id::from_bytes([1; 16]).into()),
                scope: Some(HistoryScope {
                    from_date: Some("2026-08-01".into()),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn counted_play_rule_handles_undated_zoneless_future_midnight_and_dst() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();

    // Zone period starts on 2026-01-01 in America/New_York; an earlier play
    // in 2025 has no zone period, so it stays zoneless (event_at_ms set,
    // local_date_ymd NULL).
    let zone_start = ritornel_domain::history::start_of_day_ms(20260101, "UTC").unwrap();
    history
        .set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: None,
                client: None,
            },
            listener,
            None,
            vec![ZonePeriodRow {
                zone_name: "America/New_York".to_owned(),
                from_ms: Some(zone_start),
                to_ms: None,
            }],
            |changed| changed.to_string(),
        )
        .unwrap();

    // 1. Zoneless play (2025-12-15 UTC, before zone_start)
    let zoneless_at =
        ritornel_domain::history::start_of_day_ms(20251215, "UTC").unwrap() + 12 * HOUR;
    // 2. DST spring-forward in America/New_York: 2026-03-08 01:55 EST (06:55Z)
    //    and 03:05 EDT (07:05Z) -> 10 real minutes apart -> same session.
    let mar8_utc = ritornel_domain::history::start_of_day_ms(20260308, "UTC").unwrap();
    let dst_spring_1 = mar8_utc + 6 * HOUR + 55 * MINUTE;
    let dst_spring_2 = mar8_utc + 7 * HOUR + 5 * MINUTE;
    // 3. Midnight boundary in America/New_York (EDT = UTC-4):
    //    2026-08-03 23:59 EDT (2026-08-04T03:59Z) and 2026-08-04 00:01 EDT (04:01Z)
    //    -> different local dates, 2 real minutes apart -> same session!
    let aug4_utc = ritornel_domain::history::start_of_day_ms(20260804, "UTC").unwrap();
    let ny_2359 = aug4_utc + 3 * HOUR + 59 * MINUTE;
    let ny_0001 = aug4_utc + 4 * HOUR + MINUTE;
    // 4. DST fall-back in America/New_York: 2026-11-01 01:55 EDT (05:55Z),
    //    01:05 EST (06:05Z, 10m later -> same session), and 01:40 EST (06:40Z,
    //    35m later -> new session). All three have local_hour == 1!
    let nov1_utc = ritornel_domain::history::start_of_day_ms(20261101, "UTC").unwrap();
    let dst_fall_1 = nov1_utc + 5 * HOUR + 55 * MINUTE;
    let dst_fall_2 = nov1_utc + 6 * HOUR + 5 * MINUTE;
    let dst_fall_3 = nov1_utc + 6 * HOUR + 40 * MINUTE;
    // 5. Future-dated play (after TODAY.now_ms)
    let future_at = NOW + 2 * DAY;

    let records = vec![
        scrobble(
            zoneless_at,
            "Zone Artist",
            Some("Zone Album"),
            "Zoneless",
            1,
        ),
        scrobble(
            dst_spring_1,
            "Zone Artist",
            Some("Zone Album"),
            "Spring 1",
            2,
        ),
        scrobble(
            dst_spring_2,
            "Zone Artist",
            Some("Zone Album"),
            "Spring 2",
            3,
        ),
        scrobble(
            ny_2359,
            "Zone Artist",
            Some("Zone Album"),
            "Before Midnight",
            4,
        ),
        scrobble(
            ny_0001,
            "Zone Artist",
            Some("Zone Album"),
            "After Midnight",
            5,
        ),
        scrobble(dst_fall_1, "Zone Artist", Some("Zone Album"), "Fall 1", 6),
        scrobble(dst_fall_2, "Zone Artist", Some("Zone Album"), "Fall 2", 7),
        scrobble(dst_fall_3, "Zone Artist", Some("Zone Album"), "Fall 3", 8),
        scrobble(future_at, "Zone Artist", Some("Zone Album"), "Future", 9),
    ];
    let _ = history
        .ingest(Observations::Imports {
            account: rig.account,
            batch: &Batch {
                records,
                span: Span {
                    from_ms: zoneless_at - HOUR,
                    to_ms: future_at + HOUR,
                },
                cursor: "{}".into(),
            },
            full: false,
        })
        .unwrap();

    // Also add one truly undated counted play (event_at_ms IS NULL,
    // local_date_ymd IS NULL) as a device counter would produce.
    rig.library
        .write(
            WriteRequest {
                method: "test.undated_play",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::STATS),
            |write| {
                let c = write.connection();
                let lid: i64 = c.query_row("SELECT min(id) FROM listener", [], |r| r.get(0))?;
                let ha_id: i64 = c.query_row(
                    "SELECT id FROM heard_artist WHERE name_key = 'zone artist'",
                    [],
                    |r| r.get(0),
                )?;
                let uuid = Id::from_bytes([0xEE; 16]);
                c.execute(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, clock_basis, time_anchor, zone_basis,
                        calendar_basis, evidence_class, outcome, counts, count_basis,
                        play_rule_version, grouper_version, excluded, is_ours, rev)
                     VALUES (?1, ?2, 'none', 'none', 'none', 'none', 'observed', 'listened', 1,
                             'source_verdict', 1, 1, 0, 1, ?3)",
                    (uuid.as_bytes().as_slice(), lid, write.rev()),
                )?;
                let pe_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted, rev)
                     VALUES (?1, ?2, ?3, 1, ?4)",
                    (ha_id, pe_id, lid, write.rev()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Lifetime span: all 10 counted plays included; 3 are undated (zoneless +
    // NULL instant + future-dated); 7 dated across 4 local days (Mar 8, Aug 3,
    // Aug 4, Nov 1).
    let life = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Month,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(life.plays, 10);
    assert_eq!(life.undated, 3);
    assert_eq!(life.days, 4);
    let day_life = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-01-01".into()),
                    to_date: Some("2026-12-31".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Day,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(day_life.plays, 7);
    assert_eq!(day_life.undated, 0);
    assert_eq!(day_life.days, 4);
    let periods: Vec<(&str, u64)> = day_life
        .buckets
        .iter()
        .map(|b| (b.period.as_str(), b.plays))
        .collect();
    assert_eq!(
        periods,
        [
            ("2026-03-08", 2),
            ("2026-08-03", 1),
            ("2026-08-04", 1),
            ("2026-11-01", 3),
        ]
    );

    // River stream holds the exact same 7 dated plays; layer totals equal total.
    let stream = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(stream.total.iter().sum::<u64>(), 7);
    for m in 0..stream.months as usize {
        let sum: u64 = stream.layers.iter().map(|l| l.plays[m]).sum();
        assert_eq!(sum, stream.total[m], "month {m}");
    }

    // Lifetime artist total includes all 10 plays (4 listening days); bounded
    // 2026-08-03 has only the 23:59 play; 2026-08-04 has only the 00:01 play.
    let all_artists = history
        .heard_artists(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert_eq!(all_artists.artists[0].heard.plays, 10);
    assert_eq!(all_artists.artists[0].heard.days, Some(4));

    let aug3_plays = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-08-03".into()),
                    to_date: Some("2026-08-03".into()),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(aug3_plays.plays.len(), 1);
    assert_eq!(
        aug3_plays.plays[0].play.title.as_deref(),
        Some("Before Midnight")
    );
    assert!(aug3_plays.plays[0].session_start);
    assert_eq!(
        aug3_plays.plays[0].session_start_play_id,
        Some(aug3_plays.plays[0].play.play_id)
    );

    // 2026-08-04 00:01 EDT continues the 23:59 EDT session across midnight!
    let aug4_plays = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-08-04".into()),
                    to_date: Some("2026-08-04".into()),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(aug4_plays.plays.len(), 1);
    assert_eq!(
        aug4_plays.plays[0].play.title.as_deref(),
        Some("After Midnight")
    );
    assert!(
        !aug4_plays.plays[0].session_start,
        "00:01 continues 23:59 session"
    );
    assert_eq!(
        aug4_plays.plays[0].session_start_play_id,
        Some(aug3_plays.plays[0].play.play_id),
        "cross-midnight continuation keeps the 23:59 sessionStartPlayId"
    );

    // DST spring-forward: 01:55 EST -> 03:05 EDT is 10 real minutes -> 1 session.
    let spring = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-03-08".into()),
                    to_date: Some("2026-03-08".into()),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    let spring_flags: Vec<(&str, bool)> = spring
        .plays
        .iter()
        .map(|e| (e.play.title.as_deref().unwrap_or(""), e.session_start))
        .collect();
    assert_eq!(spring_flags, [("Spring 1", true), ("Spring 2", false)]);

    // DST fall-back: all 3 plays fall in local hour 1; Fall 1 -> Fall 2 (10m)
    // stays in one session; Fall 2 -> Fall 3 (35m) starts a new session.
    let fall = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-11-01".into()),
                    to_date: Some("2026-11-01".into()),
                    time_of_week: Some(TimeOfWeek {
                        weekdays: Some(vec![Weekday::Sunday]),
                        from_hour: Some(1),
                        to_hour: Some(1),
                    }),
                    subject: None,
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    let fall_flags: Vec<(&str, bool)> = fall
        .plays
        .iter()
        .map(|e| (e.play.title.as_deref().unwrap_or(""), e.session_start))
        .collect();
    assert_eq!(
        fall_flags,
        [("Fall 1", true), ("Fall 2", false), ("Fall 3", true)]
    );
}

#[test]
fn stream_duet_layers_sum_to_total_and_artist_filter_isolates_artist() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    // Seed two library artists and a duet play:
    // - Solo A in 2024-05 (first-heard year 2024)
    // - Solo B in 2025-05 (first-heard year 2025)
    // - Duet (A credited first, B credited second) in 2026-05
    let may24 = ritornel_domain::history::start_of_day_ms(20240510, "UTC").unwrap() + 12 * HOUR;
    let may25 = ritornel_domain::history::start_of_day_ms(20250510, "UTC").unwrap() + 12 * HOUR;
    let may26 = ritornel_domain::history::start_of_day_ms(20260510, "UTC").unwrap() + 12 * HOUR;

    let (artist_a_id, _artist_b_id) = rig
        .library
        .write(
            WriteRequest {
                method: "test.duet",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::STATS),
            move |write| {
                let c = write.connection();
                let rev = write.rev();
                let lid: i64 = c.query_row("SELECT min(id) FROM listener", [], |r| r.get(0))?;
                let aid_a = Id::from_bytes([0xA1; 16]);
                let aid_b = Id::from_bytes([0xB2; 16]);
                c.execute(
                    "INSERT INTO entity (kind, public_uuid, rev) VALUES ('artist', ?1, ?2)",
                    (aid_a.as_bytes().as_slice(), rev),
                )?;
                let a_row = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO artist (id, public_uuid, display_name, rev)
                     VALUES (?1, ?2, 'Alpha', ?3)",
                    (a_row, aid_a.as_bytes().as_slice(), rev),
                )?;
                c.execute(
                    "INSERT INTO entity (kind, public_uuid, rev) VALUES ('artist', ?1, ?2)",
                    (aid_b.as_bytes().as_slice(), rev),
                )?;
                let b_row = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO artist (id, public_uuid, display_name, rev)
                     VALUES (?1, ?2, 'Beta', ?3)",
                    (b_row, aid_b.as_bytes().as_slice(), rev),
                )?;
                c.execute(
                    "INSERT INTO heard_artist (artist_id, rev) VALUES (?1, ?2)",
                    (a_row, rev),
                )?;
                let ha_a = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO heard_artist (artist_id, rev) VALUES (?1, ?2)",
                    (b_row, rev),
                )?;
                let ha_b = c.last_insert_rowid();

                for (idx, (at, ymd, artists)) in [
                    (1_u8, (may24, 20240510_i64, vec![ha_a])),
                    (2_u8, (may25, 20250510_i64, vec![ha_b])),
                    (3_u8, (may26, 20260510_i64, vec![ha_a, ha_b])),
                ] {
                    let pu = Id::from_bytes([idx; 16]);
                    c.execute(
                        "INSERT INTO play_event
                           (public_uuid, listener_id, event_at_ms, clock_basis, time_anchor,
                            zone_basis, calendar_basis, evidence_class, local_date_ymd, month_day,
                            local_hour, local_dow, outcome, counts, count_basis, play_rule_version,
                            grouper_version, excluded, is_ours, rev)
                         VALUES (?1, ?2, ?3, 'source_utc', 'start', 'assumed', 'zone', 'observed',
                                 ?4, 510, 12, 0, 'listened', 1, 'source_verdict', 1, 1, 0, 0, ?5)",
                        (pu.as_bytes().as_slice(), lid, at, ymd, rev),
                    )?;
                    let pe = c.last_insert_rowid();
                    for ha in artists {
                        c.execute(
                            "INSERT INTO play_event_artist
                               (heard_artist_id, play_event_id, listener_id, counted,
                                local_date_ymd, event_at_ms, rev)
                             VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6)",
                            (ha, pe, lid, ymd, at, rev),
                        )?;
                    }
                }
                Ok(serde_json::to_string(&(aid_a, aid_b))?)
            },
        )
        .map(|w| serde_json::from_str::<(Id, Id)>(&w.result_json).unwrap())
        .unwrap();

    // River: 3 total plays, every month's layers sum to total, and the 2026-05
    // duet lands in the 2024 layer (first-credited artist Alpha's first year).
    let stream = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(stream.total.iter().sum::<u64>(), 3);
    for m in 0..stream.months as usize {
        let sum: u64 = stream.layers.iter().map(|l| l.plays[m]).sum();
        assert_eq!(sum, stream.total[m], "month {m}");
    }
    let layer_2024 = stream.layers.iter().find(|l| l.year == 2024).unwrap();
    let layer_2025 = stream.layers.iter().find(|l| l.year == 2025).unwrap();
    assert_eq!(layer_2024.plays.iter().sum::<u64>(), 2);
    assert_eq!(layer_2025.plays.iter().sum::<u64>(), 1);
    assert!(stream.artists.iter().any(|a| a == "Alpha"));
    assert!(stream.artists.iter().any(|a| a == "Beta"));

    // Rankings credit BOTH artists for the 2026 duet.
    let ranked = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-05-01".into()),
                    to_date: Some("2026-05-31".into()),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(ranked.total, 2);

    // Uniform subject rule: filtering `history.artists` to Alpha filters plays
    // crediting Alpha, then groups all credited artists so duet partner Beta
    // appears with their shared play count.
    let filtered = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_id(artist_a_id.into())),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let pairs: Vec<(&str, u64)> = filtered
        .artists
        .iter()
        .map(|a| (a.name.as_str(), a.heard.plays))
        .collect();
    assert_eq!(pairs, [("Alpha", 2), ("Beta", 1)]);
}

#[test]
fn history_plays_subject_filters_include_uncounted_and_cursors_stop_at_ends() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    let aug10 = ritornel_domain::history::start_of_day_ms(20260810, "UTC").unwrap() + 14 * HOUR;
    let records = vec![
        scrobble(aug10, "Solo Band", Some("First Record"), "Opening", 1),
        scrobble(
            aug10 + 5 * MINUTE,
            "Other Band",
            Some("Other Record"),
            "Detour",
            2,
        ),
        scrobble(
            aug10 + 10 * MINUTE,
            "Solo Band",
            Some("First Record"),
            "Closing",
            3,
        ),
    ];
    let _ = history
        .ingest(Observations::Imports {
            account: rig.account,
            batch: &Batch {
                records,
                span: Span {
                    from_ms: aug10 - HOUR,
                    to_ms: aug10 + HOUR,
                },
                cursor: "{}".into(),
            },
            full: false,
        })
        .unwrap();

    // Mark the second Solo Band play as uncounted (counts = 0) to prove
    // subject-scoped `history.plays` still returns uncounted plays marked.
    rig.library
        .write(
            WriteRequest {
                method: "test.uncount",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::STATS),
            move |write| {
                let c = write.connection();
                c.execute(
                    "UPDATE play_event SET counts = 0 WHERE event_at_ms = ?1",
                    [aug10 + 10 * MINUTE],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET counted = 0 WHERE event_at_ms = ?1",
                    [aug10 + 10 * MINUTE],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Subject: Artist returns both Solo Band plays (counted and uncounted).
    let by_artist = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("solo band".into())),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(by_artist.plays.len(), 2);
    assert!(by_artist.plays[0].play.counts);
    assert!(!by_artist.plays[1].play.counts);
    assert!(by_artist.plays[0].first_artist_play);
    assert!(by_artist.plays[0].first_song_play);
    assert!(!by_artist.plays[1].first_artist_play);
    assert!(!by_artist.plays[1].first_song_play);
    assert!(by_artist.older.is_none());
    assert!(by_artist.newer.is_none());

    // Subject: Unbound Song returns only "Opening".
    let by_song = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::song_keys(
                        "solo band".into(),
                        "opening".into(),
                    )),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(by_song.plays.len(), 1);
    assert_eq!(by_song.plays[0].play.title.as_deref(), Some("Opening"));

    // `aroundPlayId` at the very first play has older = None, newer = Some;
    // at the very last play has older = Some, newer = None.
    let all = history
        .history_plays(listener, HistoryPlaysParams::default(), TODAY)
        .unwrap();
    assert_eq!(all.plays.len(), 3);
    let at_first = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                around_play_id: Some(all.plays[0].play.play_id.into()),
                limit: Some(2),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(at_first.older.is_none());
    assert!(at_first.newer.is_some());
    let at_last = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                around_play_id: Some(all.plays[2].play.play_id.into()),
                limit: Some(2),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(at_last.older.is_some());
    assert!(at_last.newer.is_none());
}

#[test]
fn stream_artists_include_unbound_capture_queued_track() {
    use crate::invent::testing::{library_drawing, tamper};
    use crate::{LISTEN_RECORD_VERSION, ListenRecord, SendStamps};
    let drawn = library_drawing(3);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");

    // Pick a real track and its source item from the invented library, then
    // remove the source item's placement so the capture derives unbound while
    // its queued `trackId` still names that track.
    let (track_id, artist_name, server_id, source_item_id): (Id, String, Id, Id) = library
        .read(|c| {
            let (tu, aname, siu): ([u8; 16], String, [u8; 16]) = c.query_row(
                "SELECT ta.public_uuid, a.display_name, si.public_uuid
                 FROM track ta
                 JOIN placement p ON p.track_id = ta.id
                 JOIN source_item si ON si.id = p.source_item_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id = coalesce(ta.display_artist_credit_id,
                        (SELECT display_artist_credit_id FROM recording WHERE id = ta.recording_id))
                 JOIN artist a ON a.id = acn.artist_id
                 LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let su: [u8; 16] = c.query_row(
                "SELECT s.public_uuid FROM server s
                 JOIN library_meta m ON m.hub_server_id = s.id
                 WHERE m.id = 1",
                [],
                |r| r.get(0),
            )?;
            Ok((
                Id::from_bytes(tu),
                aname,
                Id::from_bytes(su),
                Id::from_bytes(siu),
            ))
        })
        .unwrap();

    library
        .write(
            WriteRequest {
                method: "test.unbind_source_item",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::STATS),
            move |write| {
                write.connection().execute(
                    "DELETE FROM placement WHERE source_item_id = (
                       SELECT id FROM source_item WHERE public_uuid = ?1)",
                    [source_item_id.as_bytes().as_slice()],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let unbound_item = source_item_id;
    let unbound_asset = Id::from_bytes([0x56; 16]);
    let boot = Id::from_bytes([0x57; 16]);
    let started = NOW - 2 * HOUR;
    let rec = ListenRecord {
        record_version: LISTEN_RECORD_VERSION,
        observation_id: Id::from_bytes([0x58; 16]).into(),
        listener_id: listener.into(),
        actor_session_id: None,
        played_on_server_id: server_id.into(),
        track_id: track_id.into(),
        audio_asset_id: unbound_asset.into(),
        copy_kind: "master".into(),
        player_id: None,
        hardware_kind: None,
        via: None,
        source_item_id: unbound_item.into(),
        source_revision_number: 1,
        started_at_ms: started,
        zone_name: Some("UTC".into()),
        started_mono_ms: 10_000,
        boot_id: boot.into(),
        start_reason: "user_pick".into(),
        continues_observation_id: None,
        start_position_ms: 0,
        track_duration_ms: 180_000,
        played_ms: 180_000,
        heard_ranges: vec![[0, 180_000]],
        heard_ranges_approximate: false,
        max_position_ms: 180_000,
        seek_count: 0,
        pause_count: 0,
        end_position_ms: 180_000,
        end_reason: "finished".into(),
        ended_at_ms: started + 180_000,
        handoff_mono_ms: None,
        ended_mono_ms: Some(190_000),
        context_kind: "album".into(),
        context_id: None,
        shuffle: false,
        output_name: None,
        platform: None,
    };
    let stamps = SendStamps {
        sent_at_ms: started + 190_000,
        sent_mono_ms: 200_000,
        sent_boot: boot,
    };
    let _ = history
        .ingest(Observations::Listen {
            record: &rec,
            stamps,
        })
        .unwrap();

    // Unbound capture is linked into `heard_artist` via its queued track!
    let artists = history
        .heard_artists(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert!(
        artists
            .artists
            .iter()
            .any(|a| a.name == artist_name && a.artist_id.is_some()),
        "expected {artist_name} in {:?}",
        artists.artists
    );
    let stream = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(stream.total.iter().sum::<u64>(), 1);
    assert!(stream.artists.iter().any(|a| a == &artist_name));

    // Pre-upgrade fallback (before `play_event_artist` links exist) still
    // resolves the artist name on legacy `history.stream`.
    tamper(library, "DELETE FROM play_event_artist");
    let upgraded = history.history_stream(listener, TODAY).unwrap();
    assert!(upgraded.artists.iter().any(|a| a == &artist_name));
}

#[test]
fn history_plays_session_start_is_invariant_across_subject_and_when_page_boundaries() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    let day1 = ritornel_domain::history::start_of_day_ms(20260820, "UTC").unwrap();
    let day2 = ritornel_domain::history::start_of_day_ms(20260821, "UTC").unwrap();
    // 1) Continuous midnight session for Solo Artist: 23:59 on day1 -> 00:01 on day2.
    // 2) Continuous session across a `timeOfWeek` gap (00:50 -> 01:10 -> 01:30 -> 02:00)
    //    with another artist in between, testing both `timeOfWeek` paging and subject filtering.
    let records = vec![
        scrobble(
            day1 + 23 * HOUR + 59 * MINUTE,
            "Solo Artist",
            None,
            "Late",
            1,
        ),
        scrobble(day2 + MINUTE, "Solo Artist", None, "After Midnight", 2),
        scrobble(day2 + 50 * MINUTE, "Solo Artist", None, "Before Gap", 3),
        scrobble(
            day2 + HOUR + 10 * MINUTE,
            "Bridge Band",
            None,
            "Bridge 1",
            4,
        ),
        scrobble(
            day2 + HOUR + 35 * MINUTE,
            "Bridge Band",
            None,
            "Bridge 2",
            5,
        ),
        scrobble(day2 + 2 * HOUR, "Solo Artist", None, "After Gap", 6),
    ];
    rig.ingest(&batch(records, day1, NOW));

    // Subject-filtered day2 query must NOT restart session at 00:01 (preceded by 23:59)
    // and must NOT restart session at 02:00 (continuous listening via Bridge Band).
    let subj_day2 = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("solo artist".into())),
                    from_date: Some("2026-08-21".into()),
                    to_date: Some("2026-08-21".into()),
                    time_of_week: None,
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(subj_day2.plays.len(), 3);
    assert!(
        !subj_day2.plays[0].session_start,
        "00:01 continues 23:59 session across midnight even under subject + date filter"
    );
    assert!(
        subj_day2.plays[1].session_start,
        "00:50 is 49 minutes after 00:01 and starts a new session"
    );
    assert_eq!(
        subj_day2.plays[1].session_start_play_id,
        Some(subj_day2.plays[1].play.play_id),
        "session start play names itself as sessionStartPlayId"
    );
    assert!(
        !subj_day2.plays[2].session_start,
        "02:00 continues the 00:50..01:30 whole-timeline session"
    );
    assert_eq!(
        subj_day2.plays[2].session_start_play_id,
        Some(subj_day2.plays[1].play.play_id),
        "02:00 inherits the 00:50 sessionStartPlayId through the excluded 01:15/01:30 plays"
    );

    // Filtered `timeOfWeek` excluding hour 1 (`from_hour: 2, to_hour: 0`):
    // Page A holds [00:01, 00:50, 02:00]; Page B starts at `after = 00:50` -> [02:00].
    // `02:00` must get `sessionStart == false` and the same `sessionStartPlayId` on BOTH pages!
    let when_excl_h1 = Some(TimeOfWeek {
        weekdays: None,
        from_hour: Some(2),
        to_hour: Some(0),
    });
    let page_a = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-08-21".into()),
                    to_date: Some("2026-08-21".into()),
                    time_of_week: when_excl_h1.clone(),
                    subject: None,
                }),
                limit: Some(10),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(page_a.plays.len(), 3);
    assert!(
        !page_a.plays[2].session_start,
        "02:00 on Page A must be sessionStart=false"
    );
    assert_eq!(
        page_a.plays[2].session_start_play_id,
        Some(page_a.plays[1].play.play_id),
        "02:00 on Page A keeps 00:50 as sessionStartPlayId"
    );

    let cursor_0050 = ritornel_contract::PlayCursor {
        played_at_ms: page_a.plays[1].play.at_ms,
        play_id: page_a.plays[1].play.play_id.into(),
    };
    let page_b = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-08-21".into()),
                    to_date: Some("2026-08-21".into()),
                    time_of_week: when_excl_h1,
                    subject: None,
                }),
                after: Some(cursor_0050),
                limit: Some(10),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(page_b.plays.len(), 1);
    assert!(
        !page_b.plays[0].session_start,
        "02:00 on Page B must match Page A (sessionStart=false)"
    );
    assert_eq!(
        page_b.plays[0].session_start_play_id,
        Some(page_a.plays[1].play.play_id),
        "02:00 on Page B keeps the same sessionStartPlayId across cursor boundaries"
    );
}

#[test]
fn history_plays_around_paginates_across_undated_and_dated_plays() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    let aug10 = ritornel_domain::history::start_of_day_ms(20260810, "UTC").unwrap() + 12 * HOUR;
    rig.ingest(&batch(
        vec![scrobble(aug10, "Dated Act", None, "Dated Track", 1)],
        aug10 - DAY,
        NOW,
    ));
    let undated_id: Id = rig
        .library
        .write(
            WriteRequest {
                method: "test.insert_undated_play",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let rev = write.rev();
                let lid: i64 = c.query_row(
                    "SELECT id FROM listener WHERE public_uuid = ?1",
                    [listener.as_bytes().as_slice()],
                    |r| r.get(0),
                )?;
                let pu = Id::from_bytes([0x61; 16]);
                c.execute(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, event_at_ms, clock_basis, time_anchor,
                        zone_basis, calendar_basis, evidence_class, outcome, counts,
                        count_basis, play_rule_version, grouper_version, excluded, is_ours, rev)
                     VALUES (?1, ?2, NULL, 'none', 'start', 'none', 'none', 'observed',
                             'listened', 1, 'source_verdict', 1, 1, 0, 0, ?3)",
                    (pu.as_bytes().as_slice(), lid, rev),
                )?;
                Ok(serde_json::to_string(&pu)?)
            },
        )
        .map(|w| serde_json::from_str::<Id>(&w.result_json).unwrap())
        .unwrap();

    let dated_id = history
        .history_plays(listener, HistoryPlaysParams::default(), TODAY)
        .unwrap()
        .plays
        .into_iter()
        .find(|e| e.play.at_ms.is_some())
        .unwrap()
        .play
        .play_id;

    // Centering on the undated play finds the dated play newer than it.
    let around_undated = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                around_play_id: Some(undated_id.into()),
                limit: Some(5),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(around_undated.plays.len(), 2);
    assert_eq!(around_undated.plays[0].play.play_id, undated_id);
    assert_eq!(around_undated.plays[1].play.play_id, dated_id);
    assert!(around_undated.plays[0].session_start);
    assert_eq!(
        around_undated.plays[0].session_start_play_id,
        Some(undated_id)
    );
    assert!(!around_undated.plays[0].first_song_play);
    assert!(!around_undated.plays[0].first_artist_play);

    let around_undated_one = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                around_play_id: Some(undated_id.into()),
                limit: Some(1),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(around_undated_one.plays.len(), 1);
    assert!(around_undated_one.older.is_none());
    assert!(around_undated_one.newer.is_some());

    // Centering on the dated play finds the undated play older than it.
    let around_dated = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                around_play_id: Some(dated_id.into()),
                limit: Some(5),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(around_dated.plays.len(), 2);
    assert_eq!(around_dated.plays[0].play.play_id, undated_id);
    assert_eq!(around_dated.plays[1].play.play_id, dated_id);

    let around_dated_one = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                around_play_id: Some(dated_id.into()),
                limit: Some(1),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(around_dated_one.plays.len(), 1);
    assert!(around_dated_one.older.is_some());
    assert!(around_dated_one.newer.is_none());
}

#[test]
fn unbound_song_drilldown_matches_primary_artist_only() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    let aug15 = ritornel_domain::history::start_of_day_ms(20260815, "UTC").unwrap() + 12 * HOUR;
    // Two unbound plays with identical title "Shared Song":
    //   1) Duet credited Alpha (primary) then Beta (secondary)
    //   2) Solo credited Beta (primary)
    rig.ingest(&batch(
        vec![
            scrobble(aug15, "Alpha", None, "Shared Song", 1),
            scrobble(aug15 + HOUR, "Beta", None, "Shared Song", 2),
        ],
        aug15 - DAY,
        NOW,
    ));

    // Attach Beta as secondary artist on Alpha's play so it is an unbound duet
    // (Alpha primary, Beta secondary).
    rig.library
        .write(
            WriteRequest {
                method: "test.add_secondary_artist",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let rev = write.rev();
                let lid: i64 = c.query_row(
                    "SELECT id FROM listener WHERE public_uuid = ?1",
                    [listener.as_bytes().as_slice()],
                    |r| r.get(0),
                )?;
                let alpha_pe: i64 = c.query_row(
                    "SELECT pa.play_event_id FROM play_event_artist pa
                     JOIN heard_artist h ON h.id = pa.heard_artist_id
                     WHERE h.name_key = 'alpha'",
                    [],
                    |r| r.get(0),
                )?;
                let beta_ha: i64 = c.query_row(
                    "SELECT id FROM heard_artist WHERE name_key = 'beta'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted,
                        local_date_ymd, event_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1, 20260815, ?4, ?5)",
                    (beta_ha, alpha_pe, lid, aug15, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // `history.songs` ranks Alpha's duet and Beta's solo as two distinct 1-play songs.
    let songs = history
        .heard_songs(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert_eq!(songs.total, 2);
    assert!(songs.songs.iter().all(|s| s.heard.plays == 1));

    // Opening Beta's song in `history.span` and `history.plays` must return ONLY
    // Beta's solo (1 play), never Alpha's duet where Beta is secondary.
    let beta_song = HistorySubject::song_keys("beta".into(), "shared song".into());
    let span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(beta_song.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(span.plays, 1, "Beta song span must exclude Alpha+Beta duet");

    let plays = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    subject: Some(beta_song),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(
        plays.plays.len(),
        1,
        "Beta song plays must exclude Alpha+Beta duet"
    );
}

#[test]
fn unbound_song_drilldown_reopens_under_namesake_library_artists() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    let aug16 = ritornel_domain::history::start_of_day_ms(20260816, "UTC").unwrap() + 12 * HOUR;
    rig.ingest(&batch(
        vec![scrobble(aug16, "Echo Twin", None, "Signal Ridge", 1)],
        aug16 - DAY,
        NOW,
    ));

    // Insert two namesake library artists both named "Echo Twin", and link the
    // unbound play to the first library artist's `heard_artist` row.
    rig.library
        .write(
            WriteRequest {
                method: "test.namesake_artists",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let rev = write.rev();
                let mut rows = Vec::new();
                for byte in [0x91_u8, 0x92_u8] {
                    let id = Id::from_bytes([byte; 16]);
                    c.execute(
                        "INSERT INTO entity (kind, public_uuid, rev) VALUES ('artist', ?1, ?2)",
                        (id.as_bytes().as_slice(), rev),
                    )?;
                    let aid = c.last_insert_rowid();
                    c.execute(
                        "INSERT INTO artist (id, public_uuid, display_name, rev)
                         VALUES (?1, ?2, 'Echo Twin', ?3)",
                        (aid, id.as_bytes().as_slice(), rev),
                    )?;
                    c.execute(
                        "INSERT INTO heard_artist (artist_id, rev) VALUES (?1, ?2)",
                        (aid, rev),
                    )?;
                    rows.push(c.last_insert_rowid());
                }
                c.execute(
                    "UPDATE play_event_artist SET heard_artist_id = ?1",
                    [rows[0]],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let songs = history
        .heard_songs(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert_eq!(songs.total, 1);
    let subject = songs.songs[0].subject.clone();
    let span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(subject.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(span.plays, 1);

    let plays = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    subject: Some(subject),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(plays.plays.len(), 1);
}

#[test]
fn emitted_subjects_round_trip_verbatim_across_all_history_reads() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(4);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    // Seed plays for both library tracks (bound) and unowned scrobbles (unbound).
    let lib_tracks: Vec<(String, String, String)> = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT ac.display_text, rel.display_title, ta.display_title
                 FROM track ta
                 JOIN release rel ON rel.id = ta.release_id
                 JOIN artist_credit ac
                   ON ac.id = coalesce(ta.display_artist_credit_id, rel.display_artist_credit_id)
                 WHERE ta.listed = 1
                 ORDER BY ta.id
                 LIMIT 3",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?;
            Ok(rows)
        })
        .unwrap();
    assert!(lib_tracks.len() >= 2);

    let base = ritornel_domain::history::start_of_day_ms(20260710, "UTC").unwrap() + 14 * HOUR;
    let mut records = Vec::new();
    for (idx, (artist, album, title)) in lib_tracks.iter().enumerate() {
        records.push(scrobble(
            base + (idx as i64) * 5 * MINUTE,
            artist,
            Some(album),
            title,
            idx as u64 + 1,
        ));
    }
    records.push(scrobble(
        base + 30 * MINUTE,
        "Unowned Trio",
        Some("Paper Boat"),
        "Driftwood",
        10,
    ));
    records.push(scrobble(
        base + 35 * MINUTE,
        "Unowned Trio",
        Some("Paper Boat"),
        "Harbor Bell",
        11,
    ));
    let _ = history
        .ingest(Observations::Imports {
            account,
            batch: &Batch {
                records,
                span: Span {
                    from_ms: base - HOUR,
                    to_ms: base + 2 * HOUR,
                },
                cursor: "{}".into(),
            },
            full: false,
        })
        .unwrap();

    let assert_canonical = |subject: &HistorySubject| match subject {
        HistorySubject::Artist { artist_id, key } => {
            assert_ne!(
                artist_id.is_some(),
                key.is_some(),
                "artist subject must set exactly one of artistId/key: {subject:?}"
            );
        }
        HistorySubject::Album {
            album,
            artist_key,
            key,
        } => {
            let has_keys = artist_key.is_some() && key.is_some();
            assert_ne!(
                album.is_some(),
                has_keys,
                "album subject must set ref OR (artistKey, key): {subject:?}"
            );
            assert_eq!(artist_key.is_some(), key.is_some(), "{subject:?}");
        }
        HistorySubject::Song {
            recording_id,
            artist_key,
            title_key,
        } => {
            let has_keys = artist_key.is_some() && title_key.is_some();
            assert_ne!(
                recording_id.is_some(),
                has_keys,
                "song subject must set recordingId OR (artistKey, titleKey): {subject:?}"
            );
            assert_eq!(artist_key.is_some(), title_key.is_some(), "{subject:?}");
        }
    };

    let mut emitted: Vec<HistorySubject> = Vec::new();
    let artists = history
        .heard_artists(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert!(!artists.artists.is_empty());
    for a in &artists.artists {
        let s = a.subject.clone().expect("v20 artist subject");
        assert_canonical(&s);
        emitted.push(s);
    }

    let albums = history
        .heard_albums(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert!(!albums.albums.is_empty());
    for a in &albums.albums {
        let s = a.subject.clone().expect("v20 album subject");
        assert_canonical(&s);
        emitted.push(s);
        if let Some(artist) = &a.artist_subject {
            assert_canonical(artist);
            emitted.push(artist.clone());
        }
    }

    let songs = history
        .heard_songs(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert!(!songs.songs.is_empty());
    for s in &songs.songs {
        assert_canonical(&s.subject);
        emitted.push(s.subject.clone());
        if let Some(artist) = &s.artist_subject {
            assert_canonical(artist);
            emitted.push(artist.clone());
        }
        for alb in &s.albums {
            assert_canonical(&alb.subject);
            emitted.push(alb.subject.clone());
        }
    }

    // Also collect subjects emitted by per-bucket `history.span` top items
    // and whole-session `history.plays` (`context: "sessions"` / `sessionStartPlayId`).
    for kind in [
        SpanTopKind::Artists,
        SpanTopKind::Albums,
        SpanTopKind::Songs,
    ] {
        let top_span = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: None,
                    by: SpanGranularity::Year,
                    top: Some(SpanTopParams {
                        kind,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        for b in &top_span.buckets {
            for item in b.top.as_deref().unwrap_or_default() {
                assert_canonical(&item.subject);
                emitted.push(item.subject.clone());
                if let Some(artist) = &item.artist_subject {
                    assert_canonical(artist);
                    emitted.push(artist.clone());
                }
            }
        }
    }

    // Round-trip every emitted subject through JSON into HistoryScope and every History read.
    for subject in &emitted {
        let wire = serde_json::to_value(HistoryScope {
            subject: Some(subject.clone()),
            ..HistoryScope::default()
        })
        .unwrap();
        let scope: HistoryScope = serde_json::from_value(wire).unwrap();

        let span_layers = match subject {
            HistorySubject::Artist { .. } => Some(SpanLayers::Albums),
            HistorySubject::Album { .. } => Some(SpanLayers::Songs),
            HistorySubject::Song { .. } => None,
        };
        let span = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(scope.clone()),
                    by: SpanGranularity::Month,
                    top: None,
                    layers: span_layers,
                },
                TODAY,
            )
            .unwrap();
        assert!(span.plays > 0, "empty span for {subject:?}");
        for item in &span.series {
            let item_subject = item
                .subject
                .as_ref()
                .expect("subject span series carries subject");
            assert_canonical(item_subject);
            let sub_span = history
                .history_span(
                    listener,
                    HistorySpanParams {
                        scope: Some(HistoryScope {
                            subject: Some(item_subject.clone()),
                            ..HistoryScope::default()
                        }),
                        by: SpanGranularity::Month,
                        top: None,
                        layers: None,
                    },
                    TODAY,
                )
                .unwrap();
            assert!(sub_span.plays > 0, "empty sub-span for {:?}", item.subject);
        }

        let plays = history
            .history_plays(
                listener,
                HistoryPlaysParams {
                    scope: Some(scope.clone()),
                    ..HistoryPlaysParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert!(!plays.plays.is_empty(), "empty plays for {subject:?}");

        let sessions = history
            .history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(scope.clone()),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert!(
            !sessions.sessions.is_empty(),
            "empty sessions for {subject:?}"
        );
        for s in &sessions.sessions {
            for p in &s.plays {
                for sub in [
                    p.play.play.song_subject.as_ref(),
                    p.play.play.artist_subject.as_ref(),
                    p.play.play.album_subject.as_ref(),
                ]
                .into_iter()
                .flatten()
                {
                    assert_canonical(sub);
                }
            }
        }
        let open_id = sessions.sessions[0]
            .plays
            .last()
            .expect("session play")
            .play
            .play
            .play_id
            .into();
        let opened = history
            .history_session(
                listener,
                HistorySessionParams {
                    play_id: Some(open_id),
                    subject: scope.subject.clone(),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert!(!opened.plays.is_empty());
        for p in &opened.plays {
            for sub in [
                p.play.play.song_subject.as_ref(),
                p.play.play.artist_subject.as_ref(),
                p.play.play.album_subject.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                assert_canonical(sub);
            }
        }

        let list_params = HeardListParams {
            scope: Some(scope),
            ..HeardListParams::default()
        };
        assert!(
            history
                .heard_artists(listener, list_params.clone(), TODAY)
                .unwrap()
                .total
                > 0,
            "empty artists for {subject:?}"
        );
        assert!(
            history
                .heard_albums(listener, list_params.clone(), TODAY)
                .unwrap()
                .total
                > 0,
            "empty albums for {subject:?}"
        );
        assert!(
            history
                .heard_songs(listener, list_params, TODAY)
                .unwrap()
                .total
                > 0,
            "empty songs for {subject:?}"
        );
    }

    // Verify album-scoped `history.songs` narrows to only that album's tracks.
    let paper_boat_songs = history
        .heard_songs(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::album_keys(
                        "unowned trio".into(),
                        "paper boat".into(),
                    )),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let titles: Vec<&str> = paper_boat_songs
        .songs
        .iter()
        .map(|s| s.title.as_str())
        .collect();
    assert_eq!(titles, ["Driftwood", "Harbor Bell"]);
}

#[test]
fn history_reads_emit_artwork_stored_colors_and_played_track_subjects_without_decoding() {
    use crate::invent::testing::library_drawing;
    use ritornel_contract::DominantColor;

    let drawn = library_drawing(4);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    // Pick two distinct library artists (each with a listed release & cover image).
    let picked: Vec<(i64, String, String, String, i64, [u8; 16])> = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT a.id, ac.display_text, rel.display_title, ta.display_title,
                        img.id, img.public_uuid
                 FROM track ta
                 JOIN release rel ON rel.id = ta.release_id AND rel.listed = 1
                 JOIN image img ON img.id = rel.display_image_id
                 JOIN artist_credit ac ON ac.id = rel.display_artist_credit_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id = rel.display_artist_credit_id AND acn.position = 0
                 JOIN artist a ON a.id = acn.artist_id
                 GROUP BY a.id
                 ORDER BY a.id
                 LIMIT 2",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })?
                .collect::<Result<_, _>>()?;
            Ok(rows)
        })
        .unwrap();
    assert_eq!(picked.len(), 2);
    let (artist1_row, artist1_name, album1_name, song1_name, img1_row, img1_uuid) = &picked[0];
    let (_artist2_row, artist2_name, album2_name, song2_name, img2_row, img2_uuid) = &picked[1];
    let (a1_id, i1_id, i2_id) = (*artist1_row, *img1_row, *img2_row);
    assert_ne!(i1_id, i2_id);

    // Give artist1 a portrait with a stored dominant_color, and leave img2_row
    // unmeasured (`dominant_color IS NULL`) to prove History reads never decode.
    let portrait_uuid = [0xAB_u8; 16];
    let packed_portrait_color: i64 = (210 << 8) | 65;
    let packed_cover1_color: i64 = (45 << 8) | 80;
    library
        .write(
            WriteRequest {
                method: "test.seed_artwork",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                let c = write.connection();
                c.execute(
                    "UPDATE image SET dominant_color = ?1 WHERE id = ?2",
                    (packed_cover1_color, i1_id),
                )?;
                c.execute(
                    "UPDATE image SET dominant_color = NULL WHERE id = ?1",
                    [i2_id],
                )?;
                c.execute(
                    "INSERT INTO image
                       (public_uuid, content_hash, dominant_color, mime_type, size_bytes, rev)
                     VALUES (?1, randomblob(32), ?2, 'image/jpeg', 128, 1)",
                    (&portrait_uuid[..], packed_portrait_color),
                )?;
                let portrait_img_id = c.last_insert_rowid();
                let folder_id: i64 =
                    c.query_row("SELECT id FROM source LIMIT 1", [], |r| r.get(0))?;
                c.execute(
                    "INSERT INTO artist_image
                       (artist_id, kind, image_id, folder_id, path, matched_by, rev)
                     VALUES (?1, 'portrait', ?2, ?3, 'portrait.jpg', 'name', 1)",
                    (a1_id, portrait_img_id, folder_id),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let base = ritornel_domain::history::start_of_day_ms(20260712, "UTC").unwrap() + 12 * HOUR;
    let records = vec![
        scrobble(base, artist1_name, Some(album1_name), song1_name, 1),
        scrobble(
            base + 4 * MINUTE,
            artist2_name,
            Some(album2_name),
            song2_name,
            2,
        ),
        scrobble(
            base + 8 * MINUTE,
            "Unowned Band",
            Some("Lost Tape"),
            "Ghost Track",
            3,
        ),
    ];
    history
        .ingest(Observations::Imports {
            account,
            batch: &Batch {
                records,
                span: Span {
                    from_ms: base,
                    to_ms: base + HOUR,
                },
                cursor: "{}".to_owned(),
            },
            full: false,
        })
        .unwrap();

    // 1. Artists: artist1 gets its portrait + stored color; artist2 falls back
    //    to its cover (`portrait: Some(false)`) with unmeasured color (`None`);
    //    unbound artist gets no image or portrait flag.
    let artists = history
        .heard_artists(listener, HeardListParams::default(), TODAY)
        .unwrap();
    let a1 = artists
        .artists
        .iter()
        .find(|a| a.name == *artist1_name)
        .unwrap();
    assert_eq!(a1.image_id, Some(Id::from_bytes(portrait_uuid).into()));
    assert_eq!(a1.portrait, Some(true));
    assert_eq!(
        a1.dominant_color,
        Some(DominantColor {
            hue: 210,
            saturation: 65,
        })
    );
    let a2 = artists
        .artists
        .iter()
        .find(|a| a.name == *artist2_name)
        .unwrap();
    assert_eq!(a2.image_id, Some(Id::from_bytes(*img2_uuid).into()));
    assert_eq!(a2.portrait, Some(false));
    assert_eq!(a2.dominant_color, None);
    let a_unbound = artists
        .artists
        .iter()
        .find(|a| a.name == "Unowned Band")
        .unwrap();
    assert_eq!(a_unbound.image_id, None);
    assert_eq!(a_unbound.portrait, None);
    assert_eq!(a_unbound.dominant_color, None);

    // 2. Albums, songs, and span series carry cover art & stored colors.
    let albums = history
        .heard_albums(listener, HeardListParams::default(), TODAY)
        .unwrap();
    let alb1 = albums
        .albums
        .iter()
        .find(|a| a.name == *album1_name)
        .unwrap();
    assert_eq!(alb1.image_id, Some(Id::from_bytes(*img1_uuid).into()));
    assert_eq!(
        alb1.dominant_color,
        Some(DominantColor {
            hue: 45,
            saturation: 80,
        })
    );
    let alb2 = albums
        .albums
        .iter()
        .find(|a| a.name == *album2_name)
        .unwrap();
    assert_eq!(alb2.image_id, Some(Id::from_bytes(*img2_uuid).into()));
    assert_eq!(alb2.dominant_color, None);

    let songs = history
        .heard_songs(listener, HeardListParams::default(), TODAY)
        .unwrap();
    let s1 = songs.songs.iter().find(|s| s.title == *song1_name).unwrap();
    assert_eq!(s1.image_id, Some(Id::from_bytes(*img1_uuid).into()));
    assert_eq!(
        s1.dominant_color,
        Some(DominantColor {
            hue: 45,
            saturation: 80,
        })
    );
    assert_eq!(
        s1.albums[0].image_id,
        Some(Id::from_bytes(*img1_uuid).into())
    );

    let artist_span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: a1.subject.clone(),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: None,
                layers: Some(SpanLayers::Albums),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(
        artist_span.series[0].image_id,
        Some(Id::from_bytes(*img1_uuid).into())
    );
    assert_eq!(
        artist_span.series[0].dominant_color,
        Some(DominantColor {
            hue: 45,
            saturation: 80,
        })
    );

    let album_span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: alb1.subject.clone(),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: None,
                layers: Some(SpanLayers::Songs),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(
        album_span.series[0].image_id,
        Some(Id::from_bytes(*img1_uuid).into())
    );
    assert_eq!(
        album_span.series[0].dominant_color,
        Some(DominantColor {
            hue: 45,
            saturation: 80,
        })
    );

    // 3. `history.plays` and `history.recent` carry subjects, cover art, stored
    //    colors, and preserve chronological order through batched hydration.
    let plays = history
        .history_plays(listener, HistoryPlaysParams::default(), TODAY)
        .unwrap();
    assert_eq!(plays.plays.len(), 3);
    assert_eq!(
        plays.plays[0].play.title.as_deref(),
        Some(song1_name.as_str())
    );
    assert_eq!(
        plays.plays[1].play.title.as_deref(),
        Some(song2_name.as_str())
    );
    assert_eq!(plays.plays[2].play.title.as_deref(), Some("Ghost Track"));
    assert_eq!(
        plays.plays[0].play.image_id,
        Some(Id::from_bytes(*img1_uuid).into())
    );
    assert_eq!(
        plays.plays[0].play.dominant_color,
        Some(DominantColor {
            hue: 45,
            saturation: 80,
        })
    );
    assert_eq!(
        plays.plays[1].play.image_id,
        Some(Id::from_bytes(*img2_uuid).into())
    );
    assert_eq!(plays.plays[1].play.dominant_color, None);
    assert_eq!(plays.plays[2].play.image_id, None);
    assert_eq!(plays.plays[2].play.dominant_color, None);

    // Every emitted PlayRow subject round-trips verbatim into `history.plays`.
    for entry in &plays.plays {
        let row = &entry.play;
        for subject in [
            row.song_subject.clone(),
            row.artist_subject.clone(),
            row.album_subject.clone(),
        ]
        .into_iter()
        .flatten()
        {
            let round = history
                .history_plays(
                    listener,
                    HistoryPlaysParams {
                        scope: Some(HistoryScope {
                            subject: Some(subject.clone()),
                            ..HistoryScope::default()
                        }),
                        ..HistoryPlaysParams::default()
                    },
                    TODAY,
                )
                .unwrap();
            assert!(
                round.plays.iter().any(|e| e.play.play_id == row.play_id),
                "emitted PlayedTrack subject {subject:?} did not find its play"
            );
        }
    }

    // Confirm `img2_row`'s dominant_color remained untouched (`NULL`) — no decoding.
    let still_null: Option<i64> = library
        .read(move |c| {
            Ok(c.query_row(
                "SELECT dominant_color FROM image WHERE id = ?1",
                [i2_id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(still_null, None);
}

#[test]
fn history_span_supports_year_hour_and_bucket_days() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    // America/New_York (EDT = UTC-4 in July, EST = UTC-5 in December) so local
    // hour of day differs from UTC hour.
    set_zone(&rig.library, listener, "America/New_York");

    let jul1_ny = ritornel_domain::history::start_of_day_ms(20250701, "America/New_York").unwrap();
    let jul2_ny = ritornel_domain::history::start_of_day_ms(20250702, "America/New_York").unwrap();
    let dec15_ny = ritornel_domain::history::start_of_day_ms(20260115, "America/New_York").unwrap();

    rig.ingest(&batch(
        vec![
            // 2025-07-01 at 09:05 & 09:30 local (2 plays, 1 day in hour 09)
            scrobble(jul1_ny + 9 * HOUR + 5 * MINUTE, "North", None, "A", 1),
            scrobble(jul1_ny + 9 * HOUR + 30 * MINUTE, "North", None, "B", 2),
            // 2025-07-02 at 09:15 local (1 play -> hour 09 now has 3 plays across 2 days)
            scrobble(jul2_ny + 9 * HOUR + 15 * MINUTE, "North", None, "A", 3),
            // 2026-01-15 at 22:10 local (1 play, 1 day in hour 22 and year 2026)
            scrobble(dec15_ny + 22 * HOUR + 10 * MINUTE, "North", None, "C", 4),
        ],
        jul1_ny - DAY,
        NOW,
    ));

    let by_year = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Year,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let years: Vec<(&str, u64, u64)> = by_year
        .buckets
        .iter()
        .map(|b| (b.period.as_str(), b.plays, b.days))
        .collect();
    assert_eq!(years, [("2025", 3, 2), ("2026", 1, 1)]);

    let by_month = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Month,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let months: Vec<(&str, u64, u64)> = by_month
        .buckets
        .iter()
        .map(|b| (b.period.as_str(), b.plays, b.days))
        .collect();
    assert_eq!(months, [("2025-07", 3, 2), ("2026-01", 1, 1)]);

    let by_day = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-07-01".into()),
                    to_date: Some("2026-06-30".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Day,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert!(by_day.buckets.iter().all(|b| b.days == 1));

    let by_hour = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Hour,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let hours: Vec<(&str, u64, u64)> = by_hour
        .buckets
        .iter()
        .map(|b| (b.period.as_str(), b.plays, b.days))
        .collect();
    assert_eq!(hours, [("09", 3, 2), ("22", 1, 1)]);
}

#[test]
fn first_ever_marks_handle_duets_uncounted_undated_bounds_zoneless_and_ties() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(2);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    // Grab two bound library tracks by distinct artists.
    let lib_tracks: Vec<(String, String, String)> = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT ac.display_text, rel.display_title, ta.display_title
                 FROM track ta
                 JOIN release rel ON rel.id = ta.release_id AND rel.listed = 1
                 JOIN artist_credit ac ON ac.id = rel.display_artist_credit_id
                 GROUP BY rel.display_artist_credit_id
                 ORDER BY ta.id
                 LIMIT 2",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?;
            Ok(rows)
        })
        .unwrap();
    assert_eq!(lib_tracks.len(), 2);
    let (bound_a1, bound_alb1, bound_s1) = &lib_tracks[0];
    let (bound_a2, bound_alb2, bound_s2) = &lib_tracks[1];

    let day1 = ritornel_domain::history::start_of_day_ms(20250501, "UTC").unwrap() + 10 * HOUR;
    let day2 = day1 + DAY;
    let day3 = day2 + DAY;

    let records = vec![
        // Bound artist 1: two plays of bound_s1 (first gets both marks, second gets neither).
        scrobble(day1, bound_a1, Some(bound_alb1), bound_s1, 1),
        scrobble(day2, bound_a1, Some(bound_alb1), bound_s1, 2),
        // Bound artist 2: played at day2; we will add an undated play with
        // `not_before_ms = day3` (>= day2) which MUST NOT suppress day2's marks.
        scrobble(day2 + HOUR, bound_a2, Some(bound_alb2), bound_s2, 3),
        // Unbound artist "Solo": song "One" at day1, song "Two" at day2,
        // song "One" again at day3.
        scrobble(day1 + 5 * MINUTE, "Solo", None, "One", 4),
        scrobble(day2 + 5 * MINUTE, "Solo", None, "Two", 5),
        scrobble(day3 + 5 * MINUTE, "Solo", None, "One", 6),
        // Exact-ms tie for unbound artist "Twins", song "Echo" at day1 + 10m:
        // only ONE of the two plays (lower public_uuid) gets the marks!
        scrobble(day1 + 10 * MINUTE, "Twins", None, "Echo", 7),
        scrobble(day1 + 10 * MINUTE, "Twins", None, "Echo", 8),
        // Unbound artist "BlockedByUndated": played at day2, then we insert an
        // undated counted play with `not_before_ms = NULL` -> suppresses marks!
        scrobble(day2 + 10 * MINUTE, "BlockedByUndated", None, "Mystery", 9),
        // Duet: primary "Lead" + secondary "Guest" at day1 + 20m, then a second
        // duet "Lead" + brand-new secondary "NewGuest" at day2 + 15m (Lead was
        // already heard, so firstArtistPlay=false even though NewGuest is new),
        // then "Guest" solo at day2 + 20m (Guest's FIRST lead credit ->
        // firstArtistPlay=true), then "Guest" solo again at day3 + 20m
        // (firstArtistPlay=false).
        scrobble(day1 + 20 * MINUTE, "Lead", None, "Collab", 10),
        scrobble(day2 + 15 * MINUTE, "Lead", None, "Collab Two", 16),
        scrobble(day2 + 20 * MINUTE, "Guest", None, "Guest Solo", 11),
        scrobble(day3 + 20 * MINUTE, "Guest", None, "Guest Solo 2", 17),
        // Uncounted skip before counted play: skip at day1 + 30m (we flip counts=0),
        // counted play at day2 + 30m -> counted play MUST still get both marks!
        scrobble(day1 + 30 * MINUTE, "SkipFirst", None, "Retry", 12),
        scrobble(day2 + 30 * MINUTE, "SkipFirst", None, "Retry", 13),
        // Zoneless earlier play before dated play: at day1 + 40m (we clear local_date_ymd),
        // dated play at day2 + 40m -> earlier zoneless play MUST suppress marks!
        scrobble(day1 + 40 * MINUTE, "ZonelessFirst", None, "Drift", 14),
        scrobble(day2 + 40 * MINUTE, "ZonelessFirst", None, "Drift", 15),
    ];
    history
        .ingest(Observations::Imports {
            account,
            batch: &Batch {
                records,
                span: Span {
                    from_ms: day1 - DAY,
                    to_ms: day3 + DAY,
                },
                cursor: "{}".to_owned(),
            },
            full: false,
        })
        .unwrap();

    // Wire up the special DB cases (secondary duet credit, uncounted skip,
    // zoneless earlier play, undated play with not_before_ms >= day2, undated
    // play with not_before_ms IS NULL).
    let day1_skip_at = day1 + 30 * MINUTE;
    let day1_zoneless_at = day1 + 40 * MINUTE;
    let day1_collab_at = day1 + 20 * MINUTE;
    let day2_collab2_at = day2 + 15 * MINUTE;
    let day2_bound2_at = day2 + HOUR;
    let day2_blocked_at = day2 + 10 * MINUTE;
    library
        .write(
            WriteRequest {
                method: "test.first_marks_setup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let rev = write.rev();
                let lid: i64 = c.query_row(
                    "SELECT id FROM listener WHERE public_uuid = ?1",
                    [listener.as_bytes().as_slice()],
                    |r| r.get(0),
                )?;

                // 1) Attach "Guest" as secondary artist on "Collab".
                let collab_pe: i64 = c.query_row(
                    "SELECT id FROM play_event WHERE event_at_ms = ?1",
                    [day1_collab_at],
                    |r| r.get(0),
                )?;
                let guest_ha: i64 = c.query_row(
                    "SELECT id FROM heard_artist WHERE name_key = 'guest'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted,
                        local_date_ymd, event_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1, 20250501, ?4, ?5)",
                    (guest_ha, collab_pe, lid, day1_collab_at, rev),
                )?;
                // 1b) Attach brand-new "NewGuest" as secondary artist on "Collab Two"
                //     (where primary "Lead" was already heard on day1).
                let collab2_pe: i64 = c.query_row(
                    "SELECT id FROM play_event WHERE event_at_ms = ?1",
                    [day2_collab2_at],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO heard_artist (name_key, name, rev)
                     VALUES ('newguest', 'NewGuest', ?1)",
                    [rev],
                )?;
                let new_guest_ha = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted,
                        local_date_ymd, event_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1, 20250502, ?4, ?5)",
                    (new_guest_ha, collab2_pe, lid, day2_collab2_at, rev),
                )?;

                // 2) Mark "SkipFirst" day1 play uncounted (`counts = 0`).
                let skip_pe: i64 = c.query_row(
                    "SELECT id FROM play_event WHERE event_at_ms = ?1",
                    [day1_skip_at],
                    |r| r.get(0),
                )?;
                c.execute(
                    "UPDATE play_event SET counts = 0, outcome = 'skipped' WHERE id = ?1",
                    [skip_pe],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET counted = 0 WHERE play_event_id = ?1",
                    [skip_pe],
                )?;

                // 3) Clear `local_date_ymd` on "ZonelessFirst" day1 play.
                let zoneless_pe: i64 = c.query_row(
                    "SELECT id FROM play_event WHERE event_at_ms = ?1",
                    [day1_zoneless_at],
                    |r| r.get(0),
                )?;
                c.execute(
                    "UPDATE play_event SET local_date_ymd = NULL, zone_basis = 'none',
                                           calendar_basis = 'none'
                     WHERE id = ?1",
                    [zoneless_pe],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET local_date_ymd = NULL WHERE play_event_id = ?1",
                    [zoneless_pe],
                )?;

                // 4) Insert an undated counted play of bound_s2 with
                //    `not_before_ms = day3` (>= day2_bound2_at): must NOT block!
                let (b2_rec, b2_ha): (i64, i64) = c.query_row(
                    "SELECT pe.recording_id, pa.heard_artist_id
                     FROM play_event pe
                     JOIN play_event_artist pa ON pa.play_event_id = pe.id
                     WHERE pe.event_at_ms = ?1
                     LIMIT 1",
                    [day2_bound2_at],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                c.execute(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, recording_id, event_at_ms, not_before_ms,
                        time_anchor, clock_basis, zone_basis, calendar_basis, evidence_class,
                        outcome, counts, count_basis, play_rule_version, grouper_version,
                        excluded, is_ours, rev)
                     VALUES (?1, ?2, ?3, NULL, ?4, 'none', 'none', 'none', 'none', 'observed',
                             'listened', 1, 'source_verdict', 2, 7, 0, 1, ?5)",
                    (&[0xD1_u8; 16][..], lid, b2_rec, day3, rev),
                )?;
                let b2_undated_pe = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted,
                        local_date_ymd, event_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1, NULL, NULL, ?4)",
                    (b2_ha, b2_undated_pe, lid, rev),
                )?;

                // 5) Insert an undated counted play of "BlockedByUndated" / "Mystery"
                //    with `not_before_ms = NULL`: MUST suppress both marks!
                let (blk_src, blk_ha): (i64, i64) = c.query_row(
                    "SELECT pe.source_item_id, pa.heard_artist_id
                     FROM play_event pe
                     JOIN play_event_artist pa ON pa.play_event_id = pe.id
                     WHERE pe.event_at_ms = ?1
                     LIMIT 1",
                    [day2_blocked_at],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                c.execute(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, source_item_id, event_at_ms, not_before_ms,
                        time_anchor, clock_basis, zone_basis, calendar_basis, evidence_class,
                        outcome, counts, count_basis, play_rule_version, grouper_version,
                        excluded, is_ours, rev)
                     VALUES (?1, ?2, ?3, NULL, NULL, 'none', 'none', 'none', 'none', 'observed',
                             'listened', 1, 'source_verdict', 2, 7, 0, 1, ?4)",
                    (&[0xD2_u8; 16][..], lid, blk_src, rev),
                )?;
                let blk_undated_pe = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted,
                        local_date_ymd, event_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1, NULL, NULL, ?4)",
                    (blk_ha, blk_undated_pe, lid, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let page = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                limit: Some(50),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();

    let find = |title: &str, at: i64| {
        page.plays
            .iter()
            .find(|e| e.play.title.as_deref() == Some(title) && e.play.at_ms == Some(at))
            .unwrap_or_else(|| panic!("missing play {title} at {at}"))
    };

    // Bound artist 1: first gets both, second gets neither.
    let b1_first = find(bound_s1, day1);
    assert!((b1_first.first_song_play, b1_first.first_artist_play) == (true, true));
    let b1_second = find(bound_s1, day2);
    assert!((b1_second.first_song_play, b1_second.first_artist_play) == (false, false));

    // Bound artist 2: undated play with not_before_ms = day3 >= day2 does NOT suppress!
    let b2_first = find(bound_s2, day2_bound2_at);
    assert!((b2_first.first_song_play, b2_first.first_artist_play) == (true, true));

    // Unbound "Solo": One@day1 = (true, true), Two@day2 = (true, false), One@day3 = (false, false).
    let solo1 = find("One", day1 + 5 * MINUTE);
    assert!((solo1.first_song_play, solo1.first_artist_play) == (true, true));
    let solo2 = find("Two", day2 + 5 * MINUTE);
    assert!((solo2.first_song_play, solo2.first_artist_play) == (true, false));
    let solo3 = find("One", day3 + 5 * MINUTE);
    assert!((solo3.first_song_play, solo3.first_artist_play) == (false, false));

    // Exact-ms tie for "Twins"/"Echo": first in UUID order gets (true, true),
    // second gets (false, false).
    let twins: Vec<_> = page
        .plays
        .iter()
        .filter(|e| e.play.title.as_deref() == Some("Echo"))
        .collect();
    assert_eq!(twins.len(), 2);
    assert!((twins[0].first_song_play, twins[0].first_artist_play) == (true, true));
    assert!((twins[1].first_song_play, twins[1].first_artist_play) == (false, false));

    // Undated with not_before_ms = NULL suppresses both marks.
    let blocked = find("Mystery", day2_blocked_at);
    assert!((blocked.first_song_play, blocked.first_artist_play) == (false, false));

    // Duets & primary-artist-only rule on both sides:
    // - "Collab" (Lead + Guest): Lead's first lead play -> (true, true).
    // - "Collab Two" (Lead + brand-new NewGuest): Lead already led -> (true, false).
    // - "Guest Solo" (Guest lead): Guest's first lead play -> (true, true).
    // - "Guest Solo 2" (Guest lead again): Guest already led -> (true, false).
    let collab = find("Collab", day1_collab_at);
    assert!((collab.first_song_play, collab.first_artist_play) == (true, true));
    let collab2 = find("Collab Two", day2_collab2_at);
    assert!((collab2.first_song_play, collab2.first_artist_play) == (true, false));
    let guest_solo = find("Guest Solo", day2 + 20 * MINUTE);
    assert!((guest_solo.first_song_play, guest_solo.first_artist_play) == (true, true));
    let guest_solo2 = find("Guest Solo 2", day3 + 20 * MINUTE);
    assert!((guest_solo2.first_song_play, guest_solo2.first_artist_play) == (true, false));

    // Uncounted skip does not get marks and does not block subsequent counted play.
    let skip = find("Retry", day1_skip_at);
    assert!((skip.first_song_play, skip.first_artist_play) == (false, false));
    let retry_ok = find("Retry", day2 + 30 * MINUTE);
    assert!((retry_ok.first_song_play, retry_ok.first_artist_play) == (true, true));

    // Earlier zoneless timed play does not get marks AND suppresses later dated play's marks.
    let zoneless = find("Drift", day1_zoneless_at);
    assert!((zoneless.first_song_play, zoneless.first_artist_play) == (false, false));
    let drift_dated = find("Drift", day2 + 40 * MINUTE);
    assert!((drift_dated.first_song_play, drift_dated.first_artist_play) == (false, false));
}

#[test]
fn history_plays_whole_sessions_expand_clip_page_cross_midnight_and_open_in_one_call() {
    use std::sync::Arc;

    let clock = Arc::new(crate::testing::FixedClock::at(NOW));
    let entropy = Arc::new(crate::OsEntropy);
    let servers = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = crate::LibraryStore::create_in_memory(
        &server,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let account = library
        .history()
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&library, listener, "UTC");

    let day1 = ritornel_domain::history::start_of_day_ms(20260610, "UTC").unwrap();
    let day2 = day1 + DAY;
    let day3 = day2 + DAY;

    let mut records = Vec::new();
    let mut seq = 1u64;
    let mut push = |at_ms: i64, artist: &str, title: &str| {
        records.push(scrobble(at_ms, artist, Some("Rec"), title, seq));
        seq += 1;
    };

    // Session 1 (day1 10:00..10:20, 5 plays): match at index 2 (2 neighbours either side).
    push(day1 + 10 * HOUR, "Warmup", "Pre 1");
    push(day1 + 10 * HOUR + 5 * MINUTE, "Warmup", "Pre 2");
    push(day1 + 10 * HOUR + 10 * MINUTE, "Target", "Signal 1");
    push(day1 + 10 * HOUR + 15 * MINUTE, "Afterglow", "Post 1");
    push(day1 + 10 * HOUR + 20 * MINUTE, "Afterglow", "Post 2");

    // Session 2 (crosses midnight day1 23:50 -> day2 00:15, 4 plays): match on day2 at 00:05.
    push(day1 + 23 * HOUR + 50 * MINUTE, "Late", "Before Midnight");
    push(day1 + 23 * HOUR + 55 * MINUTE, "Late", "At Midnight");
    push(day2 + 5 * MINUTE, "Target", "After Midnight");
    push(day2 + 15 * MINUTE, "Late", "Nightcap");

    // Session 3 (day3 01:00..11:00, 120 plays, 5 min apart): match at index 60.
    // Returns 5 plays [58..=62] with omittedBefore=58 on index 58 and omittedAfter=57.
    let s3_base = day3 + HOUR;
    for i in 0..120i64 {
        let artist = if i == 60 { "Target" } else { "Marathon" };
        push(s3_base + i * 5 * MINUTE, artist, &format!("Track {i}"));
    }

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(records, day1 - DAY, NOW),
            full: false,
        })
        .unwrap();

    let target = HistorySubject::artist_key("target".to_owned());

    // 1. Optional subject: `history.sessions` with `scope: None` returns whole
    //    sessions across all music with `matched`/`matchedCount` omitted.
    let all_music = history
        .history_sessions(listener, HistorySessionsParams::default(), TODAY)
        .unwrap();
    assert_eq!(all_music.sessions.len(), 3);
    assert!(
        all_music
            .sessions
            .iter()
            .all(|s| s.matched_count.is_none() && s.plays.iter().all(|p| p.matched.is_none()))
    );

    // 2. Page 1 (newest first, limit 2 sessions) -> returns Session 2 + Session 3.
    let p1 = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(target.clone()),
                    ..HistoryScope::default()
                }),
                limit: Some(2),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(p1.sessions.len(), 2);
    assert!(p1.older.is_some());
    assert!(p1.newer.is_none());

    // Session 2 (unclipped, crosses midnight, 4 plays, 1 matched).
    let s2 = &p1.sessions[0];
    assert_eq!(s2.play_count, Some(4));
    assert_eq!(s2.matched_count, Some(1));
    assert_eq!(s2.omitted_before, Some(0));
    assert_eq!(s2.omitted_after, Some(0));
    assert_eq!(s2.started_at_ms, Some(day1 + 23 * HOUR + 50 * MINUTE));
    assert_eq!(s2.ended_at_ms, Some(day2 + 15 * MINUTE));
    assert_eq!(s2.plays.len(), 4);
    assert_eq!(s2.plays[0].position, Some(0));
    assert_eq!(s2.plays[0].omitted_before, None);

    // Session 3 (120 plays, match at 60 -> window [58..=62] = 5 plays, exact gap counts).
    let s3 = &p1.sessions[1];
    assert_eq!(s3.play_count, Some(120));
    assert_eq!(s3.matched_count, Some(1));
    assert_eq!(s3.omitted_before, Some(58));
    assert_eq!(s3.omitted_after, Some(57));
    assert_eq!(s3.started_at_ms, Some(s3_base));
    assert_eq!(s3.ended_at_ms, Some(s3_base + 119 * 5 * MINUTE));
    assert_eq!(s3.plays.len(), 5);
    assert!(!s3.plays[0].play.session_start);
    assert_eq!(s3.plays[0].position, Some(58));
    assert_eq!(s3.plays[0].omitted_before, None);
    assert_eq!(
        s3.plays[0].play.session_start_play_id,
        s3.session_start_play_id
    );
    assert_eq!(s3.plays[2].position, Some(60));
    assert_eq!(s3.plays[2].matched, Some(true));
    assert_eq!(
        s3.plays.iter().filter(|e| e.matched == Some(true)).count(),
        1
    );

    // 3. Page older via `p1.older` -> Session 1 alone, zero duplicates/gaps.
    let p_older = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(target.clone()),
                    ..HistoryScope::default()
                }),
                before: p1.older.map(|c| PlayCursor {
                    played_at_ms: c.at_ms,
                    play_id: c.play_id.into(),
                }),
                limit: Some(2),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(p_older.sessions.len(), 1);
    let s1 = &p_older.sessions[0];
    assert_eq!(s1.play_count, Some(5));
    assert_eq!(s1.matched_count, Some(1));
    assert_eq!(s1.omitted_before, Some(0));
    assert_eq!(s1.omitted_after, Some(0));
    assert!(p_older.older.is_none());
    assert!(p_older.newer.is_some());
    assert_eq!(s1.plays.len(), 5);
    assert_eq!(s1.plays[2].matched, Some(true));
    assert!(s1.plays[2].play.first_artist_play);
    assert!(s1.plays[2].play.first_song_play);

    // 4. Page newer from Session 1 -> returns Session 2 + Session 3 identically!
    let p_newer = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(target.clone()),
                    ..HistoryScope::default()
                }),
                after: p_older.newer.map(|c| PlayCursor {
                    played_at_ms: c.at_ms,
                    play_id: c.play_id.into(),
                }),
                limit: Some(2),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(p_newer.sessions.len(), p1.sessions.len());
    for (a, b) in p_newer.sessions.iter().zip(&p1.sessions) {
        assert_eq!(a.session_start_play_id, b.session_start_play_id);
        assert_eq!(a.play_count, b.play_count);
        assert_eq!(a.matched_count, b.matched_count);
        assert_eq!(a.plays.len(), b.plays.len());
    }

    // 5. Open clipped Session 3 in ONE call via `history.session` from a mid-session play!
    let mid_play_id = s3.plays[2].play.play.play_id;
    let opened = history
        .history_session(
            listener,
            HistorySessionParams {
                play_id: Some(mid_play_id.into()),
                subject: Some(target.clone()),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(opened.play_count, Some(120));
    assert_eq!(opened.matched_count, Some(1));
    assert!(opened.older_play_id.is_none() && opened.newer_play_id.is_none());
    assert_eq!(opened.plays.len(), 120);
    assert!(opened.plays[0].play.session_start);
    assert_eq!(opened.plays[0].position, Some(0));
    assert_eq!(opened.plays[60].position, Some(60));
    assert_eq!(opened.plays[60].matched, Some(true));
    assert_eq!(
        opened
            .plays
            .iter()
            .filter(|e| e.matched == Some(true))
            .count(),
        1
    );

    // 6. Landing on day2 (`2026-06-11`) returns Session 2 with pre-midnight plays intact
    //    AND both `older` (Session 1) and `newer` (Session 3) cursors across all dates!
    let day2_page = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-06-11".to_owned()),
                    to_date: Some("2026-06-11".to_owned()),
                    subject: Some(target.clone()),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(day2_page.sessions.len(), 1);
    assert!(day2_page.older.is_some());
    assert!(day2_page.newer.is_some());
    let d2_s = &day2_page.sessions[0];
    assert_eq!(d2_s.plays.len(), 4);
    assert_eq!(d2_s.plays[0].play.play.local_date, Some(20260610));
    assert_eq!(d2_s.plays[2].play.play.local_date, Some(20260611));
    assert_eq!(d2_s.plays[2].matched, Some(true));

    // Scrolling older from day2 reaches Session 1; scrolling newer reaches Session 3.
    let back_from_day2 = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(target.clone()),
                    ..HistoryScope::default()
                }),
                before: day2_page.older.map(|c| PlayCursor {
                    played_at_ms: c.at_ms,
                    play_id: c.play_id.into(),
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(back_from_day2.sessions.len(), 1);
    assert_eq!(back_from_day2.sessions[0].play_count, Some(5));
    let fwd_from_day2 = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(target.clone()),
                    ..HistoryScope::default()
                }),
                after: day2_page.newer.map(|c| PlayCursor {
                    played_at_ms: c.at_ms,
                    play_id: c.play_id.into(),
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(fwd_from_day2.sessions.len(), 1);
    assert_eq!(fwd_from_day2.sessions[0].play_count, Some(120));

    // 7. Landing via `aroundPlayId` on Session 2's match returns all 3 sessions around it.
    let s2_match_id = d2_s.plays[2].play.play.play_id;
    let around = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                around_play_id: Some(s2_match_id.into()),
                scope: Some(HistoryScope {
                    subject: Some(target),
                    ..HistoryScope::default()
                }),
                limit: Some(3),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(around.sessions.len(), 3);
    assert!(around.older.is_none() && around.newer.is_none());
}

#[test]
fn history_span_top_per_bucket_covers_all_kinds_artwork_roundtrip_and_guards() {
    use ritornel_contract::{DominantColor, SpanTopKind};

    let invented = crate::invent::testing::library(12);
    let library = &invented.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    // Pick two distinct library artists (first one with two distinct albums/tracks if available,
    // or at least two tracks on its album).
    let picked: Vec<(i64, String, String, String, i64, [u8; 16])> = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT a.id, ac.display_text, rel.display_title, ta.display_title,
                        img.id, img.public_uuid
                 FROM track ta
                 JOIN release rel ON rel.id = ta.release_id AND rel.listed = 1
                 JOIN image img ON img.id = rel.display_image_id
                 JOIN artist_credit ac ON ac.id = rel.display_artist_credit_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id = rel.display_artist_credit_id AND acn.position = 0
                 JOIN artist a ON a.id = acn.artist_id
                 GROUP BY a.id
                 ORDER BY a.id
                 LIMIT 2",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })?
                .collect::<Result<_, _>>()?;
            Ok(rows)
        })
        .unwrap();
    assert_eq!(picked.len(), 2);
    let (a1_row, artist1_name, album1_name, song1_name, img1_row, img1_uuid) = &picked[0];
    let (_a2_row, artist2_name, album2_name, song2_name, img2_row, img2_uuid) = &picked[1];
    let (a1_id, i1_id, i2_id) = (*a1_row, *img1_row, *img2_row);

    let portrait_uuid = [0xCD_u8; 16];
    let packed_portrait_color: i64 = (190 << 8) | 70;
    let packed_cover1_color: i64 = (30 << 8) | 85;
    library
        .write(
            WriteRequest {
                method: "test.seed_span_top_art",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                let c = write.connection();
                c.execute(
                    "UPDATE image SET dominant_color = ?1 WHERE id = ?2",
                    (packed_cover1_color, i1_id),
                )?;
                c.execute(
                    "UPDATE image SET dominant_color = NULL WHERE id = ?1",
                    [i2_id],
                )?;
                c.execute(
                    "INSERT INTO image
                       (public_uuid, content_hash, dominant_color, mime_type, size_bytes, rev)
                     VALUES (?1, randomblob(32), ?2, 'image/jpeg', 128, 1)",
                    (&portrait_uuid[..], packed_portrait_color),
                )?;
                let portrait_img_id = c.last_insert_rowid();
                let folder_id: i64 =
                    c.query_row("SELECT id FROM source LIMIT 1", [], |r| r.get(0))?;
                c.execute(
                    "INSERT INTO artist_image
                       (artist_id, kind, image_id, folder_id, path, matched_by, rev)
                     VALUES (?1, 'portrait', ?2, ?3, 'p.jpg', 'name', 1)",
                    (a1_id, portrait_img_id, folder_id),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let y2025_m3 = ritornel_domain::history::start_of_day_ms(20250310, "UTC").unwrap() + 9 * HOUR;
    let y2025_m9 = ritornel_domain::history::start_of_day_ms(20250915, "UTC").unwrap() + 21 * HOUR;
    let y2026_aug1 = ritornel_domain::history::start_of_day_ms(20260801, "UTC").unwrap() + 9 * HOUR;
    let y2026_aug2 =
        ritornel_domain::history::start_of_day_ms(20260802, "UTC").unwrap() + 14 * HOUR;
    let mut seq = 1u64;
    let mut records = Vec::new();
    let mut push = |at_ms: i64, artist: &str, album: &str, title: &str| {
        records.push(scrobble(at_ms, artist, Some(album), title, seq));
        seq += 1;
    };

    // 2025: artist1 (3 plays across 2 albums), artist2 (2), Unowned A (1), Unowned B (1).
    push(y2025_m3, artist1_name, album1_name, song1_name);
    push(y2025_m3 + 5 * MINUTE, artist1_name, album1_name, song1_name);
    push(y2025_m9, artist1_name, "Bonus EP", "Rare B-Side");
    push(y2025_m9 + 5 * MINUTE, artist2_name, album2_name, song2_name);
    push(
        y2025_m9 + 10 * MINUTE,
        artist2_name,
        album2_name,
        song2_name,
    );
    push(y2025_m9 + 15 * MINUTE, "Unowned A", "Tape A", "Drift A");
    push(y2025_m9 + 20 * MINUTE, "Unowned B", "Tape B", "Drift B");

    // 2026-08: aug 1 has artist2 (2), artist1 (1); aug 2 has artist1 (2 on album1, 1 on Bonus EP).
    push(y2026_aug1, artist2_name, album2_name, song2_name);
    push(
        y2026_aug1 + 5 * MINUTE,
        artist2_name,
        album2_name,
        song2_name,
    );
    push(
        y2026_aug1 + 10 * MINUTE,
        artist1_name,
        album1_name,
        song1_name,
    );
    push(y2026_aug2, artist1_name, album1_name, song1_name);
    push(
        y2026_aug2 + 5 * MINUTE,
        artist1_name,
        album1_name,
        song1_name,
    );
    push(
        y2026_aug2 + 10 * MINUTE,
        artist1_name,
        "Bonus EP",
        "Rare B-Side",
    );

    // Add 65 distinct days for unbound artist "SixtyFive" in 2024 to test the 64-bucket cap.
    let y2024_start =
        ritornel_domain::history::start_of_day_ms(20240101, "UTC").unwrap() + 8 * HOUR;
    for d in 0..65i64 {
        push(y2024_start + d * DAY, "SixtyFive", "Long Run", "Step");
    }

    history
        .ingest(Observations::Imports {
            account,
            batch: &Batch {
                records,
                span: Span {
                    from_ms: y2024_start - DAY,
                    to_ms: NOW,
                },
                cursor: "{}".to_owned(),
            },
            full: false,
        })
        .unwrap();

    let mut subjects_to_roundtrip: Vec<HistorySubject> = Vec::new();

    // 0. Without `top`, bucket.top is None.
    let plain = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Year,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert!(plain.buckets.iter().all(|b| b.top.is_none()));

    // 1. Top 3 artists per year over all time (default top.limit = 3).
    let by_year = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Year,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Artists,
                    limit: None,
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let b2025 = by_year.buckets.iter().find(|b| b.period == "2025").unwrap();
    let top2025 = b2025.top.as_ref().unwrap();
    assert_eq!(top2025.len(), 3);
    assert_eq!(top2025[0].name, *artist1_name);
    assert_eq!(top2025[0].plays, 3);
    assert_eq!(
        top2025[0].image_id,
        Some(Id::from_bytes(portrait_uuid).into())
    );
    assert_eq!(top2025[0].portrait, Some(true));
    assert_eq!(
        top2025[0].dominant_color,
        Some(DominantColor {
            hue: 190,
            saturation: 70,
        })
    );
    assert!(top2025[0].artist_name.is_none() && top2025[0].artist_subject.is_none());
    assert_eq!(top2025[1].name, *artist2_name);
    assert_eq!(top2025[1].plays, 2);
    assert_eq!(top2025[1].image_id, Some(Id::from_bytes(*img2_uuid).into()));
    assert_eq!(top2025[1].portrait, Some(false));
    assert_eq!(top2025[1].dominant_color, None);
    assert_eq!(top2025[2].name, "Unowned A");
    assert_eq!(top2025[2].plays, 1);
    assert_eq!(top2025[2].image_id, None);
    assert_eq!(top2025[2].portrait, None);
    let artist1_subject = top2025[0].subject.clone();
    subjects_to_roundtrip.extend(top2025.iter().map(|i| i.subject.clone()));

    // 2. Top 3 artists per month in 2025.
    let by_month = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-01-01".into()),
                    to_date: Some("2025-12-31".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Artists,
                    limit: Some(3),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(by_month.buckets.len(), 2);
    assert_eq!(by_month.buckets[0].period, "2025-03");
    assert_eq!(by_month.buckets[0].top.as_ref().unwrap().len(), 1);
    assert_eq!(by_month.buckets[1].period, "2025-09");
    assert_eq!(by_month.buckets[1].top.as_ref().unwrap().len(), 3);

    // 3. Top 3 artists per day in 2026-08.
    let by_day = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-08-01".into()),
                    to_date: Some("2026-08-31".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Day,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Artists,
                    limit: Some(3),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(by_day.buckets.len(), 2);
    assert_eq!(by_day.buckets[0].period, "2026-08-01");
    assert_eq!(
        by_day.buckets[0].top.as_ref().unwrap()[0].name,
        *artist2_name
    );
    assert_eq!(by_day.buckets[1].period, "2026-08-02");
    assert_eq!(
        by_day.buckets[1].top.as_ref().unwrap()[0].name,
        *artist1_name
    );

    // 4. Top 3 albums per year for artist1 (preserves series/layers + cover/stored color).
    let artist_albums = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(artist1_subject.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Year,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Albums,
                    limit: Some(3),
                }),
                layers: Some(SpanLayers::Albums),
            },
            TODAY,
        )
        .unwrap();
    assert!(!artist_albums.series.is_empty());
    let alb_top_2025 = artist_albums
        .buckets
        .iter()
        .find(|b| b.period == "2025")
        .unwrap()
        .top
        .as_ref()
        .unwrap();
    assert_eq!(alb_top_2025.len(), 2);
    assert_eq!(alb_top_2025[0].name, *album1_name);
    assert_eq!(alb_top_2025[0].plays, 2);
    assert_eq!(
        alb_top_2025[0].image_id,
        Some(Id::from_bytes(*img1_uuid).into())
    );
    assert_eq!(alb_top_2025[0].portrait, None);
    assert_eq!(
        alb_top_2025[0].dominant_color,
        Some(DominantColor {
            hue: 30,
            saturation: 85,
        })
    );
    assert_eq!(
        alb_top_2025[0].artist_name.as_deref(),
        Some(artist1_name.as_str())
    );
    assert!(alb_top_2025[0].artist_subject.is_some());
    let album1_subject = alb_top_2025[0].subject.clone();
    subjects_to_roundtrip.extend(alb_top_2025.iter().map(|i| i.subject.clone()));
    subjects_to_roundtrip.extend(alb_top_2025.iter().filter_map(|i| i.artist_subject.clone()));

    // 5a. Top 3 songs per month for album1 (bounded <= 64 months; preserves song series/layers +
    //     cover art).
    let album_songs = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-01-01".into()),
                    to_date: Some("2026-12-31".into()),
                    subject: Some(album1_subject),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Songs,
                    limit: Some(3),
                }),
                layers: Some(SpanLayers::Songs),
            },
            TODAY,
        )
        .unwrap();
    assert!(!album_songs.series.is_empty());
    let top_s_m3 = album_songs.buckets[0].top.as_ref().unwrap();
    assert_eq!(top_s_m3.len(), 1);
    assert_eq!(top_s_m3[0].name, *song1_name);
    assert_eq!(top_s_m3[0].plays, 2);
    assert_eq!(
        top_s_m3[0].image_id,
        Some(Id::from_bytes(*img1_uuid).into())
    );
    assert_eq!(top_s_m3[0].portrait, None);
    subjects_to_roundtrip.push(top_s_m3[0].subject.clone());

    // 5b. Top 3 songs per day in 2026-08 for artist1 (mix of bound + unbound songs).
    let artist_day_songs = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-08-01".into()),
                    to_date: Some("2026-08-31".into()),
                    subject: Some(artist1_subject),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Day,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Songs,
                    limit: Some(3),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let aug2_top = artist_day_songs
        .buckets
        .iter()
        .find(|b| b.period == "2026-08-02")
        .unwrap()
        .top
        .as_ref()
        .unwrap();
    assert_eq!(aug2_top.len(), 2);
    assert_eq!(aug2_top[0].name, *song1_name);
    assert_eq!(aug2_top[0].plays, 2);
    assert_eq!(aug2_top[1].name, "Rare B-Side");
    assert_eq!(aug2_top[1].plays, 1);
    subjects_to_roundtrip.extend(aug2_top.iter().map(|i| i.subject.clone()));

    // 6. Hour granularity with `top` (all time, artists and songs).
    let hour_artists = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Hour,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Artists,
                    limit: Some(2),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert!(hour_artists.buckets.iter().all(|b| b.top.is_some()));
    let hour_songs = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Hour,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Songs,
                    limit: Some(2),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert!(hour_songs.buckets.iter().all(|b| b.top.is_some()));

    // 7. Every emitted `SpanTopItem.subject` round-trips verbatim as `scope.subject`.
    for subject in subjects_to_roundtrip {
        let round = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(HistoryScope {
                        subject: Some(subject.clone()),
                        ..HistoryScope::default()
                    }),
                    by: SpanGranularity::Year,
                    top: None,
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        assert!(round.plays > 0, "empty round-trip for {subject:?}");
    }

    // 8. Request-only 64-bucket guard (never depends on data!):
    //    - `day` and `month` require `fromDate`+`toDate` spanning <= 64 calendar days/months.
    //    - `year` and `hour` always pass without date bounds.
    //    - 64-day and 64-month spans pass even with 0 plays; 65-day and 65-month spans fail even
    //      with 0 plays.
    for ok_req in [
        // 64 calendar days inclusive: Jan 1..Mar 5 (non-leap 2026: 31 + 28 + 5 = 64).
        HistorySpanParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-01-01".into()),
                to_date: Some("2026-03-05".into()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Day,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: Some(3),
            }),
            layers: None,
        },
        // 64 calendar months inclusive: 2021-01..2026-04 (5*12 + 4 = 64).
        HistorySpanParams {
            scope: Some(HistoryScope {
                from_date: Some("2021-01-01".into()),
                to_date: Some("2026-04-30".into()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Month,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: Some(3),
            }),
            layers: None,
        },
    ] {
        assert!(
            history
                .history_span(listener, ok_req.clone(), TODAY)
                .is_ok(),
            "expected Ok for {ok_req:?}"
        );
    }

    for bad in [
        HistorySpanParams {
            scope: None,
            by: SpanGranularity::Year,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: Some(0),
            }),
            layers: None,
        },
        HistorySpanParams {
            scope: None,
            by: SpanGranularity::Year,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: Some(6),
            }),
            layers: None,
        },
        // `day` + `top` without dates -> Invalid (even with a subject).
        HistorySpanParams {
            scope: None,
            by: SpanGranularity::Day,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: Some(3),
            }),
            layers: None,
        },
        HistorySpanParams {
            scope: Some(HistoryScope {
                subject: Some(HistorySubject::artist_key("sixtyfive".into())),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Day,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Songs,
                limit: Some(3),
            }),
            layers: None,
        },
        // 65 calendar days -> Invalid even with 0 plays in that window.
        HistorySpanParams {
            scope: Some(HistoryScope {
                from_date: Some("2026-01-01".into()),
                to_date: Some("2026-03-06".into()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Day,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: Some(3),
            }),
            layers: None,
        },
        // `month` + `top` without dates -> Invalid (even with a subject).
        HistorySpanParams {
            scope: Some(HistoryScope {
                subject: Some(HistorySubject::artist_key("sixtyfive".into())),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Month,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: Some(3),
            }),
            layers: None,
        },
        // 65 calendar months -> Invalid even with 0 plays in that window.
        HistorySpanParams {
            scope: Some(HistoryScope {
                from_date: Some("2021-01-01".into()),
                to_date: Some("2026-05-31".into()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Month,
            top: Some(SpanTopParams {
                kind: SpanTopKind::Artists,
                limit: Some(3),
            }),
            layers: None,
        },
    ] {
        assert!(
            matches!(
                history.history_span(listener, bad.clone(), TODAY),
                Err(Error::Invalid(_))
            ),
            "expected Invalid for {bad:?}"
        );
    }

    // 9. Same-kind `top.kind`: `top.kind: Artists` under an artist subject is defined and
    //    returns the subject (plus any co-credited artists on shared plays).
    let same_kind = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("sixtyfive".into())),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Year,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Artists,
                    limit: Some(3),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(same_kind.buckets.len(), 1);
    let sk_top = same_kind.buckets[0].top.as_ref().unwrap();
    assert_eq!(sk_top.len(), 1);
    assert_eq!(sk_top[0].name, "SixtyFive");
    assert_eq!(sk_top[0].plays, 65);
}

/// A library compilation credited to `curator`, who has no play. Its two
/// tracks are credited to two others, and each has been played once.
struct Compilation {
    drawn: crate::invent::testing::Library,
    listener: Id,
    account: Id,
    curator: String,
    curator_uuid: [u8; 16],
    curator_credit: i64,
    title: String,
    group_uuid: [u8; 16],
    /// Another release in the library, of another artist.
    other_release: i64,
}

fn compilation() -> Compilation {
    let drawn = crate::invent::testing::library_drawing(5);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    // Pick 3 distinct library artists:
    // - `comp_artist` will be credited on `comp_release` as album artist, with ZERO plays.
    // - `track_a` and `track_b` are two tracks on `comp_release`, each credited to a different
    //   artist (`artist_a`, `artist_b`).
    type PickedAlbumTrack = (i64, [u8; 16], i64, i64, String, String, String, i64, i64);
    let info: Vec<PickedAlbumTrack> = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT a.id, a.public_uuid, rel.id, rel.release_group_id,
                        ac.display_text, rel.display_title, ta.display_title,
                        ta.id, ta.display_artist_credit_id
                 FROM release rel
                 JOIN artist_credit ac ON ac.id = rel.display_artist_credit_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id = ac.id AND acn.position = 0
                 JOIN artist a ON a.id = acn.artist_id
                 JOIN track ta ON ta.release_id = rel.id
                 WHERE ta.id = (SELECT min(t2.id) FROM track t2 WHERE t2.release_id = rel.id)
                 GROUP BY a.id
                 ORDER BY rel.id
                 LIMIT 4",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert!(info.len() >= 3);

    let (_, comp_artist_uuid, _, _, comp_artist_name, _, _, _, comp_credit_id) = &info[0];
    let (_, _, comp_rel_id, comp_rg_id, artist_a_name, comp_album_title, track_a_title, _, _) =
        &info[1];
    let (_, _, _, _, artist_b_name, _, _, _, track_b_credit_id) = &info[2];

    // Re-credit `comp_rel_id` to `comp_artist` while keeping its tracks credited to
    // `artist_a` and `artist_b` (a compilation / soundtrack credited to an unplayed artist).
    let (track_a2_id, track_a2_title, comp_rg_uuid): (i64, String, [u8; 16]) = library
        .read(|c| {
            let (tid, title): (i64, String) = c.query_row(
                "SELECT id, display_title FROM track
                 WHERE release_id = ?1 ORDER BY id LIMIT 1 OFFSET 1",
                [*comp_rel_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let rg_uuid: [u8; 16] = c.query_row(
                "SELECT public_uuid FROM release_group WHERE id = ?1",
                [*comp_rg_id],
                |r| r.get(0),
            )?;
            Ok((tid, title, rg_uuid))
        })
        .unwrap();
    let (comp_credit_id_v, comp_rel_id_v, track_b_credit_id_v) =
        (*comp_credit_id, *comp_rel_id, *track_b_credit_id);
    library
        .write(
            WriteRequest {
                method: "test.recredit_compilation",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                w.connection().execute(
                    "UPDATE release SET display_artist_credit_id = ?1 WHERE id = ?2",
                    (comp_credit_id_v, comp_rel_id_v),
                )?;
                w.connection().execute(
                    "UPDATE track SET display_artist_credit_id = ?1 WHERE id = ?2",
                    (track_b_credit_id_v, track_a2_id),
                )?;
                ritornel_history::catalog_changed(w, None)?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Scrobble both tracks on the compilation album.
    let t0 = NOW - 30 * DAY;
    history
        .ingest(Observations::Imports {
            account,
            batch: &Batch {
                records: vec![
                    scrobble(t0, artist_a_name, Some(comp_album_title), track_a_title, 1),
                    scrobble(
                        t0 + 5 * MINUTE,
                        artist_b_name,
                        Some(comp_album_title),
                        &track_a2_title,
                        2,
                    ),
                ],
                span: Span {
                    from_ms: t0 - HOUR,
                    to_ms: t0 + HOUR,
                },
                cursor: "{}".into(),
            },
            full: false,
        })
        .unwrap();
    Compilation {
        listener,
        account,
        curator: comp_artist_name.clone(),
        curator_uuid: *comp_artist_uuid,
        curator_credit: *comp_credit_id,
        title: comp_album_title.clone(),
        group_uuid: comp_rg_uuid,
        other_release: info[3].2,
        drawn,
    }
}

/// The album rows of every read that lists albums, by the read's name, as the
/// subject and the artist's subject each gives `album`.
fn album_artist_everywhere(
    history: &crate::History,
    listener: Id,
    album: &HistorySubject,
    name: &str,
) -> Vec<(&'static str, Option<HistorySubject>)> {
    let mut found = Vec::new();
    let albums = history
        .heard_albums(listener, HeardListParams::default(), TODAY)
        .unwrap();
    for row in albums.albums {
        if row.subject.as_ref() == Some(album) {
            found.push(("history.albums", row.artist_subject));
        }
    }
    let songs = history
        .heard_songs(listener, HeardListParams::default(), TODAY)
        .unwrap();
    for row in songs.songs.into_iter().flat_map(|song| song.albums) {
        if row.subject == *album {
            found.push(("history.songs", row.artist_subject));
        }
    }
    let searched = history
        .history_search(
            listener,
            HistorySearchParams {
                query: name.to_owned(),
                scope: None,
                limit: None,
            },
            TODAY,
        )
        .unwrap();
    for row in searched.albums {
        if row.subject.as_ref() == Some(album) {
            found.push(("history.search", row.artist_subject));
        }
    }
    let span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(album.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Year,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Albums,
                    limit: Some(5),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    for item in span.buckets.into_iter().filter_map(|b| b.top).flatten() {
        if item.subject == *album {
            found.push(("history.span top", item.artist_subject));
        }
    }
    let about = span.about.unwrap();
    assert_eq!(about.subject.as_ref(), Some(album));
    found.push(("history.span about", about.artist_subject));
    found
}

/// Asserts every read that lists albums gives `album` this artist's subject.
fn assert_album_artist(
    history: &crate::History,
    listener: Id,
    album: &HistorySubject,
    name: &str,
    artist: Option<&HistorySubject>,
) {
    let found = album_artist_everywhere(history, listener, album, name);
    let reads: std::collections::BTreeSet<&str> = found.iter().map(|(read, _)| *read).collect();
    assert_eq!(reads.len(), 5, "a read left {album:?} out: {found:?}");
    for (read, given) in &found {
        assert_eq!(given.as_ref(), artist, "{read} of {album:?}");
    }
}

/// The artists `history.artists` gives in an album's scope.
fn artists_of(history: &crate::History, listener: Id, album: &HistorySubject) -> Vec<String> {
    let scope = HistoryScope {
        subject: Some(album.clone()),
        ..HistoryScope::default()
    };
    let mut names: Vec<String> = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(scope),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap()
        .artists
        .into_iter()
        .map(|artist| artist.name)
        .collect();
    names.sort();
    names
}

#[test]
fn a_namesake_album_is_no_play_on_the_librarys() {
    let Compilation {
        drawn,
        listener,
        account,
        curator,
        curator_uuid,
        curator_credit,
        title,
        group_uuid,
        other_release,
    } = compilation();
    let library = &drawn.store;
    let history = library.history();

    // A second record of the curator's has the compilation's title, so that
    // the name alone is of neither.
    let retitled = title.clone();
    library
        .write(
            WriteRequest {
                method: "test.namesake_record",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                w.connection().execute(
                    "UPDATE release SET display_artist_credit_id = ?1, display_title = ?2
                     WHERE id = ?3",
                    (curator_credit, retitled, other_release),
                )?;
                ritornel_history::catalog_changed(w, None)?;
                Ok(String::new())
            },
        )
        .unwrap();
    // The curator is heard on an album of that name, with a song that neither
    // record has.
    let at = NOW - 20 * DAY;
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![scrobble(
                    at,
                    &curator,
                    Some(&title),
                    "Paper Lantern Reprise",
                    9,
                )],
                at - HOUR,
                at + HOUR,
            ),
            full: false,
        })
        .unwrap();

    let library_album = HistorySubject::album_group(Id::from_bytes(group_uuid).into());
    let performers = artists_of(&history, listener, &library_album);
    assert_eq!(performers.len(), 2);
    assert!(!performers.contains(&curator));
    assert_album_artist(&history, listener, &library_album, &title, None);

    let namesake = HistorySubject::album_keys(
        ritornel_domain::normalize::artist_key(&curator),
        ritornel_domain::normalize::album_key(&title),
    );
    assert_eq!(artists_of(&history, listener, &namesake), [curator]);
    let curator_subject = HistorySubject::artist_id(Id::from_bytes(curator_uuid).into());
    assert_album_artist(
        &history,
        listener,
        &namesake,
        &title,
        Some(&curator_subject),
    );
}

/// An album that is not in the library has its artist's subject only where the
/// artist has a play on it, which a play bound to another's song is not.
#[test]
fn an_unowned_albums_artist_has_a_play_on_it() {
    let Compilation {
        drawn,
        listener,
        account,
        ..
    } = compilation();
    let library = &drawn.store;
    let history = library.history();
    let (song, performer, performer_uuid): (Id, String, [u8; 16]) = library
        .read(|c| {
            Ok(c.query_row(
                "SELECT r.public_uuid, a.display_name, a.public_uuid FROM recording r
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id = r.display_artist_credit_id AND acn.position = 0
                 JOIN artist a ON a.id = acn.artist_id
                 ORDER BY r.id DESC LIMIT 1",
                [],
                |r| Ok((Id::from_bytes(r.get(0)?), r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    let at = NOW - 20 * DAY;
    let named = [
        ("Ink and Moth feat. Dell", "Side Door", "Quiet Engines"),
        (performer.as_str(), "Garden Tapes", "Loud Engines"),
    ];
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                named
                    .iter()
                    .zip(1u64..)
                    .map(|(&(artist, album, title), n)| {
                        scrobble(at + n as i64 * HOUR, artist, Some(album), title, n)
                    })
                    .collect(),
                at,
                at + DAY,
            ),
            full: false,
        })
        .unwrap();
    // The listener says both plays were the performer's song.
    let heard: Vec<(Id, Vec<u8>)> = library
        .read(|c| {
            let mut statement = c.prepare(
                "SELECT e.public_uuid, o.external_key FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE o.played_at_ms > ?1",
            )?;
            let rows = statement.query_map([at], |r| Ok((Id::from_bytes(r.get(0)?), r.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(heard.len(), 2);
    history
        .set_observation_recording(
            WriteRequest {
                method: "test.bind",
                command: None,
                client: None,
            },
            crate::CorrectionTargets::Observations(heard),
            Some(song),
            None,
            None,
        )
        .unwrap();

    let key = |artist: &str, album: &str| {
        HistorySubject::album_keys(
            ritornel_domain::normalize::artist_key(artist),
            ritornel_domain::normalize::album_key(album),
        )
    };
    let performer_subject = HistorySubject::artist_id(Id::from_bytes(performer_uuid).into());
    for ((artist, album, _), expected) in named.iter().zip([None, Some(&performer_subject)]) {
        let subject = key(artist, album);
        let artists = artists_of(&history, listener, &subject);
        assert_eq!(artists, std::slice::from_ref(&performer));
        assert_album_artist(&history, listener, &subject, album, expected);
    }
}

/// Streams these, by artist, album and title, and skips each at once.
fn skip(library: &crate::LibraryStore, songs: &[(&str, &str, &str)]) {
    let stream = |(minutes, &(artist, album, title)): (i64, &(&str, &str, &str))| {
        ritornel_contract::SpotifyStream {
            ended_at_ms: NOW - DAY + minutes * 5 * MINUTE,
            played_ms: 2_000,
            track_uri: format!("spotify:track:{minutes}"),
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: Some(album.to_owned()),
            reason_start: Some("fwdbtn".to_owned()),
            reason_end: Some("fwdbtn".to_owned()),
            shuffle: Some(false),
            skipped: Some(true),
            offline: Some(false),
            offline_timestamp: None,
            incognito: Some(false),
            platform: Some(ritornel_contract::Platform::Mac),
            hardware_kind: Some(ritornel_contract::HardwareKind::Computer),
            via: Some(ritornel_contract::PlayedVia::App),
        }
    };
    library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x66; 16]),
            (0..).zip(songs).map(stream).collect(),
            "test".to_owned(),
        )
        .unwrap();
}

/// What was only ever skipped is still in the play log, under subjects that a
/// client can open.
#[test]
fn music_only_skipped_is_described() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");
    skip(
        &rig.library,
        &[
            ("Solar Drift", "Orbit EP", "Horizon"),
            ("Solar Drift", "Orbit EP", "Another"),
        ],
    );

    let log = history
        .history_plays(listener, HistoryPlaysParams::default(), TODAY)
        .unwrap();
    assert_eq!(log.plays.len(), 2);
    let play = &log.plays[0].play;
    assert!(!play.counts);
    let artist = play.artist_subject.clone().unwrap();
    let album = play.album_subject.clone().unwrap();
    let song = play.song_subject.clone().unwrap();
    for (subject, name) in [
        (&song, "Horizon"),
        (&artist, "Solar Drift"),
        (&album, "Orbit EP"),
    ] {
        let params = HistorySpanParams {
            scope: Some(HistoryScope {
                subject: Some(subject.clone()),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Year,
            top: None,
            layers: None,
        };
        let span = history.history_span(listener, params, TODAY).unwrap();
        assert_eq!(span.plays, 0);
        let about = span.about.expect(name);
        assert_eq!(
            (about.subject.as_ref(), about.name.as_str()),
            (Some(subject), name)
        );
        let artist_name = (subject != &artist).then_some("Solar Drift");
        assert_eq!(about.artist_name.as_deref(), artist_name);
        if subject == &song {
            assert_eq!(about.artist_subject.as_ref(), Some(&artist));
            assert_eq!(about.album_name.as_deref(), Some("Orbit EP"));
            assert_eq!(about.album_subject.as_ref(), Some(&album));
        }
    }
}

/// A play is of its first-credited artist's song alone, so a guest's song of the
/// same title is not described by it. The second credit is written by hand,
/// because ingest cannot reach this state at present: an import gives a skipped
/// play outside the library only one artist, and a player's capture of one gives
/// none. The test guards the rule in case that changes.
#[test]
fn skipped_song_is_described_by_its_own_artists_plays() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");
    skip(
        &rig.library,
        &[
            ("Solar Drift", "Orbit EP", "Horizon"),
            ("Solar Drift", "Orbit EP", "Horizon"),
            ("Guest Velvet", "Velvet Hours", "HORIZON"),
        ],
    );
    crate::invent::testing::tamper(
        &rig.library,
        "INSERT INTO play_event_artist
           (heard_artist_id, play_event_id, listener_id, counted, local_date_ymd,
            event_at_ms, spelling, rev)
         SELECT guest.id, pa.play_event_id, pa.listener_id, pa.counted, pa.local_date_ymd,
                pa.event_at_ms, guest.name, pa.rev
         FROM play_event_artist pa
         JOIN heard_artist lead ON lead.id = pa.heard_artist_id AND lead.name = 'Solar Drift'
         JOIN heard_artist guest ON guest.name = 'Guest Velvet'",
    );

    for (artist, title, album) in [
        ("guest velvet", "HORIZON", "Velvet Hours"),
        ("solar drift", "Horizon", "Orbit EP"),
    ] {
        let subject = HistorySubject::song_keys(artist.to_owned(), "horizon".to_owned());
        let params = HistorySpanParams {
            scope: Some(HistoryScope {
                subject: Some(subject),
                ..HistoryScope::default()
            }),
            by: SpanGranularity::Year,
            top: None,
            layers: None,
        };
        let span = history.history_span(listener, params, TODAY).unwrap();
        let about = span.about.expect(artist);
        assert_eq!(
            (about.name.as_str(), about.album_name.as_deref()),
            (title, Some(album))
        );
    }
}

/// A known limit ("Known limits" in docs/internals/history.md), and not what a
/// client should get: a narrowed list, here by date, can lack an album's artist
/// who has a play on it, when none of the plays the list counts is theirs.
/// Whoever mends it turns each `None` below into the artist.
#[test]
fn known_limit_a_narrowed_list_can_lack_an_albums_artist() {
    let drawn = crate::invent::testing::library_drawing(5);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();
    type Picked = (String, [u8; 16], String, String, [u8; 16], [u8; 16]);
    // An album, its artist and first song, and a song of another artist.
    let (artist_name, artist, album_title, song, group, other_song): Picked = library
        .read(|c| {
            Ok(c.query_row(
                "SELECT a.display_name, a.public_uuid, rel.display_title, t.display_title,
                        rg.public_uuid,
                        (SELECT r.public_uuid FROM recording r
                         JOIN artist_credit_name other
                           ON other.artist_credit_id = r.display_artist_credit_id
                         WHERE other.artist_id <> a.id ORDER BY r.id LIMIT 1)
                 FROM release rel
                 JOIN release_group rg ON rg.id = rel.release_group_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id = rel.display_artist_credit_id AND acn.position = 0
                 JOIN artist a ON a.id = acn.artist_id
                 JOIN track t ON t.release_id = rel.id
                 ORDER BY rel.id, t.id LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )?)
        })
        .unwrap();
    // The artist's song on one day, and on a later one a play that the listener
    // says was the other artist's.
    let (first, later) = (NOW - 20 * DAY, NOW - 10 * DAY);
    let corrected = scrobble(later, &artist_name, Some(&album_title), "Paper Lantern", 2);
    let key = corrected.source_key.clone();
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![
                    scrobble(first, &artist_name, Some(&album_title), &song, 1),
                    corrected,
                ],
                first - DAY,
                NOW,
            ),
            full: false,
        })
        .unwrap();
    let endpoint: Id = library
        .read(|c| {
            Ok(c.query_row(
                "SELECT e.public_uuid FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE o.external_key = ?1",
                [&key],
                |r| r.get(0).map(Id::from_bytes),
            )?)
        })
        .unwrap();
    history
        .set_observation_recording(
            WriteRequest {
                method: "test.bind",
                command: None,
                client: None,
            },
            crate::CorrectionTargets::Observations(vec![(endpoint, key)]),
            Some(Id::from_bytes(other_song)),
            None,
            None,
        )
        .unwrap();

    let artist = HistorySubject::artist_id(Id::from_bytes(artist).into());
    let album = HistorySubject::album_group(Id::from_bytes(group).into());
    assert_album_artist(&history, listener, &album, &album_title, Some(&artist));
    let later_day = "2026-11-05".to_owned();
    let scope = HistoryScope {
        from_date: Some(later_day.clone()),
        to_date: Some(later_day),
        subject: Some(album.clone()),
        ..HistoryScope::default()
    };
    let list = HeardListParams {
        scope: Some(scope.clone()),
        ..HeardListParams::default()
    };
    let albums = history.heard_albums(listener, list, TODAY).unwrap().albums;
    assert_eq!(
        (albums.len(), albums[0].subject.as_ref()),
        (1, Some(&album))
    );
    assert_eq!(albums[0].artist_subject.as_ref(), None);

    let params = HistorySpanParams {
        scope: Some(scope),
        by: SpanGranularity::Day,
        top: Some(SpanTopParams {
            kind: SpanTopKind::Albums,
            limit: None,
        }),
        layers: None,
    };
    let span = history.history_span(listener, params, TODAY).unwrap();
    assert_eq!(span.about.unwrap().artist_subject, Some(artist));
    assert_eq!(
        span.buckets[0].top.as_ref().unwrap()[0].artist_subject,
        None
    );
}

#[test]
fn history_subjects_uniform_empty_not_found_compilation_and_stream_fallback() {
    use ritornel_contract::{ArtistId, ReleaseGroupId};

    let Compilation {
        drawn,
        listener,
        curator: comp_artist_name,
        curator_uuid: comp_artist_uuid,
        group_uuid: comp_rg_uuid,
        ..
    } = compilation();
    let library = &drawn.store;
    let history = library.history();

    let comp_album_subject = HistorySubject::album_group(Id::from_bytes(comp_rg_uuid).into());
    let albums = history
        .heard_albums(listener, HeardListParams::default(), TODAY)
        .unwrap();
    let comp_row = albums
        .albums
        .iter()
        .find(|a| a.subject.as_ref() == Some(&comp_album_subject))
        .expect("compilation album row");
    assert_eq!(comp_row.artist_name, comp_artist_name);
    assert_eq!(
        comp_row.artist_subject, None,
        "compilation whose album artist has no plays must omit artistSubject"
    );

    let top_albums = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Year,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Albums,
                    limit: Some(5),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let top_comp = top_albums.buckets[0]
        .top
        .as_ref()
        .unwrap()
        .iter()
        .find(|t| t.subject == comp_album_subject)
        .expect("compilation in span top albums");
    assert_eq!(
        top_comp.artist_name.as_deref(),
        Some(comp_artist_name.as_str())
    );
    assert_eq!(top_comp.artist_subject, None);

    // Helper: assert a valid subject with zero plays returns empty uniformly on every read.
    let any_session_start = history
        .history_plays(listener, HistoryPlaysParams::default(), TODAY)
        .unwrap()
        .plays[0]
        .session_start_play_id
        .expect("session start id");
    let assert_empty_everywhere = |subject: HistorySubject| {
        let scope = HistoryScope {
            subject: Some(subject.clone()),
            ..HistoryScope::default()
        };
        let list_p = HeardListParams {
            scope: Some(scope.clone()),
            ..HeardListParams::default()
        };
        assert_eq!(
            history
                .heard_artists(listener, list_p.clone(), TODAY)
                .unwrap()
                .total,
            0,
            "heard_artists for {subject:?}"
        );
        assert_eq!(
            history
                .heard_albums(listener, list_p.clone(), TODAY)
                .unwrap()
                .total,
            0,
            "heard_albums for {subject:?}"
        );
        assert_eq!(
            history.heard_songs(listener, list_p, TODAY).unwrap().total,
            0,
            "heard_songs for {subject:?}"
        );
        let sp = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(scope.clone()),
                    by: SpanGranularity::Year,
                    top: Some(SpanTopParams {
                        kind: SpanTopKind::Artists,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(sp.plays, 0, "span for {subject:?}");
        assert!(sp.buckets.is_empty());
        let pl = history
            .history_plays(
                listener,
                HistoryPlaysParams {
                    scope: Some(scope.clone()),
                    ..HistoryPlaysParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert!(pl.plays.is_empty(), "plays for {subject:?}");
        let sess = history
            .history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(scope.clone()),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert!(sess.sessions.is_empty());
        let opened = history
            .history_session(
                listener,
                HistorySessionParams {
                    play_id: Some(any_session_start.into()),
                    subject: scope.subject,
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert!(!opened.plays.is_empty());
        assert!(opened.plays.iter().all(|p| p.matched == Some(false)));
        assert_eq!(opened.matched_count, Some(0));
    };

    // An existing library artist with zero plays gets an empty answer everywhere.
    assert_empty_everywhere(HistorySubject::artist_id(
        Id::from_bytes(comp_artist_uuid).into(),
    ));
    // A well-formed opaque key with no heard rows also gets an empty answer everywhere.
    assert_empty_everywhere(HistorySubject::artist_key("never heard name".into()));
    assert_empty_everywhere(HistorySubject::album_keys(
        "never heard name".into(),
        "never heard album".into(),
    ));
    assert_empty_everywhere(HistorySubject::song_keys(
        "never heard name".into(),
        "never heard song".into(),
    ));

    // Non-existent library IDs return NotFound uniformly on every read.
    let missing_artist = HistorySubject::artist_id(ArtistId::from(Id::from_bytes([0xee; 16])));
    let missing_album =
        HistorySubject::album_group(ReleaseGroupId::from(Id::from_bytes([0xee; 16])));
    let missing_song =
        HistorySubject::song_recording(RecordingId::from(Id::from_bytes([0xee; 16])));
    for missing in [missing_artist, missing_album, missing_song] {
        let scope = HistoryScope {
            subject: Some(missing.clone()),
            ..HistoryScope::default()
        };
        let list_p = HeardListParams {
            scope: Some(scope.clone()),
            ..HeardListParams::default()
        };
        assert!(matches!(
            history.heard_artists(listener, list_p.clone(), TODAY),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            history.heard_albums(listener, list_p.clone(), TODAY),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            history.heard_songs(listener, list_p, TODAY),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            history.history_span(
                listener,
                HistorySpanParams {
                    scope: Some(scope.clone()),
                    by: SpanGranularity::Month,
                    top: None,
                    layers: None,
                },
                TODAY,
            ),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            history.history_plays(
                listener,
                HistoryPlaysParams {
                    scope: Some(scope.clone()),
                    ..HistoryPlaysParams::default()
                },
                TODAY,
            ),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            history.history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(scope.clone()),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            ),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            history.history_session(
                listener,
                HistorySessionParams {
                    play_id: Some(any_session_start.into()),
                    subject: scope.subject,
                    ..HistorySessionParams::default()
                },
                TODAY,
            ),
            Err(Error::NotFound(_))
        ));
    }

    // Malformed / empty-key subjects return Invalid uniformly on every read.
    for bad in [
        HistorySubject::artist_key(String::new()),
        HistorySubject::album_keys("a".into(), String::new()),
        HistorySubject::song_keys(String::new(), "t".into()),
    ] {
        let scope = HistoryScope {
            subject: Some(bad.clone()),
            ..HistoryScope::default()
        };
        assert!(matches!(
            history.heard_artists(
                listener,
                HeardListParams {
                    scope: Some(scope.clone()),
                    ..HeardListParams::default()
                },
                TODAY,
            ),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            history.history_span(
                listener,
                HistorySpanParams {
                    scope: Some(scope.clone()),
                    by: SpanGranularity::Month,
                    top: None,
                    layers: None,
                },
                TODAY,
            ),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            history.history_plays(
                listener,
                HistoryPlaysParams {
                    scope: Some(scope.clone()),
                    ..HistoryPlaysParams::default()
                },
                TODAY,
            ),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            history.history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(scope.clone()),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            ),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            history.history_session(
                listener,
                HistorySessionParams {
                    play_id: Some(any_session_start.into()),
                    subject: scope.subject,
                    ..HistorySessionParams::default()
                },
                TODAY,
            ),
            Err(Error::Invalid(_))
        ));
    }

    // Stream fallback case: simulate pre-rebuild unlinked plays (both a library-credited
    // play and a display-text-only credit play with no `play_event_artist` / `heard_artist`
    // rows). `history.stream` still names the artist.
    library
        .write(
            WriteRequest {
                method: "test.stream_fallback",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |w| {
                // Add a display-text-only artist credit (no `artist_credit_name` row) on
                // track 2 and remove `play_event_artist` + `heard_artist` rows so
                // `history.stream` uses both its library-artist and display-text fallbacks.
                w.connection().execute(
                    "INSERT INTO artist_credit (display_text, rev)
                     VALUES ('Unlinked Display Only', 1)",
                    [],
                )?;
                let text_credit_id = w.connection().last_insert_rowid();
                w.connection().execute(
                    "UPDATE track SET display_artist_credit_id = ?1
                     WHERE id = (SELECT track_id FROM play_event
                                 WHERE track_id IS NOT NULL ORDER BY id DESC LIMIT 1)",
                    [text_credit_id],
                )?;
                w.connection()
                    .execute("DELETE FROM play_event_artist", [])?;
                w.connection()
                    .execute("UPDATE play_event SET heard_album_id = NULL", [])?;
                w.connection().execute("DELETE FROM heard_album", [])?;
                w.connection().execute("DELETE FROM heard_artist", [])?;
                Ok(String::new())
            },
        )
        .unwrap();

    let stream = history.history_stream(listener, TODAY).unwrap();
    assert!(
        stream.artists.iter().any(|n| n == "Unlinked Display Only"),
        "expected stream fallback display-text artist name: {:?}",
        stream.artists
    );
}

#[test]
fn history_plays_long_session_600_and_over_4096_bound_stay_invariant() {
    use std::sync::Arc;

    // 1. 600-play (30-hour) continuous session: 3 minutes apart.
    let clock = Arc::new(crate::testing::FixedClock::at(NOW));
    let entropy = Arc::new(crate::OsEntropy);
    let servers = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (identity, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = crate::LibraryStore::create_in_memory(
        &identity,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    let base_600 = NOW - 40 * DAY;
    let records: Vec<ImportRecord> = (0..600i64)
        .map(|i| {
            let artist = if i == 595 {
                "Late Guest"
            } else {
                "Weekend Loop"
            };
            scrobble(
                base_600 + i * 3 * MINUTE,
                artist,
                None,
                &format!("Loop {i}"),
                u64::try_from(i).unwrap(),
            )
        })
        .collect();
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(records, base_600 - HOUR, NOW),
            full: false,
        })
        .unwrap();

    // Page forward 50 at a time from oldest to newest.
    let mut forward_ids = Vec::new();
    let mut true_start: Option<Id> = None;
    let mut after: Option<PlayCursor> = None;
    loop {
        let page = history
            .history_plays(
                listener,
                HistoryPlaysParams {
                    scope: if after.is_none() {
                        Some(HistoryScope {
                            from_date: Some("2020-01-01".into()),
                            ..HistoryScope::default()
                        })
                    } else {
                        None
                    },
                    after,
                    limit: Some(50),
                    ..HistoryPlaysParams::default()
                },
                TODAY,
            )
            .unwrap();
        for entry in &page.plays {
            if true_start.is_none() {
                assert!(entry.session_start);
                true_start = Some(entry.play.play_id);
            } else {
                assert!(!entry.session_start);
            }
            assert_eq!(entry.session_start_play_id, true_start);
            forward_ids.push(entry.play.play_id);
        }
        after = page.newer.map(|c| PlayCursor {
            played_at_ms: c.at_ms,
            play_id: c.play_id.into(),
        });
        if after.is_none() {
            break;
        }
    }
    assert_eq!(forward_ids.len(), 600);
    let true_start = true_start.unwrap();

    // Newest page alone must agree with every forward page on all 50 plays.
    let newest = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                limit: Some(50),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(newest.plays.len(), 50);
    for entry in &newest.plays {
        assert!(!entry.session_start);
        assert_eq!(entry.session_start_play_id, Some(true_start));
    }

    // `history.sessions` on play 595 carries `Some(true_start)`, `playCount: Some(600)`,
    // window [593..=597] (5 plays), session `omittedBefore: Some(593)` and `omittedAfter: Some(2)`.
    let sess = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("late guest".into())),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    let sm = &sess.sessions[0];
    assert_eq!(sm.session_start_play_id, Some(true_start));
    assert_eq!(sm.play_count, Some(600));
    assert_eq!(sm.matched_count, Some(1));
    assert_eq!(sm.omitted_before, Some(593));
    assert_eq!(sm.omitted_after, Some(2));
    assert_eq!(sm.plays.len(), 5);
    assert_eq!(sm.plays[0].position, Some(593));
    assert_eq!(sm.plays[0].omitted_before, None);
    assert!(
        sm.plays
            .iter()
            .all(|p| p.play.session_start_play_id == Some(true_start))
    );

    // `history.session` accepts ANY play in the session (`forward_ids[50]`) and pages
    // cleanly through all 600 plays starting from play 0.
    let open_600_p1 = history
        .history_session(
            listener,
            HistorySessionParams {
                play_id: Some(forward_ids[50].into()),
                limit: Some(500),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(open_600_p1.session_start_play_id, Some(true_start));
    assert_eq!(open_600_p1.play_count, Some(600));
    assert_eq!(open_600_p1.plays.len(), 500);
    assert!(open_600_p1.older_play_id.is_none());
    assert!(open_600_p1.newer_play_id.is_some());
    assert_eq!(open_600_p1.omitted_before, Some(0));
    assert_eq!(open_600_p1.omitted_after, Some(100));
    let open_600_p2 = history
        .history_session(
            listener,
            HistorySessionParams {
                after_play_id: open_600_p1.newer_play_id.map(Into::into),
                limit: Some(500),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(open_600_p2.plays.len(), 100);
    assert!(open_600_p2.older_play_id.is_some());
    assert!(open_600_p2.newer_play_id.is_none());
    assert_eq!(open_600_p2.omitted_before, Some(500));
    assert_eq!(open_600_p2.omitted_after, Some(0));
    assert_eq!(open_600_p2.plays[0].position, Some(500));
    assert_eq!(open_600_p2.plays[99].position, Some(599));

    // 2. Over-bound session: 4,110 plays (2 minutes apart, after a >1-day gap from the 600-play
    //    session), inserted directly via SQL for speed.
    let base_long = NOW - 10 * DAY;
    let (long_start_id, play_4096_id, play_4097_id, play_4109_id): (Id, Id, Id, Id) = {
        library
            .write(
                WriteRequest {
                    method: "test.seed_4110_session",
                    command: None,
                    client: None,
                }
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
                move |w| {
                    let conn = w.connection();
                    let lid: i64 = conn.query_row(
                        "SELECT id FROM listener WHERE public_uuid = ?1",
                        [listener.as_bytes()],
                        |r| r.get(0),
                    )?;
                    conn.execute(
                        "INSERT INTO heard_artist (name_key, name, rev)
                         VALUES ('marathon marker', 'Marathon Marker', 1)",
                        [],
                    )?;
                    let marker_ha = conn.last_insert_rowid();
                    conn.execute(
                        "WITH RECURSIVE seq(n) AS (
                           SELECT 0 UNION ALL SELECT n + 1 FROM seq WHERE n < 4109
                         )
                         INSERT INTO play_event
                           (public_uuid, listener_id, event_at_ms, local_date_ymd, local_hour,
                            local_dow, time_anchor, clock_basis, zone_basis, calendar_basis,
                            evidence_class, outcome, counts, count_basis, play_rule_version,
                            grouper_version, excluded, is_ours, rev)
                         SELECT randomblob(16), ?1, ?2 + n * 120000, 20261105, 0, 4,
                                'start', 'source_utc', 'assumed', 'zone', 'observed',
                                'listened', 1, 'source_verdict', 2, 7, 0, 0, 1
                         FROM seq",
                        (lid, base_long),
                    )?;
                    conn.execute(
                        "INSERT INTO play_event_artist
                           (heard_artist_id, play_event_id, listener_id, counted, local_date_ymd,
                            event_at_ms, rev)
                         SELECT ?1, pe.id, ?2, 1, pe.local_date_ymd, pe.event_at_ms, 1
                         FROM play_event pe
                         WHERE pe.listener_id = ?2 AND pe.event_at_ms = ?3",
                        (marker_ha, lid, base_long + 4109 * 120_000),
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();
        library
            .read(|c| {
                let mut stmt = c.prepare(
                    "SELECT public_uuid FROM play_event
                     WHERE event_at_ms >= ?1 ORDER BY event_at_ms ASC, public_uuid ASC",
                )?;
                let uuids: Vec<Id> = stmt
                    .query_map([base_long], |r| Ok(Id::from_bytes(r.get(0)?)))?
                    .collect::<Result<_, _>>()?;
                assert_eq!(uuids.len(), 4110);
                Ok((uuids[0], uuids[4096], uuids[4097], uuids[4109]))
            })
            .unwrap()
    };

    // Page straddling the 4,096 boundary (`aroundPlayId: play_4096_id`, limit 21 -> 4086..=4106):
    // every play <= 4096 carries `Some(long_start_id)`, every play > 4096 carries `None`.
    let straddle = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                around_play_id: Some(play_4096_id.into()),
                limit: Some(21),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    let idx_4096 = straddle
        .plays
        .iter()
        .position(|p| p.play.play_id == play_4096_id)
        .unwrap();
    let idx_4097 = straddle
        .plays
        .iter()
        .position(|p| p.play.play_id == play_4097_id)
        .unwrap();
    assert_eq!(idx_4097, idx_4096 + 1);
    assert!(!straddle.plays[idx_4096].session_start);
    assert_eq!(
        straddle.plays[idx_4096].session_start_play_id,
        Some(long_start_id)
    );
    assert!(!straddle.plays[idx_4097].session_start);
    assert_eq!(straddle.plays[idx_4097].session_start_play_id, None);

    // Reading the newest page alone agrees identically (`None` on play 4097..4109).
    let tail = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                limit: Some(20),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    for entry in &tail.plays {
        if entry.play.play_id == play_4096_id {
            assert_eq!(entry.session_start_play_id, Some(long_start_id));
        } else if entry.play.at_ms.unwrap() >= base_long + 4097 * 120_000 {
            assert!(!entry.session_start);
            assert_eq!(entry.session_start_play_id, None);
        }
    }

    // `history.sessions` matching play 4109 (past 4,096 from start):
    // omits `sessionStartPlayId`, `playCount`, `startedAtMs`, `omittedBefore` (unknown),
    // and reports `omittedAfter: Some(0)`.
    let over_sess = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("marathon marker".into())),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    let osm = &over_sess.sessions[0];
    assert_eq!(osm.session_start_play_id, None);
    assert_eq!(osm.play_count, None);
    assert_eq!(osm.started_at_ms, None);
    assert!(osm.ended_at_ms.is_some());
    assert_eq!(osm.omitted_before, None);
    assert_eq!(osm.omitted_after, Some(0));
    assert_eq!(osm.plays.len(), 3); // [4107, 4108, 4109]
    assert!(
        osm.plays
            .iter()
            .find(|p| p.play.play.play_id == play_4109_id)
            .unwrap()
            .play
            .session_start_play_id
            .is_none()
    );

    // Opening `long_start_id` via `history.session` and paging forward reaches ALL 4,110 plays
    // past the 4,096 walk bound with zero duplicates and `newer: None` at play 4109!
    let mut visited_long: Vec<(Id, Option<Id>, Option<u64>)> = Vec::new();
    let mut after: Option<PlayId> = None;
    loop {
        let page = history
            .history_session(
                listener,
                HistorySessionParams {
                    play_id: after.is_none().then(|| long_start_id.into()),
                    after_play_id: after,
                    limit: Some(500),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        if visited_long.is_empty() {
            assert_eq!(page.session_start_play_id, Some(long_start_id));
            assert_eq!(page.play_count, None);
            assert_eq!(page.started_at_ms, Some(base_long));
            assert_eq!(page.ended_at_ms, None);
            assert!(page.older_play_id.is_none());
            assert!(page.plays[0].play.session_start);
        }
        for p in &page.plays {
            visited_long.push((
                p.play.play.play_id,
                p.play.session_start_play_id,
                p.position,
            ));
        }
        after = page.newer_play_id.map(Into::into);
        if after.is_none() {
            break;
        }
    }
    assert_eq!(visited_long.len(), 4110);
    assert_eq!(
        visited_long[0],
        (long_start_id, Some(long_start_id), Some(0))
    );
    assert_eq!(
        visited_long[4096],
        (play_4096_id, Some(long_start_id), Some(4096))
    );
    assert_eq!(visited_long[4097], (play_4097_id, None, None));
    assert_eq!(visited_long[4109], (play_4109_id, None, None));

    // Opening from `play_4109_id` (>4,096 plays from start) returns a first page containing
    // `play_4109_id` with `olderPlayId: Some(...)` and `newerPlayId: None`, paging back to 0.
    let from_tail = history
        .history_session(
            listener,
            HistorySessionParams {
                play_id: Some(play_4109_id.into()),
                limit: Some(500),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(from_tail.plays.len(), 500);
    assert_eq!(
        from_tail.plays.last().unwrap().play.play.play_id,
        play_4109_id
    );
    assert!(from_tail.older_play_id.is_some());
    assert!(from_tail.newer_play_id.is_none());
    let mut back_visited: Vec<Id> = from_tail
        .plays
        .iter()
        .map(|p| p.play.play.play_id)
        .collect();
    back_visited.reverse();
    let mut before: Option<PlayId> = from_tail.older_play_id.map(Into::into);
    while let Some(id) = before {
        let p = history
            .history_session(
                listener,
                HistorySessionParams {
                    before_play_id: Some(id),
                    limit: Some(500),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        for row in p.plays.iter().rev() {
            back_visited.push(row.play.play.play_id);
        }
        before = p.older_play_id.map(Into::into);
    }
    back_visited.reverse();
    assert_eq!(back_visited.len(), 4110);
    assert_eq!(back_visited[0], long_start_id);
    assert_eq!(back_visited[4109], play_4109_id);
}

#[test]
fn unbound_capture_merged_queued_track_and_unbound_device_log_song_subject() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(2);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");

    // Pick two library tracks with distinct titles on the same artist's album.
    let (t1_id, t1_uuid, t2_id, t2_title, artist_name, source_id): (
        i64,
        [u8; 16],
        i64,
        String,
        String,
        i64,
    ) = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT ta.id, ta.public_uuid, ta.display_title, ac.display_text
                 FROM track ta
                 JOIN artist_credit ac ON ac.id = ta.display_artist_credit_id
                 WHERE ta.release_id = (SELECT min(id) FROM release)
                 ORDER BY ta.id
                 LIMIT 2",
            )?;
            let tracks: Vec<(i64, [u8; 16], String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<Result<_, _>>()?;
            assert_eq!(tracks.len(), 2);
            let sid: i64 = c.query_row("SELECT min(id) FROM source", [], |r| r.get(0))?;
            Ok((
                tracks[0].0,
                tracks[0].1,
                tracks[1].0,
                tracks[1].2.clone(),
                tracks[1].3.clone(),
                sid,
            ))
        })
        .unwrap();

    let t1_str = ritornel_contract::TrackId::from(Id::from_bytes(t1_uuid)).to_string();
    let cap_at = NOW - 5 * DAY;
    let dev_at = NOW - 4 * DAY;

    library
        .write(
            WriteRequest {
                method: "test.unbound_song_subject_cases",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                let c = w.connection();
                let rev = w.rev();
                let lid: i64 = c.query_row(
                    "SELECT id FROM listener WHERE public_uuid = ?1",
                    [listener.as_bytes()],
                    |r| r.get(0),
                )?;
                let server_id: i64 = c.query_row("SELECT min(id) FROM server", [], |r| r.get(0))?;

                // Merge track 1 -> track 2 (different title).
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'track', ?2, ?3)",
                    (t1_id, t2_id, rev),
                )?;

                // Unbound source item (current_recording_id = NULL) + revision for device_object.
                c.execute(
                    "INSERT INTO source_item
                       (public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
                     VALUES (randomblob(16), ?1, 'file', 'unbound-queued.flac', ?2, ?3)",
                    (source_id, cap_at, rev),
                )?;
                let unbound_si = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO source_item_revision
                       (source_item_id, revision_number, payload_hash, payload_zstd,
                        observed_at_ms, rev)
                     VALUES (?1, 1, randomblob(32), zeroblob(4), ?2, ?3)",
                    (unbound_si, cap_at, rev),
                )?;
                let unbound_sr = c.last_insert_rowid();

                // Case 1: Unbound capture whose queued track is the merged `t1_uuid`.
                c.execute(
                    "INSERT INTO history_endpoint
                       (public_uuid, kind, server_id, player_uuid, name, rev)
                     VALUES (randomblob(16), 'player', ?1, randomblob(16), 'desk', ?2)",
                    (server_id, rev),
                )?;
                let cap_ep = c.last_insert_rowid();
                let obs_uuid = Id::from_bytes([0xA1; 16]);
                let cap_rec = serde_json::json!({
                    "recordVersion": 1,
                    "observationId": ritornel_contract::ObservationId::from(obs_uuid),
                    "listenerId": ritornel_contract::ListenerId::from(listener),
                    "playedOnServerId":
                        ritornel_contract::ServerId::from(Id::from_bytes([0xC1; 16])),
                    "trackId": t1_str,
                    "audioAssetId":
                        ritornel_contract::AudioAssetId::from(Id::from_bytes([0xC2; 16])),
                    "copyKind": "local_master",
                    "sourceItemId":
                        ritornel_contract::SourceItemId::from(Id::from_bytes([0xC3; 16])),
                    "sourceRevisionNumber": 1,
                    "startedAtMs": cap_at,
                    "startedMonoMs": 1_000,
                    "bootId": ritornel_contract::BootId::from(Id::from_bytes([0xC4; 16])),
                    "startReason": "user_pick",
                    "startPositionMs": 0,
                    "trackDurationMs": 180_000,
                    "playedMs": 180_000,
                    "heardRanges": [[0, 180_000]],
                    "maxPositionMs": 180_000,
                    "seekCount": 0,
                    "pauseCount": 0,
                    "endPositionMs": 180_000,
                    "endReason": "finished",
                    "endedAtMs": cap_at + 180_000,
                    "contextKind": "manual",
                    "shuffle": false,
                })
                .to_string();
                c.execute(
                    "INSERT INTO history_observation
                       (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                        captured_at_ms, received_at_ms, zone_name, zone_basis, utc_offset_minutes,
                        local_date_ymd, local_hour, played_at_ms, ingested_at_revision,
                        record_version, record, rev)
                     VALUES (?1, ?2, ?1, 'capture', ?3, ?4, ?5, ?5, 'UTC', 'captured', 0,
                             20261110, 10, ?5, ?6, 1, ?7, ?6)",
                    (
                        obs_uuid.as_bytes(),
                        cap_ep,
                        unbound_si,
                        lid,
                        cap_at,
                        rev,
                        cap_rec,
                    ),
                )?;
                let cap_obs_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, source_item_id, event_at_ms, local_date_ymd,
                        local_hour, local_dow, zone_name, utc_offset_minutes, time_anchor,
                        clock_basis, zone_basis, calendar_basis, evidence_class, outcome, counts,
                        count_basis, play_rule_version, grouper_version, excluded, is_ours, rev)
                     VALUES (?1, ?2, ?3, ?4, 20261110, 10, 2, 'UTC', 0, 'start', 'hub_age',
                             'captured', 'zone', 'observed', 'listened', 1, 'play_rule', 2, 7, 0,
                             1, ?5)",
                    (&[0xB1_u8; 16][..], lid, unbound_si, cap_at, rev),
                )?;
                let cap_pe_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event_observation (play_event_id, observation_id, role, rev)
                     VALUES (?1, ?2, 'primary', ?3)",
                    (cap_pe_id, cap_obs_id, rev),
                )?;

                // Link primary artist via `heard_artist`.
                let t2_artist_id: i64 = c.query_row(
                    "SELECT acn.artist_id FROM track ta
                     JOIN artist_credit_name acn
                       ON acn.artist_credit_id = ta.display_artist_credit_id
                     WHERE ta.id = ?1 ORDER BY acn.position LIMIT 1",
                    [t2_id],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO heard_artist (artist_id, rev) VALUES (?1, ?2)",
                    (t2_artist_id, rev),
                )?;
                let ha_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted, local_date_ymd,
                        event_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1, 20261110, ?4, ?5)",
                    (ha_id, cap_pe_id, lid, cap_at, rev),
                )?;

                // Case 2: Unbound `device_log` play shown through `device_object.track_id = t2_id`.
                c.execute(
                    "INSERT INTO history_endpoint (public_uuid, kind, name, rev)
                     VALUES (randomblob(16), 'device_log', 'dap', ?1)",
                    [rev],
                )?;
                let dev_ep = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO device
                       (public_uuid, kind, family, removable, name, setup, listener_id,
                        endpoint_id, format_json, id3v1, layout, music_root, when_full,
                        on_connect, read_plays, scrobble_plays, log_clock, created_at_ms, rev)
                     VALUES (randomblob(16), 'portable', 'rockbox', 1, 'DAP', 'ready', ?1,
                             ?2, '{\"type\":\"lossless\",\"hiRes\":false}', 0, 'artist', 'Music',
                             'ask', 'nothing', 1, 0, 'utc', ?3, ?4)",
                    (lid, dev_ep, dev_at, rev),
                )?;
                let dev_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO device_epoch (device_id, number, root_uuid, started_at_ms, rev)
                     VALUES (?1, 1, randomblob(16), ?2, ?3)",
                    (dev_id, dev_at, rev),
                )?;
                let epoch_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO device_object
                       (device_id, epoch_id, track_id, source_item_id, source_revision_id,
                        object_key, projection_key, size_bytes, sampled_hash, file_hash,
                        written_at_ms, rev)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'Music/track.flac', randomblob(32), 1000,
                             randomblob(32), randomblob(32), ?6, ?7)",
                    (dev_id, epoch_id, t2_id, unbound_si, unbound_sr, dev_at, rev),
                )?;
                let dev_obj_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO device_read
                       (kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation,
                        file_hash, file_bytes, read_at_ms, host_server_id, rev)
                     VALUES ('device_log', ?1, randomblob(16), 0, 'playback.log', 1,
                             randomblob(32), 100, ?2, ?3, ?4)",
                    (dev_ep, dev_at, server_id, rev),
                )?;
                let dev_read_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO history_observation
                       (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                        captured_at_ms, received_at_ms, zone_basis, played_at_ms, device_read_id,
                        device_object_id, device_ended_at_ms, ingested_at_revision,
                        record_version, record, rev)
                     VALUES (randomblob(16), ?1, X'01', 'device_log', ?2, ?3, ?4, ?4, 'none', ?4,
                             ?5, ?6, ?4, ?7, 1, '{\"path\":\"Music/track.flac\"}', ?7)",
                    (
                        dev_ep,
                        unbound_si,
                        lid,
                        dev_at,
                        dev_read_id,
                        dev_obj_id,
                        rev,
                    ),
                )?;
                let dev_obs_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, source_item_id, event_at_ms, local_date_ymd,
                        local_hour, local_dow, zone_name, utc_offset_minutes, time_anchor,
                        clock_basis, zone_basis, calendar_basis, evidence_class, outcome, counts,
                        count_basis, play_rule_version, grouper_version, excluded, is_ours, rev)
                     VALUES (?1, ?2, ?3, ?4, 20261111, 10, 3, 'UTC', 0, 'end', 'device_wall',
                             'assumed', 'zone', 'observed', 'listened', 1, 'play_rule', 2, 7, 0,
                             1, ?5)",
                    (&[0xB2_u8; 16][..], lid, unbound_si, dev_at, rev),
                )?;
                let dev_pe_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event_observation (play_event_id, observation_id, role, rev)
                     VALUES (?1, ?2, 'primary', ?3)",
                    (dev_pe_id, dev_obs_id, rev),
                )?;
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted, local_date_ymd,
                        event_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1, 20261111, ?4, ?5)",
                    (ha_id, dev_pe_id, lid, dev_at, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let page = history
        .history_plays(listener, HistoryPlaysParams::default(), TODAY)
        .unwrap();
    assert_eq!(page.plays.len(), 2);

    // Case 1: Merged queued capture shows successor title & emits findable songSubject matching
    // `history.songs`.
    let cap_play = &page.plays[0];
    assert_eq!(cap_play.play.title.as_deref(), Some(t2_title.as_str()));
    let cap_subj = cap_play
        .play
        .song_subject
        .clone()
        .expect("merged queued capture must emit songSubject");
    assert_eq!(
        cap_subj,
        HistorySubject::song_keys(
            ritornel_domain::normalize::artist_key(&artist_name),
            ritornel_domain::normalize::title_key(&t2_title),
        )
    );
    assert!(cap_play.first_song_play);

    let songs = history
        .heard_songs(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert_eq!(songs.total, 1);
    assert_eq!(songs.songs[0].subject, cap_subj);
    let scoped_span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(cap_subj.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(scoped_span.plays, 1);
    let scoped_plays = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    subject: Some(cap_subj),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(scoped_plays.plays.len(), 1);
    assert_eq!(scoped_plays.plays[0].play.play_id, cap_play.play.play_id);

    // Case 2: Unbound `device_log` play shown via `device_object.track_id` keeps its display
    // title, omits `songSubject` (not findable via observation title), and sets
    // `firstSongPlay=false`.
    let dev_play = &page.plays[1];
    assert_eq!(dev_play.play.title.as_deref(), Some(t2_title.as_str()));
    assert_eq!(
        dev_play.play.song_subject, None,
        "unbound device_log play must not emit an unfindable songSubject"
    );
    assert!(!dev_play.first_song_play);
}

#[test]
fn history_sessions_windows_gaps_caps_and_uniform_matched() {
    use std::sync::Arc;

    let clock = Arc::new(crate::testing::FixedClock::at(NOW));
    let entropy = Arc::new(crate::OsEntropy);
    let servers = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = crate::LibraryStore::create_in_memory(
        &server,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    let day1 = ritornel_domain::history::start_of_day_ms(20260401, "UTC").unwrap();
    let mut records = Vec::new();
    let mut seq = 1u64;
    let mut push = |at_ms: i64, artist: &str, title: &str| {
        records.push(scrobble(at_ms, artist, Some("Album"), title, seq));
        seq += 1;
    };

    // Session A (400 plays, 3 min apart): far-apart matches at 50 & 350.
    let s_a = day1 + HOUR;
    for i in 0..400i64 {
        let artist = if i == 50 || i == 350 {
            "FarMatch"
        } else {
            "Filler"
        };
        push(s_a + i * 3 * MINUTE, artist, &format!("FA {i}"));
    }

    // Session B (20 plays, 3 min apart): overlapping/adjacent matches at 4 and 6 -> one merged
    // window [2..=8] with zero interior gap!
    let s_b = day1 + 2 * DAY;
    for i in 0..20i64 {
        let artist = if i == 4 || i == 6 {
            "FarMatch"
        } else {
            "Filler"
        };
        push(s_b + i * 3 * MINUTE, artist, &format!("FB {i}"));
    }

    // Session C (600 plays, 3 min apart): 60 evenly spaced matches (5, 15, ..., 595).
    // 60 windows * 5 plays = 300 plays > MAX_SESSION_PLAYS (200), so the per-session cap triggers!
    let s_c = day1 + 4 * DAY;
    for i in 0..600i64 {
        let artist = if i % 10 == 5 { "ManyCap" } else { "Filler" };
        push(s_c + i * 3 * MINUTE, artist, &format!("MC {i}"));
    }

    // 6 sessions of "RespCap", each with 20 spaced matches * 5 plays = 100 plays returned per
    // session (600 total > MAX_PLAYS = 500), so the whole-response cap triggers!
    for s_idx in 0..6i64 {
        let base = day1 + (8 + s_idx * 2) * DAY;
        for i in 0..210i64 {
            let artist = if (5..205).contains(&i) && (i - 5) % 10 == 0 {
                "RespCap"
            } else {
                "Filler"
            };
            push(base + i * 3 * MINUTE, artist, &format!("RC {s_idx}-{i}"));
        }
    }

    // Session D (crosses midnight 2026-04-25 23:50 -> 2026-04-26 00:05):
    // matches on BOTH sides of midnight (23:50 Sat, 00:05 Sun) to test uniform `matched`.
    let apr25 = ritornel_domain::history::start_of_day_ms(20260425, "UTC").unwrap();
    push(apr25 + 23 * HOUR + 45 * MINUTE, "Filler", "Pre");
    push(apr25 + 23 * HOUR + 50 * MINUTE, "NightPair", "Sat Match");
    push(apr25 + 24 * HOUR + 5 * MINUTE, "NightPair", "Sun Match");
    push(apr25 + 24 * HOUR + 10 * MINUTE, "Filler", "Post");

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(records, day1 - DAY, NOW),
            full: false,
        })
        .unwrap();

    // 1. Far-apart matches (50 & 350 in a 400-play session) + merged windows (4 & 6 in 20 plays).
    let far = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("farmatch".into())),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(far.sessions.len(), 2);

    // Session A: exact 2 windows [48..=52] and [348..=352].
    let sa = &far.sessions[0];
    assert_eq!(sa.play_count, Some(400));
    assert_eq!(sa.matched_count, Some(2));
    assert_eq!(sa.omitted_before, Some(48));
    assert_eq!(sa.omitted_after, Some(47));
    let positions: Vec<Option<u64>> = sa.plays.iter().map(|p| p.position).collect();
    assert_eq!(
        positions,
        vec![
            Some(48),
            Some(49),
            Some(50),
            Some(51),
            Some(52),
            Some(348),
            Some(349),
            Some(350),
            Some(351),
            Some(352),
        ]
    );
    assert_eq!(sa.plays[0].omitted_before, None);
    assert_eq!(sa.plays[1].omitted_before, None);
    assert_eq!(sa.plays[5].omitted_before, Some(295)); // 348 - 52 - 1 = 295!
    assert_eq!(sa.plays[6].omitted_before, None);
    assert_eq!(sa.plays[2].matched, Some(true));
    assert_eq!(sa.plays[7].matched, Some(true));
    assert_eq!(
        sa.plays.iter().filter(|p| p.matched == Some(true)).count(),
        2
    );

    // Session B: overlapping windows [2..=6] and [4..=8] merge cleanly to [2..=8].
    let sb = &far.sessions[1];
    assert_eq!(sb.play_count, Some(20));
    assert_eq!(sb.matched_count, Some(2));
    assert_eq!(sb.omitted_before, Some(2));
    assert_eq!(sb.omitted_after, Some(11));
    assert_eq!(sb.plays.len(), 7);
    assert_eq!(sb.plays[0].position, Some(2));
    assert!(sb.plays.iter().all(|p| p.omitted_before.is_none()));

    // 2. Per-session cap (MAX_SESSION_PLAYS = 200) actually triggers;
    //    `history.session` retrieves all 600 plays and all 60 matches!
    let many_subj = HistorySubject::artist_key("manycap".into());
    let many = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(many_subj.clone()),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(many.sessions.len(), 1);
    let sc = &many.sessions[0];
    assert_eq!(sc.play_count, Some(600));
    assert_eq!(sc.matched_count, Some(60));
    assert_eq!(sc.plays.len(), 200);
    assert_eq!(
        sc.plays.iter().filter(|p| p.matched == Some(true)).count(),
        40
    );
    assert_eq!(sc.omitted_before, Some(3));
    assert_eq!(sc.omitted_after, Some(202)); // last returned play is index 397 -> 600 - 398 = 202.

    // Open Session C via `history.session` and page to the end -> all 600 plays, all 60 matches!
    let mut full_c = Vec::new();
    let mut after: Option<PlayId> = None;
    loop {
        let p = history
            .history_session(
                listener,
                HistorySessionParams {
                    play_id: after
                        .is_none()
                        .then(|| sc.plays[0].play.play.play_id.into()),
                    subject: Some(many_subj.clone()),
                    after_play_id: after,
                    limit: Some(500),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        full_c.extend(p.plays);
        after = p.newer_play_id.map(Into::into);
        if after.is_none() {
            break;
        }
    }
    assert_eq!(full_c.len(), 600);
    assert_eq!(
        full_c.iter().filter(|p| p.matched == Some(true)).count(),
        60
    );

    // 3. Whole-response cap (MAX_PLAYS = 500) actually triggers across 6 * 100-play sessions!
    let rc_subj = HistorySubject::artist_key("respcap".into());
    let rc_p1 = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(rc_subj.clone()),
                    ..HistoryScope::default()
                }),
                limit: Some(10),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(rc_p1.sessions.len(), 5);
    assert_eq!(
        rc_p1.sessions.iter().map(|s| s.plays.len()).sum::<usize>(),
        500
    );
    assert!(rc_p1.older.is_some());
    let rc_p2 = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(rc_subj.clone()),
                    ..HistoryScope::default()
                }),
                before: rc_p1.older.map(|c| PlayCursor {
                    played_at_ms: c.at_ms,
                    play_id: c.play_id.into(),
                }),
                limit: Some(10),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(rc_p2.sessions.len(), 1);
    assert!(rc_p2.older.is_none());

    // `aroundPlayId` also respects the 500-play response cap without over-returning.
    let mid_rc_play = rc_p1.sessions[2].plays[0].play.play.play_id;
    let rc_around = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(rc_subj),
                    ..HistoryScope::default()
                }),
                around_play_id: Some(mid_rc_play.into()),
                limit: Some(10),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(rc_around.sessions.len(), 5);
    assert_eq!(
        rc_around
            .sessions
            .iter()
            .map(|s| s.plays.len())
            .sum::<usize>(),
        500
    );
    assert!(rc_around.older.is_some() || rc_around.newer.is_some());

    // 4. Uniform `matched` meaning: filtering by date (`2026-04-26`) OR by `timeOfWeek` (Sunday)
    //    selects Session D, and BOTH Saturday 23:50 and Sunday 00:05 plays of `NightPair` are
    //    flagged `matched: true` identically in `history.sessions` and `history.session`!
    let np_subj = HistorySubject::artist_key("nightpair".into());
    for scope in [
        HistoryScope {
            from_date: Some("2026-04-26".into()),
            to_date: Some("2026-04-26".into()),
            subject: Some(np_subj.clone()),
            time_of_week: None,
        },
        HistoryScope {
            from_date: None,
            to_date: None,
            subject: Some(np_subj.clone()),
            time_of_week: Some(TimeOfWeek {
                weekdays: Some(vec![Weekday::Sunday]),
                from_hour: None,
                to_hour: None,
            }),
        },
    ] {
        let res = history
            .history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(scope),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(res.sessions.len(), 1);
        let sd = &res.sessions[0];
        assert_eq!(sd.matched_count, Some(2));
        let flags: Vec<Option<bool>> = sd.plays.iter().map(|p| p.matched).collect();
        assert_eq!(
            flags,
            vec![Some(false), Some(true), Some(true), Some(false)]
        );

        let opened_d = history
            .history_session(
                listener,
                HistorySessionParams {
                    play_id: Some(sd.plays[2].play.play.play_id.into()),
                    subject: Some(np_subj.clone()),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        let open_flags: Vec<Option<bool>> = opened_d.plays.iter().map(|p| p.matched).collect();
        assert_eq!(open_flags, flags);
    }
}

#[test]
fn history_sessions_1200_play_single_session_and_bidirectional_paging_walk() {
    use std::sync::Arc;

    let clock = Arc::new(crate::testing::FixedClock::at(NOW));
    let entropy = Arc::new(crate::OsEntropy);
    let servers = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = crate::LibraryStore::create_in_memory(
        &server,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    // Part 1: One 1,200-play continuous session (3 min apart = 60 hours) with matches at
    // indices 50 and 1150, followed by 8 smaller mixed-shape sessions (9 sessions total).
    let base = NOW - 60 * DAY;
    let mut records = Vec::new();
    let mut seq = 1u64;
    let mut push = |at_ms: i64, artist: &str, album: &str, title: &str| {
        records.push(scrobble(at_ms, artist, Some(album), title, seq));
        seq += 1;
    };

    // Session 0: 1,200 plays, matches at 50 and 1,150.
    for i in 0..1200i64 {
        let (artist, album, title) = if i == 50 || i == 1150 {
            ("Beacon", "Lighthouse", "Signal")
        } else {
            ("Ocean", "Deep", "Wave")
        };
        push(base + i * 3 * MINUTE, artist, album, title);
    }

    // Sessions 1..=8: mixed shapes (1-play, 3-play, 7-play with 2 matches, 40-play clipped, etc.).
    let shapes: &[(usize, &[usize])] = &[
        (1, &[0]),
        (3, &[1]),
        (7, &[1, 5]),
        (25, &[12]),
        (2, &[0, 1]),
        (120, &[10, 100]),
        (5, &[4]),
        (9, &[0, 4, 8]),
    ];
    for (s_idx, &(len, match_idxs)) in shapes.iter().enumerate() {
        let s_start = base + (10 + s_idx as i64 * 3) * DAY;
        for i in 0..len {
            let (artist, album, title) = if match_idxs.contains(&i) {
                ("Beacon", "Lighthouse", "Signal")
            } else {
                ("Ocean", "Deep", "Wave")
            };
            push(s_start + i as i64 * 3 * MINUTE, artist, album, title);
        }
    }

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(records, base - DAY, NOW),
            full: false,
        })
        .unwrap();

    let beacon = HistorySubject::artist_key("beacon".into());

    // 1a. Ranked reads agree on exact play counts for the 1,200-play session + 8 mixed sessions
    //     (2 + 1 + 1 + 2 + 1 + 2 + 2 + 1 + 3 = 15 Beacon plays).
    let artists = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    subject: Some(beacon.clone()),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(artists.artists[0].heard.plays, 15);
    let albums = history
        .heard_albums(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    subject: Some(beacon.clone()),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(albums.albums[0].heard.plays, 15);
    let songs = history
        .heard_songs(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    subject: Some(beacon.clone()),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(songs.songs[0].heard.plays, 15);

    // 1b. Plain `history.plays` across the 1,200-play session sees ONE session with one start.
    let mut s0_ids = Vec::new();
    let mut after: Option<PlayCursor> = None;
    while s0_ids.len() < 1200 {
        let p = history
            .history_plays(
                listener,
                HistoryPlaysParams {
                    scope: if after.is_none() {
                        Some(HistoryScope {
                            from_date: Some("2020-01-01".into()),
                            ..HistoryScope::default()
                        })
                    } else {
                        None
                    },
                    after,
                    limit: Some(500),
                    ..HistoryPlaysParams::default()
                },
                TODAY,
            )
            .unwrap();
        for e in &p.plays {
            if s0_ids.len() < 1200 {
                if s0_ids.is_empty() {
                    assert!(e.session_start);
                } else {
                    assert!(!e.session_start);
                }
                s0_ids.push((e.play.play_id, e.session_start_play_id));
            }
        }
        after = p.newer.map(|c| PlayCursor {
            played_at_ms: c.at_ms,
            play_id: c.play_id.into(),
        });
    }
    let s0_start = s0_ids[0].0;
    assert!(s0_ids.iter().all(|(_, sid)| *sid == Some(s0_start)));

    // 1c. `history.session` opens the 1,200-play session from a mid-session play and pages to
    //     play 1,200 with exact totals, positions, and match flags.
    let mut opened_1200 = Vec::new();
    let mut s_after: Option<PlayId> = None;
    loop {
        let p = history
            .history_session(
                listener,
                HistorySessionParams {
                    play_id: s_after.is_none().then(|| s0_ids[50].0.into()),
                    subject: Some(beacon.clone()),
                    after_play_id: s_after,
                    limit: Some(500),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        if opened_1200.is_empty() {
            assert_eq!(p.session_start_play_id, Some(s0_start));
            assert_eq!(p.play_count, Some(1200));
            assert_eq!(p.matched_count, Some(2));
        }
        opened_1200.extend(p.plays);
        s_after = p.newer_play_id.map(Into::into);
        if s_after.is_none() {
            break;
        }
    }
    assert_eq!(opened_1200.len(), 1200);
    let matched_positions: Vec<Option<u64>> = opened_1200
        .iter()
        .filter(|p| p.matched == Some(true))
        .map(|p| p.position)
        .collect();
    assert_eq!(matched_positions, vec![Some(50), Some(1150)]);

    // Part 2: Bidirectional paging walk over all 9 sessions with limits 1, 2, 3, 7 and 50!
    // Every session must appear once in chronological order, never repeated, skipped or split,
    // and described identically across every limit and direction.
    type SessionSig = (
        Option<Id>,
        Option<u64>,
        Option<u64>,
        Option<i64>,
        Option<i64>,
        Option<u64>,
        Vec<(Id, Option<u64>, Option<u64>, Option<bool>)>,
        Option<u64>,
    );
    let sig = |s: &ritornel_history::HistorySessionEntry| -> SessionSig {
        (
            s.session_start_play_id,
            s.play_count,
            s.matched_count,
            s.started_at_ms,
            s.ended_at_ms,
            s.omitted_before,
            s.plays
                .iter()
                .map(|p| (p.play.play.play_id, p.position, p.omitted_before, p.matched))
                .collect(),
            s.omitted_after,
        )
    };

    let all_at_once = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(beacon.clone()),
                    ..HistoryScope::default()
                }),
                limit: Some(50),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(all_at_once.sessions.len(), 9);
    assert!(all_at_once.older.is_none() && all_at_once.newer.is_none());
    let canonical: Vec<SessionSig> = all_at_once.sessions.iter().map(sig).collect();
    // Session 0 in `history.sessions` has play_count=1200, 2 windows (10 plays), exact gaps!
    assert_eq!(canonical[0].0, Some(s0_start));
    assert_eq!(canonical[0].1, Some(1200));
    assert_eq!(canonical[0].2, Some(2));
    assert_eq!(canonical[0].5, Some(48));
    assert_eq!(canonical[0].6.len(), 10);
    assert_eq!(canonical[0].6[0].2, None);
    assert_eq!(canonical[0].6[5].2, Some(1095));
    assert_eq!(canonical[0].7, Some(47));

    for lim in [1u32, 2, 3, 7, 50] {
        // Backward walk (`before`) from newest to oldest.
        let mut back_pages: Vec<SessionSig> = Vec::new();
        let mut before: Option<PlayCursor> = None;
        let mut guard = 0;
        loop {
            guard += 1;
            assert!(guard <= 20, "backward paging loop for limit={lim}");
            let page = history
                .history_sessions(
                    listener,
                    HistorySessionsParams {
                        scope: Some(HistoryScope {
                            subject: Some(beacon.clone()),
                            ..HistoryScope::default()
                        }),
                        before,
                        limit: Some(lim),
                        ..HistorySessionsParams::default()
                    },
                    TODAY,
                )
                .unwrap();
            let mut chunk: Vec<SessionSig> = page.sessions.iter().map(sig).collect();
            chunk.reverse();
            back_pages.extend(chunk);
            before = page.older.map(|c| PlayCursor {
                played_at_ms: c.at_ms,
                play_id: c.play_id.into(),
            });
            if before.is_none() {
                break;
            }
        }
        back_pages.reverse();
        assert_eq!(back_pages, canonical, "backward mismatch for limit={lim}");

        // Forward walk (`after`) starting from oldest (via `fromDate`).
        let mut fwd_pages: Vec<SessionSig> = Vec::new();
        let mut after: Option<PlayCursor> = None;
        guard = 0;
        loop {
            guard += 1;
            assert!(guard <= 20, "forward paging loop for limit={lim}");
            let page = history
                .history_sessions(
                    listener,
                    HistorySessionsParams {
                        scope: Some(HistoryScope {
                            from_date: if after.is_none() {
                                Some("2020-01-01".into())
                            } else {
                                None
                            },
                            subject: Some(beacon.clone()),
                            ..HistoryScope::default()
                        }),
                        after,
                        limit: Some(lim),
                        ..HistorySessionsParams::default()
                    },
                    TODAY,
                )
                .unwrap();
            fwd_pages.extend(page.sessions.iter().map(sig));
            after = page.newer.map(|c| PlayCursor {
                played_at_ms: c.at_ms,
                play_id: c.play_id.into(),
            });
            if after.is_none() {
                break;
            }
        }
        assert_eq!(fwd_pages, canonical, "forward mismatch for limit={lim}");
    }

    // Part 3: Mid-session cursor probe! Passing `after` or `before` pointing to a play inside
    // Session 6 (120-play session with matches at 10 and 100) must skip Session 6 cleanly
    // without duplicating, splitting, or looping.
    let s6 = &all_at_once.sessions[6];
    assert_eq!(s6.play_count, Some(120));
    let mid_play = &s6.plays[2]; // match at index 10 (strictly inside session 6!)
    let mid_cursor = PlayCursor {
        played_at_ms: mid_play.play.play.at_ms,
        play_id: mid_play.play.play.play_id.into(),
    };
    let after_mid = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(beacon.clone()),
                    ..HistoryScope::default()
                }),
                after: Some(mid_cursor),
                limit: Some(2),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    let after_sigs: Vec<SessionSig> = after_mid.sessions.iter().map(sig).collect();
    assert_eq!(after_sigs, canonical[7..9]);

    let before_mid = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(beacon),
                    ..HistoryScope::default()
                }),
                before: Some(mid_cursor),
                limit: Some(2),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    let before_sigs: Vec<SessionSig> = before_mid.sessions.iter().map(sig).collect();
    assert_eq!(before_sigs, canonical[4..6]);
}

#[test]
fn history_sessions_edge_cases_uncounted_excluded_future_and_undated() {
    use std::sync::Arc;

    let clock = Arc::new(crate::testing::FixedClock::at(NOW));
    let entropy = Arc::new(crate::OsEntropy);
    let servers = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = crate::LibraryStore::create_in_memory(
        &server,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    let day1 = ritornel_domain::history::start_of_day_ms(20260701, "UTC").unwrap() + 10 * HOUR;
    let future_base = NOW + 3 * DAY;
    let records = vec![
        // Session 1: counted play, uncounted skip (same subject), excluded play (other artist),
        // counted play (same subject), all 5 minutes apart -> one 4-play session.
        scrobble(day1, "EdgeBand", Some("EdgeLP"), "One", 1),
        scrobble(day1 + 5 * MINUTE, "EdgeBand", Some("EdgeLP"), "Skip", 2),
        scrobble(day1 + 10 * MINUTE, "Other", Some("OtherLP"), "Excl", 3),
        scrobble(day1 + 15 * MINUTE, "EdgeBand", Some("EdgeLP"), "Two", 4),
        // Session 2: future-dated session (2 plays 5 min apart).
        scrobble(future_base, "EdgeBand", Some("EdgeLP"), "Tomorrow", 5),
        scrobble(
            future_base + 5 * MINUTE,
            "Other",
            Some("OtherLP"),
            "AfterTomorrow",
            6,
        ),
    ];
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(records, day1 - DAY, future_base + DAY),
            full: false,
        })
        .unwrap();

    let undated_uuid = Id::from_bytes([0xFE; 16]);
    library
        .write(
            WriteRequest {
                method: "test.session_edge_cases",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                let c = w.connection();
                let rev = w.rev();
                let lid: i64 = c.query_row("SELECT min(id) FROM listener", [], |r| r.get(0))?;
                let edge_ha: i64 = c.query_row(
                    "SELECT id FROM heard_artist WHERE name_key = 'edgeband'",
                    [],
                    |r| r.get(0),
                )?;
                // Mark play #2 uncounted (`counts = 0`).
                let skip_pe: i64 = c.query_row(
                    "SELECT id FROM play_event WHERE event_at_ms = ?1",
                    [day1 + 5 * MINUTE],
                    |r| r.get(0),
                )?;
                c.execute(
                    "UPDATE play_event SET counts = 0, outcome = 'skipped' WHERE id = ?1",
                    [skip_pe],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET counted = 0 WHERE play_event_id = ?1",
                    [skip_pe],
                )?;
                // Mark play #3 excluded (`excluded = 1`).
                let excl_pe: i64 = c.query_row(
                    "SELECT id FROM play_event WHERE event_at_ms = ?1",
                    [day1 + 10 * MINUTE],
                    |r| r.get(0),
                )?;
                c.execute(
                    "UPDATE play_event SET excluded = 1 WHERE id = ?1",
                    [excl_pe],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET counted = 0 WHERE play_event_id = ?1",
                    [excl_pe],
                )?;
                // Insert one undated play of EdgeBand (`event_at_ms IS NULL`).
                c.execute(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, clock_basis, time_anchor, zone_basis,
                        calendar_basis, evidence_class, outcome, counts, count_basis,
                        play_rule_version, grouper_version, excluded, is_ours, rev)
                     VALUES (?1, ?2, 'none', 'none', 'none', 'none', 'observed', 'listened', 1,
                             'source_verdict', 2, 7, 0, 1, ?3)",
                    (undated_uuid.as_bytes().as_slice(), lid, rev),
                )?;
                let und_pe = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted, rev)
                     VALUES (?1, ?2, ?3, 1, ?4)",
                    (edge_ha, und_pe, lid, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let edge_subj = HistorySubject::artist_key("edgeband".into());

    // Unbounded `history.sessions` returns all 3 sessions: undated (1 play), Session 1 (4 plays,
    // unbroken across uncounted + excluded), and future-dated Session 2 (2 plays).
    let unbounded = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(edge_subj.clone()),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(unbounded.sessions.len(), 3);

    // 1. Undated play session (oldest): 1 play, matched=true, timestamps=None.
    let s_und = &unbounded.sessions[0];
    assert_eq!(s_und.play_count, Some(1));
    assert_eq!(s_und.matched_count, Some(1));
    assert_eq!(s_und.started_at_ms, None);
    assert_eq!(s_und.ended_at_ms, None);
    assert_eq!(s_und.omitted_before, Some(0));
    assert_eq!(s_und.omitted_after, Some(0));
    assert_eq!(s_und.plays[0].play.play.play_id, undated_uuid);
    assert_eq!(s_und.plays[0].matched, Some(true));
    assert!(!s_und.plays[0].play.first_song_play && !s_und.plays[0].play.first_artist_play);

    // Opening the undated play via `history.session` works cleanly.
    let open_und = history
        .history_session(
            listener,
            HistorySessionParams {
                play_id: Some(undated_uuid.into()),
                subject: Some(edge_subj.clone()),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(open_und.play_count, Some(1));
    assert_eq!(open_und.matched_count, Some(1));
    assert_eq!(open_und.plays[0].play.play.play_id, undated_uuid);
    assert_eq!(open_und.plays[0].matched, Some(true));

    // 2. Session 1 (4 plays): uncounted play & excluded play appear inside the session and keep
    //    it unbroken; uncounted EdgeBand play is matched=true with first marks=false.
    let s1 = &unbounded.sessions[1];
    assert_eq!(s1.play_count, Some(4));
    assert_eq!(s1.matched_count, Some(3)); // One, Skip (uncounted), Two
    assert_eq!(s1.plays.len(), 4);
    assert_eq!(s1.plays[1].matched, Some(true));
    assert!(!s1.plays[1].play.play.counts);
    assert!(!s1.plays[1].play.first_song_play && !s1.plays[1].play.first_artist_play);
    assert!(s1.plays[2].play.play.excluded);
    assert_eq!(s1.plays[2].matched, Some(false));
    assert!(!s1.plays[2].play.first_song_play && !s1.plays[2].play.first_artist_play);

    // 3. Future-dated Session 2 (2 plays): included when unbounded, first marks=false,
    //    and excluded when date bounds are supplied.
    let s_fut = &unbounded.sessions[2];
    assert_eq!(s_fut.play_count, Some(2));
    assert_eq!(s_fut.matched_count, Some(1));
    assert!(!s_fut.plays[0].play.first_song_play && !s_fut.plays[0].play.first_artist_play);

    let bounded = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-01-01".into()),
                    to_date: Some("2027-12-31".into()),
                    subject: Some(edge_subj),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    // Date-bounded landing excludes undated and future-dated plays, returning only Session 1.
    assert_eq!(bounded.sessions.len(), 1);
    assert_eq!(bounded.sessions[0].play_count, Some(4));
}

#[test]
fn history_span_top_songs_bound_artist_roundtrip_and_deterministic_unbound_ties() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(3);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    // Pick a recording whose track we re-credit to a second library artist (leaving the
    // recording credited to the first library artist, who has zero plays).
    let (a1_uuid, rec_id, a2_credit_id, a2_name, album_title, track_title): (
        [u8; 16],
        i64,
        i64,
        String,
        String,
        String,
    ) = library
        .read(|c| {
            let (a1_id, a1_uuid, rec_id, album_title, track_title): (
                i64,
                [u8; 16],
                i64,
                String,
                String,
            ) = c.query_row(
                "SELECT a.id, a.public_uuid, r.id, rel.display_title, ta.display_title
                 FROM track ta
                 JOIN release rel ON rel.id = ta.release_id
                 JOIN recording r ON r.id = ta.recording_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id = r.display_artist_credit_id AND acn.position = 0
                 JOIN artist a ON a.id = acn.artist_id
                 ORDER BY ta.id LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
            let (a2_credit_id, a2_name): (i64, String) = c.query_row(
                "SELECT ac.id, ac.display_text
                 FROM artist_credit ac
                 JOIN artist_credit_name acn ON acn.artist_credit_id = ac.id AND acn.position = 0
                 WHERE acn.artist_id != ?1
                 ORDER BY ac.id LIMIT 1",
                [a1_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((
                a1_uuid,
                rec_id,
                a2_credit_id,
                a2_name,
                album_title,
                track_title,
            ))
        })
        .unwrap();

    // Re-credit the track (leaving recording credited to a1) and scrobble it under a2.
    library
        .write(
            WriteRequest {
                method: "test.diff_track_recording_credit",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                w.connection().execute(
                    "UPDATE track SET display_artist_credit_id = ?1 WHERE recording_id = ?2",
                    (a2_credit_id, rec_id),
                )?;
                ritornel_history::catalog_changed(w, None)?;
                Ok(String::new())
            },
        )
        .unwrap();

    let t0 = ritornel_domain::history::start_of_day_ms(20260510, "UTC").unwrap() + 12 * HOUR;
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![
                    scrobble(t0, &a2_name, Some(&album_title), &track_title, 1),
                    // Two unbound songs with identical play count (1) and display title ("Same")
                    // under distinct artist keys ("alpha" vs "beta") -> stable tie order!
                    scrobble(t0 + 10 * MINUTE, "Beta", Some("T"), "Same", 2),
                    scrobble(t0 + 20 * MINUTE, "Alpha", Some("T"), "Same", 3),
                ],
                t0 - HOUR,
                t0 + HOUR,
            ),
            full: false,
        })
        .unwrap();

    let span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Year,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Songs,
                    limit: Some(5),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let top = span.buckets[0].top.as_ref().unwrap();
    let bound_item = top
        .iter()
        .find(|i| {
            matches!(
                i.subject,
                HistorySubject::Song {
                    recording_id: Some(_),
                    ..
                }
            )
        })
        .expect("bound song in top");
    let rec_artist = bound_item
        .artist_subject
        .clone()
        .expect("bound song artistSubject");
    assert_eq!(
        rec_artist,
        HistorySubject::artist_id(Id::from_bytes(a1_uuid).into())
    );

    // Passing that emitted `artistSubject` (a library artist with zero plays) back to every
    // History read succeeds with an empty answer rather than NotFound!
    let round_span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(rec_artist.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Year,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(round_span.plays, 0);
    let round_sess = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(rec_artist),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(round_sess.sessions.is_empty());

    // Deterministic unbound-song tie order across repeated reads ("Alpha" before "Beta").
    let unbound_artists: Vec<&str> = top
        .iter()
        .filter(|i| i.name == "Same")
        .filter_map(|i| i.artist_name.as_deref())
        .collect();
    assert_eq!(unbound_artists, vec!["Alpha", "Beta"]);
}

#[test]
fn history_sessions_empty_landing_dates_and_all_music_scroll() {
    use std::sync::Arc;

    let clock = Arc::new(crate::testing::FixedClock::at(NOW));
    let entropy = Arc::new(crate::OsEntropy);
    let servers = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = crate::LibraryStore::create_in_memory(
        &server,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    let feb1 = ritornel_domain::history::start_of_day_ms(20260201, "UTC").unwrap() + 12 * HOUR;
    let feb15 = ritornel_domain::history::start_of_day_ms(20260215, "UTC").unwrap() + 12 * HOUR;
    let apr1 = ritornel_domain::history::start_of_day_ms(20260401, "UTC").unwrap() + 12 * HOUR;
    let apr10 = ritornel_domain::history::start_of_day_ms(20260410, "UTC").unwrap() + 8 * HOUR;

    let mut records = Vec::new();
    let mut seq = 1u64;
    let mut push = |at_ms: i64, artist: &str, title: &str| {
        records.push(scrobble(at_ms, artist, Some("LP"), title, seq));
        seq += 1;
    };
    // S1 (1 Feb): 3 plays, Sparse at index 1.
    push(feb1, "Warmup", "W1");
    push(feb1 + 4 * MINUTE, "Sparse", "Winter");
    push(feb1 + 8 * MINUTE, "Cooldown", "C1");
    // S_other (15 Feb): 2 plays, no Sparse.
    push(feb15, "Middle", "M1");
    push(feb15 + 4 * MINUTE, "Middle", "M2");
    // S2 (1 Apr): 3 plays, Sparse at index 1.
    push(apr1, "Warmup", "W2");
    push(apr1 + 4 * MINUTE, "Sparse", "Spring");
    push(apr1 + 8 * MINUTE, "Cooldown", "C2");
    // S_long (10 Apr): 220 plays of Other (tests MAX_SESSION_PLAYS=200 in subjectless mode).
    for i in 0..220i64 {
        push(apr10 + i * 3 * MINUTE, "LongBand", &format!("L{i}"));
    }

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(records, feb1 - DAY, NOW),
            full: false,
        })
        .unwrap();

    let sparse = HistorySubject::artist_key("sparse".into());
    let to_cur = |c: ritornel_history::PlayCursor| PlayCursor {
        played_at_ms: c.at_ms,
        play_id: c.play_id.into(),
    };

    // Landing on an empty day (1 Mar) AND an empty whole month (March) returns
    // both `older` (reaching 1 Feb) and `newer` (reaching 1 Apr) cursors.
    for (from_d, to_d) in [("2026-03-01", "2026-03-01"), ("2026-03-01", "2026-03-31")] {
        let empty = history
            .history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(HistoryScope {
                        from_date: Some(from_d.into()),
                        to_date: Some(to_d.into()),
                        subject: Some(sparse.clone()),
                        ..HistoryScope::default()
                    }),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert!(empty.sessions.is_empty(), "{from_d}..{to_d}");
        let older = empty.older.expect("older cursor on empty landing");
        let newer = empty.newer.expect("newer cursor on empty landing");

        let back = history
            .history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(HistoryScope {
                        subject: Some(sparse.clone()),
                        ..HistoryScope::default()
                    }),
                    before: Some(to_cur(older)),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(back.sessions.len(), 1);
        assert_eq!(back.sessions[0].started_at_ms, Some(feb1));
        assert!(back.older.is_none());
        assert!(back.newer.is_some());

        let fwd = history
            .history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(HistoryScope {
                        subject: Some(sparse.clone()),
                        ..HistoryScope::default()
                    }),
                    after: Some(to_cur(newer)),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(fwd.sessions.len(), 1);
        assert_eq!(fwd.sessions[0].started_at_ms, Some(apr1));
        assert!(fwd.older.is_some());
        assert!(fwd.newer.is_none());
    }

    // Landing strictly after all plays gives only `older`; strictly before gives only `newer`.
    let after_all = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-05-01".into()),
                    subject: Some(sparse.clone()),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(after_all.sessions.is_empty());
    assert!(after_all.older.is_some());
    assert!(after_all.newer.is_none());
    let before_all = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    to_date: Some("2026-01-15".into()),
                    subject: Some(sparse),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(before_all.sessions.is_empty());
    assert!(before_all.older.is_none());
    assert!(before_all.newer.is_some());

    // Shape 5: subjectless `history.sessions` returns all 4 whole sessions, caps the 220-play
    // session to its first 200 plays (`omittedBefore: Some(0)`, `omittedAfter: Some(20)`),
    // omits `matched` / `matchedCount`, pages both directions, and gives cursors on empty March.
    let all = history
        .history_sessions(listener, HistorySessionsParams::default(), TODAY)
        .unwrap();
    assert_eq!(all.sessions.len(), 4);
    assert!(all.older.is_none() && all.newer.is_none());
    for s in &all.sessions {
        assert_eq!(s.matched_count, None);
        assert_eq!(s.omitted_before, Some(0));
        assert!(
            s.plays
                .iter()
                .all(|p| p.matched.is_none() && p.omitted_before.is_none())
        );
    }
    assert_eq!(all.sessions[3].play_count, Some(220));
    assert_eq!(all.sessions[3].plays.len(), 200);
    assert_eq!(all.sessions[3].omitted_after, Some(20));

    // Bidirectional paging with limit=2 across subjectless sessions matches `all` identically.
    let p1 = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                limit: Some(2),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(p1.sessions.len(), 2);
    assert_eq!(p1.sessions[0].started_at_ms, Some(apr1));
    assert_eq!(p1.sessions[1].started_at_ms, Some(apr10));
    let p2 = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                before: p1.older.map(to_cur),
                limit: Some(2),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(p2.sessions.len(), 2);
    assert_eq!(p2.sessions[0].started_at_ms, Some(feb1));
    assert_eq!(p2.sessions[1].started_at_ms, Some(feb15));
    assert!(p2.older.is_none());
    let p_fwd = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                after: p2.newer.map(to_cur),
                limit: Some(2),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(p_fwd.sessions.len(), 2);
    assert_eq!(p_fwd.sessions[0].started_at_ms, Some(apr1));
    assert_eq!(p_fwd.sessions[1].started_at_ms, Some(apr10));

    // Empty March landing in subjectless mode returns cursors pointing at 15 Feb and 1 Apr!
    let empty_all = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-03-01".into()),
                    to_date: Some("2026-03-31".into()),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(empty_all.sessions.is_empty());
    let back_all = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                before: empty_all.older.map(to_cur),
                limit: Some(1),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(back_all.sessions[0].started_at_ms, Some(feb15));
    let fwd_all = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                after: empty_all.newer.map(to_cur),
                limit: Some(1),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(fwd_all.sessions[0].started_at_ms, Some(apr1));
}

#[test]
fn history_session_9000_anchor_far_from_start_cross_session_cursor_and_undated() {
    use std::sync::Arc;

    let clock = Arc::new(crate::testing::FixedClock::at(NOW));
    let entropy = Arc::new(crate::OsEntropy);
    let servers = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = crate::LibraryStore::create_in_memory(
        &server,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&library, listener, "UTC");

    let base_9k = NOW - 30 * DAY;
    let base_y = NOW - 2 * DAY;
    let undated_uuid = Id::from_bytes([0xD4; 16]);
    library
        .write(
            WriteRequest {
                method: "test.seed_9000_and_cross",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                let c = w.connection();
                let rev = w.rev();
                let lid: i64 = c.query_row(
                    "SELECT id FROM listener WHERE public_uuid = ?1",
                    [listener.as_bytes()],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO heard_artist (name_key, name, rev)
                     VALUES ('longwalk', 'LongWalk', ?1)",
                    [rev],
                )?;
                let ha = c.last_insert_rowid();
                // 9,000-play continuous session (2 min apart).
                c.execute(
                    "WITH RECURSIVE seq(n) AS (
                       SELECT 0 UNION ALL SELECT n + 1 FROM seq WHERE n < 8999
                     )
                     INSERT INTO play_event
                       (public_uuid, listener_id, event_at_ms, local_date_ymd, local_hour,
                        local_dow, time_anchor, clock_basis, zone_basis, calendar_basis,
                        evidence_class, outcome, counts, count_basis, play_rule_version,
                        grouper_version, excluded, is_ours, rev)
                     SELECT randomblob(16), ?1, ?2 + n * 120000, 20261015, 0, 4,
                            'start', 'source_utc', 'assumed', 'zone', 'observed',
                            'listened', 1, 'source_verdict', 2, 7, 0, 0, ?3
                     FROM seq",
                    (lid, base_9k, rev),
                )?;
                for idx in [5i64, 8995i64] {
                    c.execute(
                        "INSERT INTO play_event_artist
                           (heard_artist_id, play_event_id, listener_id, counted, local_date_ymd,
                            event_at_ms, rev)
                         SELECT ?1, pe.id, ?2, 1, pe.local_date_ymd, pe.event_at_ms, ?3
                         FROM play_event pe
                         WHERE pe.listener_id = ?2 AND pe.event_at_ms = ?4",
                        (ha, lid, rev, base_9k + idx * 120_000),
                    )?;
                }
                // Second separate 5-play session Y.
                c.execute(
                    "WITH RECURSIVE seq(n) AS (
                       SELECT 0 UNION ALL SELECT n + 1 FROM seq WHERE n < 4
                     )
                     INSERT INTO play_event
                       (public_uuid, listener_id, event_at_ms, local_date_ymd, local_hour,
                        local_dow, time_anchor, clock_basis, zone_basis, calendar_basis,
                        evidence_class, outcome, counts, count_basis, play_rule_version,
                        grouper_version, excluded, is_ours, rev)
                     SELECT randomblob(16), ?1, ?2 + n * 120000, 20261110, 0, 2,
                            'start', 'source_utc', 'assumed', 'zone', 'observed',
                            'listened', 1, 'source_verdict', 2, 7, 0, 0, ?3
                     FROM seq",
                    (lid, base_y, rev),
                )?;
                // One undated play.
                c.execute(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, clock_basis, time_anchor, zone_basis,
                        calendar_basis, evidence_class, outcome, counts, count_basis,
                        play_rule_version, grouper_version, excluded, is_ours, rev)
                     VALUES (?1, ?2, 'none', 'none', 'none', 'none', 'observed', 'listened', 1,
                             'source_verdict', 2, 7, 0, 1, ?3)",
                    (undated_uuid.as_bytes().as_slice(), lid, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let (uuids_9k, uuids_y): (Vec<Id>, Vec<Id>) = library
        .read(|c| {
            let mut s1 = c.prepare(
                "SELECT public_uuid FROM play_event
                 WHERE event_at_ms >= ?1 AND event_at_ms < ?2
                 ORDER BY event_at_ms ASC, public_uuid ASC",
            )?;
            let a = s1
                .query_map((base_9k, base_y), |r| Ok(Id::from_bytes(r.get(0)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            let mut s2 = c.prepare(
                "SELECT public_uuid FROM play_event
                 WHERE event_at_ms >= ?1 ORDER BY event_at_ms ASC, public_uuid ASC",
            )?;
            let b = s2
                .query_map([base_y], |r| Ok(Id::from_bytes(r.get(0)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok((a, b))
        })
        .unwrap();
    assert_eq!(uuids_9k.len(), 9000);
    assert_eq!(uuids_y.len(), 5);

    let longwalk = HistorySubject::artist_key("longwalk".into());

    // Opening the 9,000-play session at play 6,000 returns a page containing play 6,000
    // with `olderPlayId` and `newerPlayId`, and paging both ways visits all 9,000 plays once.
    let first = history
        .history_session(
            listener,
            HistorySessionParams {
                play_id: Some(uuids_9k[6000].into()),
                subject: Some(longwalk.clone()),
                limit: Some(500),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(first.plays.len(), 500);
    assert!(
        first
            .plays
            .iter()
            .any(|p| p.play.play.play_id == uuids_9k[6000])
    );
    assert_eq!(first.session_start_play_id, None);
    assert_eq!(first.play_count, None);
    assert_eq!(first.matched_count, None);
    assert_eq!(first.started_at_ms, None);
    assert!(first.ended_at_ms.is_some()); // 8999 - 6000 = 2999 <= 4096
    assert!(first.older_play_id.is_some());
    assert!(first.newer_play_id.is_some());

    let mut earlier_ids = Vec::new();
    let mut earlier_matched = Vec::new();
    let mut before: Option<PlayId> = first.older_play_id.map(Into::into);
    while let Some(id) = before {
        let p = history
            .history_session(
                listener,
                HistorySessionParams {
                    subject: Some(longwalk.clone()),
                    before_play_id: Some(id),
                    limit: Some(500),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(p.play_count, None);
        assert_eq!(p.matched_count, None);
        for row in p.plays.iter().rev() {
            earlier_ids.push(row.play.play.play_id);
            if row.matched == Some(true) {
                earlier_matched.push(row.play.play.play_id);
            }
        }
        before = p.older_play_id.map(Into::into);
    }
    earlier_ids.reverse();
    let mut later_ids = Vec::new();
    let mut later_matched = Vec::new();
    let mut after: Option<PlayId> = first.newer_play_id.map(Into::into);
    while let Some(id) = after {
        let p = history
            .history_session(
                listener,
                HistorySessionParams {
                    subject: Some(longwalk.clone()),
                    after_play_id: Some(id),
                    limit: Some(500),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(p.play_count, None);
        assert_eq!(p.matched_count, None);
        for row in &p.plays {
            later_ids.push(row.play.play.play_id);
            if row.matched == Some(true) {
                later_matched.push(row.play.play.play_id);
            }
        }
        after = p.newer_play_id.map(Into::into);
    }
    let mut all_visited = earlier_ids;
    all_visited.extend(first.plays.iter().map(|p| p.play.play.play_id));
    all_visited.extend(later_ids);
    assert_eq!(all_visited, uuids_9k);
    assert_eq!(earlier_matched, vec![uuids_9k[5]]);
    assert_eq!(later_matched, vec![uuids_9k[8995]]);

    // A session of more than 8,192 plays with matches at 5 and 8,995 comes back as
    // two `HistorySession` entries in `history.sessions`, each omitting unknown totals/gaps.
    let split_9k = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(longwalk),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(split_9k.sessions.len(), 2);
    assert_eq!(
        split_9k.sessions[0].session_start_play_id,
        Some(uuids_9k[0])
    );
    assert_eq!(split_9k.sessions[0].play_count, None);
    assert_eq!(split_9k.sessions[0].matched_count, None);
    assert_eq!(split_9k.sessions[0].omitted_before, Some(3));
    assert_eq!(split_9k.sessions[0].omitted_after, None);
    assert_eq!(split_9k.sessions[1].session_start_play_id, None);
    assert_eq!(split_9k.sessions[1].play_count, None);
    assert_eq!(split_9k.sessions[1].matched_count, None);
    assert_eq!(split_9k.sessions[1].omitted_before, None);
    assert_eq!(split_9k.sessions[1].omitted_after, Some(2));

    // `history.session` names the session exactly one way (`playId`,
    // `beforePlayId`, or `afterPlayId`); combining `playId` with an anchor,
    // sending none of them, sending both anchors, or sending `untilPlayId`
    // without an anchor is `Invalid`.
    for bad in [
        HistorySessionParams {
            play_id: Some(uuids_9k[0].into()),
            after_play_id: Some(uuids_9k[0].into()),
            limit: Some(50),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            play_id: Some(uuids_y[0].into()),
            before_play_id: Some(uuids_y[0].into()),
            limit: Some(50),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            limit: Some(50),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            before_play_id: Some(uuids_y[0].into()),
            after_play_id: Some(uuids_9k[0].into()),
            limit: Some(50),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            play_id: Some(uuids_9k[0].into()),
            until_play_id: Some(uuids_9k[10].into()),
            limit: Some(50),
            ..HistorySessionParams::default()
        },
    ] {
        assert!(
            matches!(
                history.history_session(listener, bad, TODAY),
                Err(Error::Invalid(_))
            ),
            "history.session must reject invalid selector combination"
        );
    }

    // Undated anchor page carries no totals (`playCount: None`).
    let und_anchor_page = history
        .history_session(
            listener,
            HistorySessionParams {
                after_play_id: Some(undated_uuid.into()),
                limit: Some(50),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(und_anchor_page.plays.is_empty());
    assert_eq!(und_anchor_page.play_count, None);
    assert_eq!(und_anchor_page.matched_count, None);
    assert_eq!(und_anchor_page.omitted_before, Some(0));
    assert_eq!(und_anchor_page.omitted_after, Some(0));
    assert!(und_anchor_page.older_play_id.is_none() && und_anchor_page.newer_play_id.is_none());
}

#[test]
fn history_session_exact_4096_walk_edges_and_5000_play_asymmetry() {
    use std::sync::Arc;

    let clock = Arc::new(crate::testing::FixedClock::at(NOW));
    let entropy = Arc::new(crate::OsEntropy);
    let servers = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = crate::LibraryStore::create_in_memory(
        &server,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&library, listener, "UTC");

    // Three isolated sessions: exact 4,097 plays (0..=4096), exact 4,098 plays (0..=4097),
    // and 5,000 plays (0..5000).
    let base_4097 = NOW - 60 * DAY;
    let base_4098 = NOW - 40 * DAY;
    let base_5000 = NOW - 20 * DAY;
    library
        .write(
            WriteRequest {
                method: "test.seed_4096_edges",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                let c = w.connection();
                let rev = w.rev();
                let lid: i64 = c.query_row(
                    "SELECT id FROM listener WHERE public_uuid = ?1",
                    [listener.as_bytes()],
                    |r| r.get(0),
                )?;
                let seed = |base: i64,
                            count: i64,
                            date: i64,
                            markers: &[(&str, i64)]|
                 -> Result<(), crate::Error> {
                    c.execute(
                        "WITH RECURSIVE seq(n) AS (
                           SELECT 0 UNION ALL SELECT n + 1 FROM seq WHERE n < ?4
                         )
                         INSERT INTO play_event
                           (public_uuid, listener_id, event_at_ms, local_date_ymd, local_hour,
                            local_dow, time_anchor, clock_basis, zone_basis, calendar_basis,
                            evidence_class, outcome, counts, count_basis, play_rule_version,
                            grouper_version, excluded, is_ours, rev)
                         SELECT randomblob(16), ?1, ?2 + n * 120000, ?3, 0, 4,
                                'start', 'source_utc', 'assumed', 'zone', 'observed',
                                'listened', 1, 'source_verdict', 2, 7, 0, 0, ?5
                         FROM seq",
                        (lid, base, date, count - 1, rev),
                    )?;
                    for &(name, idx) in markers {
                        let key = name.to_ascii_lowercase();
                        let ha: i64 = match c.query_row(
                            "SELECT id FROM heard_artist WHERE name_key = ?1",
                            [key.as_str()],
                            |r| r.get(0),
                        ) {
                            Ok(id) => id,
                            Err(_) => {
                                c.execute(
                                    "INSERT INTO heard_artist (name_key, name, rev)
                                     VALUES (?1, ?2, ?3)",
                                    (key.as_str(), name, rev),
                                )?;
                                c.last_insert_rowid()
                            }
                        };
                        c.execute(
                            "INSERT INTO play_event_artist
                               (heard_artist_id, play_event_id, listener_id, counted,
                                local_date_ymd, event_at_ms, rev)
                             SELECT ?1, pe.id, ?2, 1, pe.local_date_ymd, pe.event_at_ms, ?3
                             FROM play_event pe
                             WHERE pe.listener_id = ?2 AND pe.event_at_ms = ?4",
                            (ha, lid, rev, base + idx * 120_000),
                        )?;
                    }
                    Ok(())
                };
                seed(base_4097, 4097, 20260915, &[("EdgeA", 0), ("EdgeB", 4096)])?;
                seed(base_4098, 4098, 20261005, &[("OverA", 0), ("OverB", 4097)])?;
                seed(base_5000, 5000, 20261025, &[("FiveK", 5), ("FiveK", 4995)])?;
                Ok(String::new())
            },
        )
        .unwrap();

    let load_ids = |lo: i64, hi: i64| -> Vec<Id> {
        library
            .read(|c| {
                let mut s = c.prepare(
                    "SELECT public_uuid FROM play_event
                     WHERE event_at_ms >= ?1 AND event_at_ms < ?2
                     ORDER BY event_at_ms ASC, public_uuid ASC",
                )?;
                Ok(s.query_map((lo, hi), |r| Ok(Id::from_bytes(r.get(0)?)))?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap()
    };
    let ids_4097 = load_ids(base_4097, base_4098);
    let ids_4098 = load_ids(base_4098, base_5000);
    let ids_5000 = load_ids(base_5000, NOW);
    assert_eq!(ids_4097.len(), 4097);
    assert_eq!(ids_4098.len(), 4098);
    assert_eq!(ids_5000.len(), 5000);

    // 1. Exact 4,097-play session (max distance = 4,096 = MAX_SESSION_WALK):
    //    both back-walk and forward-walk reach the true ends with exact totals & position=4096.
    let edge_b = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("edgeb".into())),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    let sb = &edge_b.sessions[0];
    assert_eq!(sb.session_start_play_id, Some(ids_4097[0]));
    assert_eq!(sb.play_count, Some(4097));
    assert_eq!(sb.matched_count, Some(1));
    assert!(sb.started_at_ms.is_some() && sb.ended_at_ms.is_some());
    assert_eq!(sb.omitted_before, Some(4094));
    assert_eq!(sb.omitted_after, Some(0));
    let last_b = sb.plays.last().unwrap();
    assert_eq!(last_b.position, Some(4096));
    assert_eq!(last_b.play.session_start_play_id, Some(ids_4097[0]));

    let edge_a = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("edgea".into())),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    let sa = &edge_a.sessions[0];
    assert_eq!(sa.session_start_play_id, Some(ids_4097[0]));
    assert_eq!(sa.play_count, Some(4097));
    assert_eq!(sa.matched_count, Some(1));
    assert_eq!(sa.omitted_before, Some(0));
    assert_eq!(sa.omitted_after, Some(4094));

    let open_4097 = history
        .history_session(
            listener,
            HistorySessionParams {
                play_id: Some(ids_4097[4096].into()),
                subject: Some(HistorySubject::artist_key("edgeb".into())),
                limit: Some(50),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(open_4097.session_start_play_id, Some(ids_4097[0]));
    assert_eq!(open_4097.play_count, Some(4097));
    assert_eq!(open_4097.matched_count, Some(1));

    // `walk_session_start` on exact play 4,096 returns `Some(ids_4097[0])`.
    let plays_at_4096 = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                around_play_id: Some(ids_4097[4096].into()),
                limit: Some(1),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(
        plays_at_4096.plays[0].session_start_play_id,
        Some(ids_4097[0])
    );

    // 2. Exact 4,098-play session (distance = 4,097 = MAX_SESSION_WALK + 1):
    //    hits the bound on the far side and omits `playCount`, `matchedCount`, and far-side gap.
    let over_b = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("overb".into())),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    let ob = &over_b.sessions[0];
    assert_eq!(ob.session_start_play_id, None);
    assert_eq!(ob.play_count, None);
    assert_eq!(ob.matched_count, None);
    assert_eq!(ob.started_at_ms, None);
    assert!(ob.ended_at_ms.is_some());
    assert_eq!(ob.omitted_before, None);
    assert_eq!(ob.omitted_after, Some(0));
    assert_eq!(ob.plays.last().unwrap().position, None);
    assert_eq!(ob.plays.last().unwrap().play.session_start_play_id, None);

    let over_a = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("overa".into())),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    let oa = &over_a.sessions[0];
    assert_eq!(oa.session_start_play_id, Some(ids_4098[0]));
    assert_eq!(oa.play_count, None);
    assert_eq!(oa.matched_count, None);
    assert!(oa.started_at_ms.is_some());
    assert_eq!(oa.ended_at_ms, None);
    assert_eq!(oa.omitted_before, Some(0));
    assert_eq!(oa.omitted_after, None);

    let open_4098_start = history
        .history_session(
            listener,
            HistorySessionParams {
                play_id: Some(ids_4098[0].into()),
                subject: Some(HistorySubject::artist_key("overa".into())),
                limit: Some(50),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(open_4098_start.play_count, None);
    assert_eq!(open_4098_start.matched_count, None);
    assert_eq!(open_4098_start.ended_at_ms, None);

    let plays_at_4097 = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                around_play_id: Some(ids_4098[4097].into()),
                limit: Some(1),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(plays_at_4097.plays[0].session_start_play_id, None);

    //    A page from an anchor counts what remains past it, up to the same bound:
    //    of 4,098 plays, the anchor and a page of one leave exactly 4,096.
    let page_from = |after: Option<Id>, before: Option<Id>| {
        let params = HistorySessionParams {
            after_play_id: after.map(Into::into),
            before_play_id: before.map(Into::into),
            limit: Some(1),
            ..HistorySessionParams::default()
        };
        history.history_session(listener, params, TODAY).unwrap()
    };
    let after_first = page_from(Some(ids_4098[0]), None);
    assert_eq!(after_first.omitted_after, Some(4096));
    assert!(after_first.ended_at_ms.is_some());
    let before_last = page_from(None, Some(ids_4098[4097]));
    assert_eq!(before_last.omitted_before, Some(4096));
    assert_eq!(before_last.session_start_play_id, Some(ids_4098[0]));
    //    One play more is past it.
    let after_one_more = page_from(Some(ids_5000[901]), None);
    assert_eq!(after_one_more.omitted_after, None);
    assert_eq!(after_one_more.ended_at_ms, None);
    let before_one_more = page_from(None, Some(ids_5000[4098]));
    assert_eq!(before_one_more.omitted_before, None);
    assert_eq!(before_one_more.session_start_play_id, None);

    // 3. A 5,000-play session reads differently from each direction:
    //    forward anchors on match 5 (`sessionStartPlayId` present, `omittedAfter: None`);
    //    backward anchors on match 4,995 (`sessionStartPlayId: None`, `omittedBefore: None`).
    let fivek = HistorySubject::artist_key("fivek".into());
    let fwd_5k = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-10-20".into()),
                    subject: Some(fivek.clone()),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(fwd_5k.sessions.len(), 1);
    assert_eq!(fwd_5k.sessions[0].session_start_play_id, Some(ids_5000[0]));
    assert!(fwd_5k.sessions[0].started_at_ms.is_some());
    assert_eq!(fwd_5k.sessions[0].omitted_before, Some(3));
    assert_eq!(fwd_5k.sessions[0].ended_at_ms, None);
    assert_eq!(fwd_5k.sessions[0].omitted_after, None);
    assert_eq!(fwd_5k.sessions[0].play_count, None);
    assert_eq!(fwd_5k.sessions[0].matched_count, None);

    let back_5k = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(fivek),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(back_5k.sessions.len(), 1);
    assert_eq!(back_5k.sessions[0].session_start_play_id, None);
    assert_eq!(back_5k.sessions[0].started_at_ms, None);
    assert_eq!(back_5k.sessions[0].omitted_before, None);
    assert!(back_5k.sessions[0].ended_at_ms.is_some());
    assert_eq!(back_5k.sessions[0].omitted_after, Some(2));
    assert_eq!(back_5k.sessions[0].play_count, None);
    assert_eq!(back_5k.sessions[0].matched_count, None);
}

#[test]
fn merged_recording_and_heavy_unbound_artist_agree_across_history_reads() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(3);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();

    // Pick two distinct recordings in the library, scrobble both, then merge old -> new via
    // `entity_successor` WITHOUT rewriting `play_event.recording_id`.
    struct RecRow {
        id: i64,
        uuid: [u8; 16],
        artist: String,
        album: String,
        title: String,
    }
    let (old_rec, new_rec): (RecRow, RecRow) = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT r.id, r.public_uuid, ac.display_text, rel.display_title, ta.display_title
                 FROM track ta
                 JOIN release rel ON rel.id = ta.release_id
                 JOIN recording r ON r.id = ta.recording_id
                 JOIN artist_credit ac ON ac.id = r.display_artist_credit_id
                 GROUP BY r.id
                 ORDER BY r.id
                 LIMIT 2",
            )?;
            let mut rows: Vec<RecRow> = stmt
                .query_map([], |r| {
                    Ok(RecRow {
                        id: r.get(0)?,
                        uuid: r.get(1)?,
                        artist: r.get(2)?,
                        album: r.get(3)?,
                        title: r.get(4)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
            let second = rows.pop().unwrap();
            let first = rows.pop().unwrap();
            Ok((first, second))
        })
        .unwrap();
    let (old_id, old_uuid, old_artist, old_album, old_title) = (
        old_rec.id,
        old_rec.uuid,
        old_rec.artist,
        old_rec.album,
        old_rec.title,
    );
    let (new_id, new_uuid, new_artist, new_album, new_title) = (
        new_rec.id,
        new_rec.uuid,
        new_rec.artist,
        new_rec.album,
        new_rec.title,
    );

    let day1 = ritornel_domain::history::start_of_day_ms(20260501, "UTC").unwrap() + 12 * HOUR;
    let day2 = day1 + 2 * DAY;
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![
                    scrobble(day1, &old_artist, Some(&old_album), &old_title, 1),
                    scrobble(
                        day1 + 5 * MINUTE,
                        &old_artist,
                        Some(&old_album),
                        &old_title,
                        2,
                    ),
                    scrobble(day2, &new_artist, Some(&new_album), &new_title, 3),
                ],
                day1 - DAY,
                NOW,
            ),
            full: false,
        })
        .unwrap();

    // Mark the second old play uncounted, and merge `old_id -> new_id` leaving
    // `play_event.recording_id` pointing at `old_id`.
    library
        .write(
            WriteRequest {
                method: "test.merge_recording_without_rewriting_plays",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                let c = w.connection();
                let rev = w.rev();
                c.execute(
                    "UPDATE play_event SET counts = 0, outcome = 'skipped' WHERE event_at_ms = ?1",
                    [day1 + 5 * MINUTE],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET counted = 0
                     WHERE play_event_id IN (SELECT id FROM play_event WHERE event_at_ms = ?1)",
                    [day1 + 5 * MINUTE],
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (old_id, new_id, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let canonical_subj = HistorySubject::song_recording(Id::from_bytes(new_uuid).into());
    let old_subj = HistorySubject::song_recording(Id::from_bytes(old_uuid).into());

    for subj in [&canonical_subj, &old_subj] {
        // `history.plays` sees all 3 plays (2 counted + 1 uncounted), stamped with canonical_subj.
        let plays = history
            .history_plays(
                listener,
                HistoryPlaysParams {
                    scope: Some(HistoryScope {
                        subject: Some(subj.clone()),
                        ..HistoryScope::default()
                    }),
                    ..HistoryPlaysParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(plays.plays.len(), 3);
        assert!(
            plays
                .plays
                .iter()
                .all(|p| p.play.song_subject.as_ref() == Some(&canonical_subj))
        );

        // `history.sessions` returns both sessions with all 3 plays marked `matched: true`.
        let sess = history
            .history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(HistoryScope {
                        subject: Some(subj.clone()),
                        ..HistoryScope::default()
                    }),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(sess.sessions.len(), 2);
        assert_eq!(sess.sessions[0].matched_count, Some(2));
        assert_eq!(sess.sessions[1].matched_count, Some(1));

        // `history.session` opened on day1's play agrees identically with `history.sessions`.
        let open_s1 = history
            .history_session(
                listener,
                HistorySessionParams {
                    play_id: Some(sess.sessions[0].plays[0].play.play.play_id.into()),
                    subject: Some(subj.clone()),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(open_s1.matched_count, Some(2));
        assert!(open_s1.plays.iter().all(|p| p.matched == Some(true)));

        // `history.span` and `history.songs` count both counted plays (old + new) under canonical.
        let span = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(HistoryScope {
                        subject: Some(subj.clone()),
                        ..HistoryScope::default()
                    }),
                    by: SpanGranularity::Year,
                    top: None,
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(span.plays, 2);

        let songs = history
            .heard_songs(
                listener,
                HeardListParams {
                    scope: Some(HistoryScope {
                        subject: Some(subj.clone()),
                        ..HistoryScope::default()
                    }),
                    ..HeardListParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(songs.total, 1);
        assert_eq!(songs.songs[0].subject, canonical_subj);
        assert_eq!(songs.songs[0].heard.plays, 2);
    }

    // Heavy unbound (streamed-only) artist: 2,000 plays across 40 sessions of 50 plays.
    let base_heavy =
        ritornel_domain::history::start_of_day_ms(20250101, "UTC").unwrap() + 10 * HOUR;
    let mut heavy_records = Vec::with_capacity(2000);
    let mut seq = 100u64;
    for s in 0..40i64 {
        let s_start = base_heavy + s * 4 * DAY;
        for i in 0..50i64 {
            let song = format!("Stream Song {}", i % 10);
            heavy_records.push(scrobble(
                s_start + i * 3 * MINUTE,
                "Heavy Streamed",
                Some("Stream Album"),
                &song,
                seq,
            ));
            seq += 1;
        }
    }
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(heavy_records, base_heavy - DAY, NOW),
            full: false,
        })
        .unwrap();

    let heavy_artist = HistorySubject::artist_key("heavy streamed".into());
    let heavy_song = HistorySubject::song_keys("heavy streamed".into(), "stream song 0".into());

    let heavy_span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(heavy_artist.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Year,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Songs,
                    limit: Some(3),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(heavy_span.plays, 2000);
    assert_eq!(heavy_span.buckets[0].top.as_ref().unwrap().len(), 3);

    let heavy_sessions = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(heavy_artist.clone()),
                    ..HistoryScope::default()
                }),
                limit: Some(20),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    // 50 plays per session -> MAX_PLAYS (500) caps the response cleanly to 10 sessions.
    assert_eq!(heavy_sessions.sessions.len(), 10);
    assert!(heavy_sessions.older.is_some());
    assert!(
        heavy_sessions
            .sessions
            .iter()
            .all(|s| s.play_count == Some(50) && s.matched_count == Some(50))
    );

    let heavy_song_plays = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    subject: Some(heavy_song),
                    ..HistoryScope::default()
                }),
                limit: Some(250),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(heavy_song_plays.plays.len(), 200);
}

#[test]
fn list_filters_lifetime_facts_and_differential_plays_agreement() {
    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = rig.account;

    // Build catalog fixtures:
    // - Merged recording & artist ("Old Echo" -> "New Echo")
    // - Compilation / re-credited record (album credited to "Curator", tracks to
    //   "Solo A" / "Solo B")
    // - Duet ("Lead Voice" + "Guest Voice")
    // - Zero-play valid library artist/recording for round-trip empty check
    let mut seq = 1u64;
    let day_ms = |ymd: i64, hour: i64| -> i64 {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hour * HOUR
    };
    let mut scrobbles = Vec::new();
    let mut push = |ymd: i64, hour: i64, artist: &str, album: &str, title: &str| {
        scrobbles.push(scrobble(
            day_ms(ymd, hour) + (seq as i64) * 1_000,
            artist,
            Some(album),
            title,
            seq,
        ));
        seq += 1;
    };

    // 1. "New Act" — first played 2025-01-01 (fromDate), 2 plays -> New, not OnlyThen (<3)
    push(20250101, 10, "New Act", "New LP", "New Song");
    push(20250615, 11, "New Act", "New LP", "New Song");

    // 2. "Only Then Act" — 3 plays strictly in 2025 -> New AND OnlyThen (exact threshold = 3)
    push(20250201, 10, "Only Then Act", "Only LP", "Only Song");
    push(20250202, 10, "Only Then Act", "Only LP", "Only Song");
    push(20250203, 10, "Only Then Act", "Only LP", "Only Song");

    // 3. "Day Before Act" — 1 play on 2024-12-31, 3 plays in 2025 -> neither New,
    //    CameBack, nor OnlyThen
    push(20241231, 10, "Day Before Act", "Border LP", "Border Song");
    push(20250101, 10, "Day Before Act", "Border LP", "Border Song");
    push(20250102, 10, "Day Before Act", "Border LP", "Border Song");
    push(20250103, 10, "Day Before Act", "Border LP", "Border Song");

    // 4. "Comeback Exact" — last played 2024-03-01, next 2025-03-01 (365d) -> CameBack
    push(20240301, 10, "Comeback Exact", "Return LP", "Return Song");
    push(20250301, 10, "Comeback Exact", "Return LP", "Return Song"); // Saturday

    // 5. "Comeback 364" — last played 2024-03-02, next 2025-03-01 (364d) -> not CameBack
    push(
        20240302,
        10,
        "Comeback 364",
        "Short Gap LP",
        "Short Gap Song",
    );
    push(
        20250301,
        10,
        "Comeback 364",
        "Short Gap LP",
        "Short Gap Song",
    );

    // 6. "Weekday Spoiler" — last played 2024-06-01, played Wednesday 2025-01-08 (221 days)
    //    and Saturday 2025-08-02 (427 days after 2024-06-01). Even when filtering by weekends,
    //    the January Wednesday play broke the 365-day gap so it is NOT CameBack!
    push(20240601, 10, "Weekday Spoiler", "Spoil LP", "Spoil Song");
    push(20250108, 10, "Weekday Spoiler", "Spoil LP", "Spoil Song"); // Wednesday
    push(20250802, 10, "Weekday Spoiler", "Spoil LP", "Spoil Song"); // Saturday

    // 7. "Quiet Exact" — last played 5 calendar years before TODAY (2021-11-15) -> GoneQuiet
    let quiet_exact = 20211115; // 2021-11-15 + 5 calendar years == 2026-11-15 (TODAY)
    assert_eq!(GONE_QUIET_YEARS, 5);
    push(quiet_exact, 10, "Quiet Exact", "Quiet LP", "Quiet Song");
    push(quiet_exact, 11, "Quiet Exact", "Quiet LP", "Quiet Song");

    // 8. "Quiet 1824" — last played 1 day short of 5 calendar years (2021-11-16) -> NOT GoneQuiet
    push(
        20211116,
        10,
        "Quiet 1824",
        "Almost Quiet LP",
        "Almost Quiet Song",
    );

    // 9. "Future Spoiled" — 3 plays in 2025 + 1 future play after TODAY -> excluded
    //    from all 4 filters.
    push(20250401, 10, "Future Spoiled", "Future LP", "Future Song");
    push(20250402, 10, "Future Spoiled", "Future LP", "Future Song");
    push(20250403, 10, "Future Spoiled", "Future LP", "Future Song");
    push(20261120, 10, "Future Spoiled", "Future LP", "Future Song");

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, day_ms(20210101, 0), NOW + 10 * DAY),
            full: false,
        })
        .unwrap();

    // Request-only guards (independent of data, even with an empty subject).
    let empty_subj = HistorySubject::artist_key("nobody here".into());
    for bad in [
        HeardListParams {
            scope: Some(HistoryScope {
                subject: Some(empty_subj.clone()),
                ..HistoryScope::default()
            }),
            filter: Some(HeardFilter::New),
            ..HeardListParams::default()
        },
        HeardListParams {
            scope: Some(HistoryScope {
                to_date: Some("2025-12-31".into()),
                ..HistoryScope::default()
            }),
            filter: Some(HeardFilter::CameBack),
            ..HeardListParams::default()
        },
        HeardListParams {
            scope: Some(HistoryScope {
                from_date: Some("2025-01-01".into()),
                time_of_week: Some(TimeOfWeek {
                    weekdays: Some(vec![Weekday::Saturday, Weekday::Sunday]),
                    ..TimeOfWeek::default()
                }),
                ..HistoryScope::default()
            }),
            filter: Some(HeardFilter::CameBack),
            ..HeardListParams::default()
        },
        HeardListParams {
            scope: None,
            filter: Some(HeardFilter::OnlyThen),
            ..HeardListParams::default()
        },
    ] {
        assert!(
            matches!(
                history.heard_artists(listener, bad.clone(), TODAY),
                Err(Error::Invalid(_))
            ),
            "artists should reject invalid filter guard: {bad:?}"
        );
        assert!(
            matches!(
                history.heard_albums(listener, bad.clone(), TODAY),
                Err(Error::Invalid(_))
            ),
            "albums should reject invalid filter guard: {bad:?}"
        );
        assert!(
            matches!(
                history.heard_songs(listener, bad.clone(), TODAY),
                Err(Error::Invalid(_))
            ),
            "songs should reject invalid filter guard: {bad:?}"
        );
    }

    let y2025 = HistoryScope {
        from_date: Some("2025-01-01".into()),
        to_date: Some("2025-12-31".into()),
        ..HistoryScope::default()
    };

    // Verify exact memberships across all 3 reads (artists, albums, songs).
    let new_artists = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(y2025.clone()),
                filter: Some(HeardFilter::New),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    fn artist_names(a: &ritornel_contract::HeardArtists) -> Vec<&str> {
        a.artists.iter().map(|r| r.name.as_str()).collect()
    }
    assert_eq!(artist_names(&new_artists), vec!["Only Then Act", "New Act"]);
    assert_eq!(new_artists.total, 2);
    // Check lifetime facts on New Act.
    let new_act = new_artists
        .artists
        .iter()
        .find(|a| a.name == "New Act")
        .unwrap();
    assert_eq!(new_act.heard.lifetime_plays, Some(2));
    assert_eq!(
        new_act.heard.lifetime_first_played_date.as_deref(),
        Some("2025-01-01")
    );
    assert_eq!(
        new_act.heard.lifetime_last_played_date.as_deref(),
        Some("2025-06-15")
    );
    assert_eq!(new_act.heard.last_played_before_scope, None);

    let only_then_artists = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(y2025.clone()),
                filter: Some(HeardFilter::OnlyThen),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(artist_names(&only_then_artists), vec!["Only Then Act"]);
    assert_eq!(only_then_artists.total, 1);
    const { assert!(ONLY_THEN_MIN_PLAYS == 3) };

    let comeback_artists = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(y2025.clone()),
                filter: Some(HeardFilter::CameBack),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(artist_names(&comeback_artists), vec!["Comeback Exact"]);
    assert_eq!(
        comeback_artists.artists[0]
            .heard
            .last_played_before_scope
            .as_deref(),
        Some("2024-03-01")
    );
    assert_eq!(comeback_artists.artists[0].heard.lifetime_plays, Some(2));
    assert_eq!(CAME_BACK_GAP_YEARS, 1);

    // Weekend `timeOfWeek` + `came_back` is refused as `invalid` across all three reads.
    let comeback_weekends = HeardListParams {
        scope: Some(HistoryScope {
            time_of_week: Some(TimeOfWeek {
                weekdays: Some(vec![Weekday::Saturday, Weekday::Sunday]),
                ..TimeOfWeek::default()
            }),
            ..y2025.clone()
        }),
        filter: Some(HeardFilter::CameBack),
        ..HeardListParams::default()
    };
    assert!(matches!(
        history.heard_artists(listener, comeback_weekends.clone(), TODAY),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.heard_albums(listener, comeback_weekends.clone(), TODAY),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.heard_songs(listener, comeback_weekends, TODAY),
        Err(Error::Invalid(_))
    ));

    // GoneQuiet at All time: only Quiet Exact (exact 5 calendar years); Future Spoiled excluded.
    let quiet_artists = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: None,
                filter: Some(HeardFilter::GoneQuiet),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(artist_names(&quiet_artists), vec!["Quiet Exact"]);
    assert_eq!(quiet_artists.artists[0].heard.lifetime_plays, Some(2));

    // Future Spoiled has lifetimePlays = 4 (3 dated + 1 future undated) on unfiltered 2025 list.
    let all_2025 = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(y2025.clone()),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let future_in_2025 = all_2025
        .artists
        .iter()
        .find(|a| a.name == "Future Spoiled")
        .unwrap();
    assert_eq!(future_in_2025.heard.plays, 3);
    assert_eq!(future_in_2025.heard.lifetime_plays, Some(4));

    // Differential check against `history.plays` across all 4 filters, orders,
    // limits, and offsets for artists, albums, and songs.
    let raw_plays = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                limit: Some(500),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(raw_plays.plays.len(), 23);
    // Compute expected song filter membership directly from `history.plays`.
    let mut song_dates: std::collections::BTreeMap<String, (u64, Vec<i64>)> =
        std::collections::BTreeMap::new();
    for p in &raw_plays.plays {
        if !p.play.counts {
            continue;
        }
        let e = song_dates.entry(p.play.title.clone().unwrap()).or_default();
        e.0 += 1;
        if p.play.at_ms.is_some_and(|ms| ms <= NOW)
            && let Some(d) = p.play.local_date
        {
            e.1.push(d);
        }
    }
    let add_years_ymd = |ymd: i64, years: i64| -> i64 {
        let y = ymd / 10_000 + years;
        let m = (ymd / 100) % 100;
        let mut d = ymd % 100;
        let is_leap = (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0);
        if m == 2 && d == 29 && !is_leap {
            d = 28;
        }
        y * 10_000 + m * 100 + d
    };
    let expected_for = |filter: HeardFilter| -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        for (title, (total, dates)) in &song_dates {
            if dates.len() as u64 != *total || dates.is_empty() {
                continue;
            }
            let first = *dates.iter().min().unwrap();
            let last = *dates.iter().max().unwrap();
            let in_2025: Vec<i64> = dates
                .iter()
                .copied()
                .filter(|&d| (20250101..=20251231).contains(&d))
                .collect();
            let ok = match filter {
                HeardFilter::New => !in_2025.is_empty() && first >= 20250101,
                HeardFilter::OnlyThen => {
                    *total >= ONLY_THEN_MIN_PLAYS && in_2025.len() as u64 == *total
                }
                HeardFilter::CameBack => {
                    let before = dates.iter().copied().filter(|&d| d < 20250101).max();
                    let first_in = in_2025.iter().copied().min();
                    match (before, first_in) {
                        (Some(b), Some(f)) => add_years_ymd(b, i64::from(CAME_BACK_GAP_YEARS)) <= f,
                        _ => false,
                    }
                }
                HeardFilter::GoneQuiet => {
                    add_years_ymd(last, i64::from(GONE_QUIET_YEARS)) <= 20261115
                }
            };
            if ok {
                out.insert(title.clone());
            }
        }
        out
    };
    for filter in [
        HeardFilter::New,
        HeardFilter::CameBack,
        HeardFilter::OnlyThen,
        HeardFilter::GoneQuiet,
    ] {
        let scope = if filter == HeardFilter::GoneQuiet {
            None
        } else {
            Some(y2025.clone())
        };
        let expected = expected_for(filter);
        for order in [
            HeardOrder::Plays,
            HeardOrder::Days,
            HeardOrder::First,
            HeardOrder::Last,
        ] {
            let full = history
                .heard_songs(
                    listener,
                    HeardListParams {
                        scope: scope.clone(),
                        order: Some(order),
                        filter: Some(filter),
                        ..HeardListParams::default()
                    },
                    TODAY,
                )
                .unwrap();
            let got: std::collections::BTreeSet<String> =
                full.songs.iter().map(|s| s.title.clone()).collect();
            assert_eq!(got, expected, "filter={filter:?} order={order:?}");
            assert_eq!(full.total, expected.len() as u64);

            // Paging slices agree with full result.
            for limit in [1u32, 2] {
                for offset in [0u32, 1] {
                    let page = history
                        .heard_songs(
                            listener,
                            HeardListParams {
                                scope: scope.clone(),
                                order: Some(order),
                                filter: Some(filter),
                                limit: Some(limit),
                                offset: Some(offset),
                                ..HeardListParams::default()
                            },
                            TODAY,
                        )
                        .unwrap();
                    assert_eq!(page.total, full.total);
                    let expected_slice: Vec<_> = full
                        .songs
                        .iter()
                        .skip(offset as usize)
                        .take(limit as usize)
                        .cloned()
                        .collect();
                    assert_eq!(page.songs, expected_slice);
                }
            }
            // Albums also match expected total for this 1:1 fixture.
            let alb = history
                .heard_albums(
                    listener,
                    HeardListParams {
                        scope: scope.clone(),
                        order: Some(order),
                        filter: Some(filter),
                        ..HeardListParams::default()
                    },
                    TODAY,
                )
                .unwrap();
            assert_eq!(alb.total, expected.len() as u64, "albums filter={filter:?}");
        }
    }
}

#[test]
fn per_row_series_guards_and_differential_span_agreement() {
    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = rig.account;

    let day_ms = |ymd: i64, hour: i64| -> i64 {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hour * HOUR
    };
    let mut scrobbles = Vec::new();
    for (seq, (ymd, hour, artist, album, title)) in (1u64..).zip([
        (20230315, 9, "Series Artist A", "Album One", "Song One"),
        (20240110, 9, "Series Artist A", "Album One", "Song One"),
        (20240110, 22, "Series Artist A", "Album Two", "Song Two"),
        (20240229, 22, "Series Artist A", "Album One", "Song One"),
        (20240301, 14, "Series Artist B", "Album Three", "Song Three"),
        (20240302, 14, "Series Artist B", "Album Three", "Song Three"),
    ]) {
        scrobbles.push(scrobble(
            day_ms(ymd, hour) + (seq as i64) * 1_000,
            artist,
            Some(album),
            title,
            seq,
        ));
    }
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, day_ms(20230101, 0), NOW),
            full: false,
        })
        .unwrap();

    // Request-only guards: limit > MAX_SERIES_LIMIT rejected; day without
    // bounds or > 366 days rejected; 366 days (2024 leap year) accepted.
    assert!(matches!(
        history.heard_artists(
            listener,
            HeardListParams {
                limit: Some(MAX_SERIES_LIMIT + 1),
                series_by: Some(SpanGranularity::Year),
                ..HeardListParams::default()
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.heard_songs(
            listener,
            HeardListParams {
                series_by: Some(SpanGranularity::Day),
                ..HeardListParams::default()
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.heard_albums(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    from_date: Some("2024-01-01".into()),
                    to_date: Some("2025-01-01".into()), // 367 days
                    ..HistoryScope::default()
                }),
                series_by: Some(SpanGranularity::Day),
                ..HeardListParams::default()
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));

    // Differential check: every row's `series` matches `history.span` buckets!
    let cases = [
        (None, SpanGranularity::Year),
        (None, SpanGranularity::Month),
        (None, SpanGranularity::Hour),
        (
            Some(HistoryScope {
                from_date: Some("2024-01-01".into()),
                to_date: Some("2024-12-31".into()), // 366 days (leap year)
                ..HistoryScope::default()
            }),
            SpanGranularity::Day,
        ),
    ];
    for (scope, by) in cases {
        let artists = history
            .heard_artists(
                listener,
                HeardListParams {
                    scope: scope.clone(),
                    series_by: Some(by),
                    ..HeardListParams::default()
                },
                TODAY,
            )
            .unwrap();
        for row in &artists.artists {
            let span = history
                .history_span(
                    listener,
                    HistorySpanParams {
                        scope: Some(HistoryScope {
                            subject: row.subject.clone(),
                            from_date: scope.as_ref().and_then(|s| s.from_date.clone()),
                            to_date: scope.as_ref().and_then(|s| s.to_date.clone()),
                            time_of_week: scope.as_ref().and_then(|s| s.time_of_week.clone()),
                        }),
                        by,
                        top: None,
                        layers: None,
                    },
                    TODAY,
                )
                .unwrap();
            let expected: Vec<PeriodPlays> = span
                .buckets
                .into_iter()
                .map(|b| PeriodPlays {
                    period: b.period,
                    plays: b.plays,
                })
                .collect();
            assert_eq!(
                row.heard.series.as_ref(),
                Some(&expected),
                "artist series by={by:?}"
            );
        }

        let albums = history
            .heard_albums(
                listener,
                HeardListParams {
                    scope: scope.clone(),
                    series_by: Some(by),
                    ..HeardListParams::default()
                },
                TODAY,
            )
            .unwrap();
        for row in &albums.albums {
            let span = history
                .history_span(
                    listener,
                    HistorySpanParams {
                        scope: Some(HistoryScope {
                            subject: row.subject.clone(),
                            from_date: scope.as_ref().and_then(|s| s.from_date.clone()),
                            to_date: scope.as_ref().and_then(|s| s.to_date.clone()),
                            time_of_week: scope.as_ref().and_then(|s| s.time_of_week.clone()),
                        }),
                        by,
                        top: None,
                        layers: None,
                    },
                    TODAY,
                )
                .unwrap();
            let expected: Vec<PeriodPlays> = span
                .buckets
                .into_iter()
                .map(|b| PeriodPlays {
                    period: b.period,
                    plays: b.plays,
                })
                .collect();
            assert_eq!(
                row.heard.series.as_ref(),
                Some(&expected),
                "album series by={by:?}"
            );
        }

        let songs = history
            .heard_songs(
                listener,
                HeardListParams {
                    scope: scope.clone(),
                    series_by: Some(by),
                    ..HeardListParams::default()
                },
                TODAY,
            )
            .unwrap();
        for row in &songs.songs {
            let span = history
                .history_span(
                    listener,
                    HistorySpanParams {
                        scope: Some(HistoryScope {
                            subject: Some(row.subject.clone()),
                            from_date: scope.as_ref().and_then(|s| s.from_date.clone()),
                            to_date: scope.as_ref().and_then(|s| s.to_date.clone()),
                            time_of_week: scope.as_ref().and_then(|s| s.time_of_week.clone()),
                        }),
                        by,
                        top: None,
                        layers: None,
                    },
                    TODAY,
                )
                .unwrap();
            let expected: Vec<PeriodPlays> = span
                .buckets
                .into_iter()
                .map(|b| PeriodPlays {
                    period: b.period,
                    plays: b.plays,
                })
                .collect();
            assert_eq!(
                row.heard.series.as_ref(),
                Some(&expected),
                "song series by={by:?}"
            );
        }
    }

    // Without `seriesBy`, `series` is omitted (`None`).
    let plain = history
        .heard_songs(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert!(plain.songs.iter().all(|s| s.heard.series.is_none()));
}

#[test]
fn history_neighbors_directions_self_exclusion_and_differential_plays() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(5);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();

    // Pick 4 distinct library recordings:
    // - anchor (canonical), old_anchor (merged -> anchor), partner, idle (zero plays).
    struct LibSong {
        id: i64,
        rid: RecordingId,
        artist: String,
        album: String,
        title: String,
    }
    let lib_songs: Vec<LibSong> = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT r.id, r.public_uuid, ac.display_text, rel.display_title, ta.display_title
                 FROM track ta
                 JOIN release rel ON rel.id = ta.release_id
                 JOIN recording r ON r.id = ta.recording_id
                 JOIN artist_credit ac ON ac.id = r.display_artist_credit_id
                 GROUP BY r.id
                 ORDER BY r.id
                 LIMIT 4",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(LibSong {
                        id: r.get(0)?,
                        rid: Id::from_bytes(r.get(1)?).into(),
                        artist: r.get(2)?,
                        album: r.get(3)?,
                        title: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap();
    let anchor = &lib_songs[0];
    let old_anchor = &lib_songs[1];
    let partner = &lib_songs[2];
    let idle = &lib_songs[3];
    let anchor_id = anchor.id;
    let old_rid = old_anchor.id;
    let anchor_rid = anchor.rid;
    let partner_rid = partner.rid;
    let idle_rid = idle.rid;

    let day_ms = |ymd: i64, hour: i64, min: i64| -> i64 {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hour * HOUR + min * MINUTE
    };
    let mut scrobbles = Vec::new();
    let mut seq = 1u64;
    let mut add = |ts: i64, artist: &str, album: &str, title: &str| {
        scrobbles.push(scrobble(ts, artist, Some(album), title, seq));
        seq += 1;
    };

    // Session 1 (2025-05-01):
    //   Unbound Prev -> anchor -> old_anchor (self after merge!) -> partner -> Unbound Next
    add(
        day_ms(20250501, 10, 0),
        "Stream Indie",
        "Stream EP",
        "Unbound Prev",
    );
    add(
        day_ms(20250501, 10, 4),
        &anchor.artist,
        &anchor.album,
        &anchor.title,
    );
    add(
        day_ms(20250501, 10, 8),
        &old_anchor.artist,
        &old_anchor.album,
        &old_anchor.title,
    );
    add(
        day_ms(20250501, 10, 12),
        &partner.artist,
        &partner.album,
        &partner.title,
    );
    add(
        day_ms(20250501, 10, 16),
        "Stream Indie",
        "Stream EP",
        "Unbound Next",
    );

    // Session 2 (2025-05-01, >30 min later -> new session):
    //   anchor -> Unbound Next (different case spelling) -> (45 min gap -> new session) -> Too Far
    add(
        day_ms(20250501, 12, 0),
        &anchor.artist,
        &anchor.album,
        &anchor.title,
    );
    add(
        day_ms(20250501, 12, 4),
        "Stream Indie",
        "Stream EP",
        "unbound next",
    );
    add(day_ms(20250501, 12, 50), "Far Artist", "Far LP", "Too Far");

    // Session 3 (crossing midnight 2025-05-02 23:58 -> 2025-05-03 00:02):
    //   anchor -> partner
    add(
        day_ms(20250502, 23, 58),
        &anchor.artist,
        &anchor.album,
        &anchor.title,
    );
    add(
        day_ms(20250503, 0, 2),
        &partner.artist,
        &partner.album,
        &partner.title,
    );

    // Session 4 (2025-05-04): anchor followed by an excluded play -> NOT counted as neighbor!
    add(
        day_ms(20250504, 10, 0),
        &anchor.artist,
        &anchor.album,
        &anchor.title,
    );
    add(
        day_ms(20250504, 10, 4),
        "Excluded Act",
        "Ex LP",
        "Excluded Cut",
    );

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, day_ms(20250101, 0, 0), NOW),
            full: false,
        })
        .unwrap();

    // Merge old_anchor -> anchor and mark Excluded Cut excluded.
    library
        .write(
            WriteRequest {
                method: "test.neighbors_setup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let rev = write.rev();
                let c = write.connection();
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (old_rid, anchor_id, rev),
                )?;
                c.execute(
                    "UPDATE play_event SET excluded = 1
                     WHERE id IN (
                       SELECT pe.id FROM play_event pe
                       JOIN play_event_artist pa ON pa.play_event_id = pe.id
                       JOIN heard_artist ha ON ha.id = pa.heard_artist_id
                       WHERE ha.name = 'Excluded Act'
                     )",
                    [],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET counted = 0
                     WHERE play_event_id IN (SELECT id FROM play_event WHERE excluded = 1)",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Validation & error rules.
    assert!(matches!(
        history.history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope::default(),
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(HistorySubject::artist_key("anchor artist".into())),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(HistorySubject::song_recording(
                        Id::from_bytes([9; 16]).into()
                    )),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            TODAY,
        ),
        Err(Error::NotFound(_))
    ));
    let empty = history
        .history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(HistorySubject::song_recording(idle_rid)),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(empty.total, 0);
    assert!(empty.songs.is_empty());

    // Next after Anchor Cut (includes merged Old Anchor Cut, excludes self-transition
    // Anchor Cut -> Old Anchor Cut, excludes Excluded Cut, includes midnight crossing!):
    //   Duet Song: 2 (Session 1 after Old Anchor Cut + Session 3 crossing midnight)
    //   Unbound Next: 1 (Session 2)
    let anchor_subj = HistorySubject::song_recording(anchor_rid);
    let next = history
        .history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(anchor_subj.clone()),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            TODAY,
        )
        .unwrap();
    let next_summary: Vec<(&str, u64, u64, Option<u64>)> = next
        .songs
        .iter()
        .map(|s| (s.title.as_str(), s.transitions, s.days, s.lifetime_plays))
        .collect();
    assert_eq!(
        next_summary,
        vec![
            (partner.title.as_str(), 2, 2, Some(2)),
            ("unbound next", 1, 1, Some(2)),
        ]
    );
    assert_eq!(
        next.songs[0].subject,
        HistorySubject::song_recording(partner_rid)
    );

    // Date-bounded midnight crossing: scope 2025-05-02..=2025-05-02 keeps the
    // 23:58 -> 00:02 neighbor and attributes its date to the anchor (2025-05-02).
    let midnight = history
        .history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(anchor_subj.clone()),
                    from_date: Some("2025-05-02".into()),
                    to_date: Some("2025-05-02".into()),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(midnight.songs.len(), 1);
    assert_eq!(midnight.songs[0].title, partner.title);
    assert_eq!(
        midnight.songs[0].first_transition_date.as_deref(),
        Some("2025-05-02")
    );
    assert_eq!(
        midnight.songs[0].last_transition_date.as_deref(),
        Some("2025-05-02")
    );

    // Previous before anchor: only Unbound Prev (Session 1; old_anchor's
    // previous is anchor which is excluded as self!).
    let prev = history
        .history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(anchor_subj.clone()),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Previous,
                order: None,
                limit: None,
                offset: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(prev.songs.len(), 1);
    assert_eq!(prev.songs[0].title, "Unbound Prev");
    assert_eq!(prev.songs[0].transitions, 1);

    // Unbound target song: Previous before "Unbound Next" -> anchor (1) & partner (1).
    let unbound_next_subj = HistorySubject::song_keys("stream indie".into(), "unbound next".into());
    let prev_unbound = history
        .history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(unbound_next_subj.clone()),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Previous,
                order: None,
                limit: None,
                offset: None,
            },
            TODAY,
        )
        .unwrap();
    let prev_u_subjects: std::collections::HashSet<HistorySubject> = prev_unbound
        .songs
        .iter()
        .map(|s| s.subject.clone())
        .collect();
    assert_eq!(prev_unbound.songs.len(), 2);
    assert!(prev_u_subjects.contains(&anchor_subj));
    assert!(prev_u_subjects.contains(&HistorySubject::song_recording(partner_rid)));

    // Verbatim round-trip: every emitted subject & artistSubject is accepted by
    // history.span, history.plays, and history.neighbors (for song subjects).
    for row in next
        .songs
        .iter()
        .chain(&prev.songs)
        .chain(&prev_unbound.songs)
    {
        let span = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(HistoryScope {
                        subject: Some(row.subject.clone()),
                        ..HistoryScope::default()
                    }),
                    by: SpanGranularity::Year,
                    top: None,
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        assert!(span.plays >= row.transitions);
        if let Some(artist) = &row.artist_subject {
            let aspan = history
                .history_span(
                    listener,
                    HistorySpanParams {
                        scope: Some(HistoryScope {
                            subject: Some(artist.clone()),
                            ..HistoryScope::default()
                        }),
                        by: SpanGranularity::Year,
                        top: None,
                        layers: None,
                    },
                    TODAY,
                )
                .unwrap();
            assert!(aspan.plays >= row.transitions);
        }
        let _ = history
            .history_neighbors(
                listener,
                HistoryNeighborsParams {
                    scope: HistoryScope {
                        subject: Some(row.subject.clone()),
                        ..HistoryScope::default()
                    },
                    direction: NeighborDirection::Next,
                    order: None,
                    limit: None,
                    offset: None,
                },
                TODAY,
            )
            .unwrap();
    }

    // Differential check against `history.plays` session sequence:
    let timeline = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                limit: Some(500),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    let mut expected_next_counts: std::collections::HashMap<HistorySubject, u64> =
        std::collections::HashMap::new();
    for pair in timeline.plays.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if !a.play.counts || a.play.excluded || b.session_start || !b.play.counts || b.play.excluded
        {
            continue;
        }
        let Some(a_song) = &a.play.song_subject else {
            continue;
        };
        let Some(b_song) = &b.play.song_subject else {
            continue;
        };
        if a_song == &anchor_subj && b_song != &anchor_subj {
            *expected_next_counts.entry(b_song.clone()).or_default() += 1;
        }
    }
    let got_next_counts: std::collections::HashMap<HistorySubject, u64> = next
        .songs
        .iter()
        .map(|s| (s.subject.clone(), s.transitions))
        .collect();
    assert_eq!(got_next_counts, expected_next_counts);
}

#[test]
fn filters_and_series_agree_across_merges_compilations_duets_and_empty_subjects() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(8);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();

    // Pick 3 library artists (a_keep, a_old merged into a_keep, a_comp_owner with
    // zero track plays on its re-credited compilation) and 2 library recordings
    // (r_keep, r_old merged into r_keep) plus 1 zero-play idle artist.
    let artists: Vec<(i64, ritornel_contract::ArtistId, String)> = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT a.id, a.public_uuid, a.display_name FROM artist a ORDER BY a.id LIMIT 4",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get(0)?, Id::from_bytes(r.get(1)?).into(), r.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap();
    let (a_keep_id, a_keep_uuid, ref a_keep_name) = artists[0];
    let (a_old_id, _, ref a_old_name) = artists[1];
    let (a_comp_id, a_comp_uuid, _) = artists[2];
    let (_, a_idle_uuid, _) = artists[3];

    let recs: Vec<(i64, RecordingId, i64, String, String, String)> = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT r.id, r.public_uuid, rel.release_group_id, ac.display_text,
                        rel.display_title, ta.display_title
                 FROM track ta
                 JOIN release rel ON rel.id = ta.release_id
                 JOIN recording r ON r.id = ta.recording_id
                 JOIN artist_credit ac ON ac.id = r.display_artist_credit_id
                 WHERE NOT EXISTS (
                   SELECT 1 FROM artist_credit_name acn
                   WHERE acn.artist_credit_id = r.display_artist_credit_id
                     AND acn.artist_id IN (?1, ?2, ?3)
                 )
                 GROUP BY rel.release_group_id
                 ORDER BY rel.release_group_id
                 LIMIT 3",
            )?;
            let rows = stmt
                .query_map((a_keep_id, a_old_id, a_comp_id), |r| {
                    Ok((
                        r.get(0)?,
                        Id::from_bytes(r.get(1)?).into(),
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap();
    let (r_keep_id, r_keep_uuid, _, ref keep_art, ref keep_alb, ref keep_title) = recs[0];
    let (r_old_id, _, _, ref r_old_artist, ref r_old_album, ref r_old_title) = recs[1];
    let (_, _, rg_comp_id, ref r_comp_artist, ref r_comp_album, ref r_comp_title) = recs[2];

    let day_ms = |ymd: i64, hour: i64| -> i64 {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hour * HOUR
    };
    let mut scrobbles = Vec::new();
    let mut seq = 1u64;
    let mut add = |ymd: i64, hour: i64, artist: &str, album: &str, title: &str| {
        scrobbles.push(scrobble(
            day_ms(ymd, hour) + (seq as i64) * 1_000,
            artist,
            Some(album),
            title,
            seq,
        ));
        seq += 1;
    };

    // Merged artist: a_old played in 2023, a_keep played in 2025 -> CameBack (>= 365d), NOT New!
    add(20230201, 10, a_old_name, "Old Era", "Old Cut");
    add(20250401, 10, a_keep_name, "New Era", "New Cut");
    // Merged recording: r_old played in 2023, r_keep played in 2025 -> CameBack, NOT New!
    add(20230301, 10, r_old_artist, r_old_album, r_old_title);
    add(20250501, 10, keep_art, keep_alb, keep_title);
    // Compilation/re-credited record played 3 times strictly in 2025 -> New & OnlyThen.
    add(20250601, 10, r_comp_artist, r_comp_album, r_comp_title);
    add(20250602, 10, r_comp_artist, r_comp_album, r_comp_title);
    add(20250603, 10, r_comp_artist, r_comp_album, r_comp_title);
    // Streamed-only duet (two credited heard_artist rows linked onto one play below).
    add(20250701, 10, "Duet Lead", "Split EP", "Duet Track");
    add(20250702, 10, "Duet Lead", "Split EP", "Duet Track");
    add(20250703, 10, "Duet Lead", "Split EP", "Duet Track");
    add(20250704, 10, "Duet Guest", "Guest LP", "Guest Solo");

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, day_ms(20230101, 0), NOW),
            full: false,
        })
        .unwrap();

    // Apply merges, re-credit compilation release to `a_comp_id`, and attach
    // "Duet Guest" as a second credited artist on the 3 "Duet Track" plays.
    library
        .write(
            WriteRequest {
                method: "test.merges_recredit_and_duet",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let rev = write.rev();
                let c = write.connection();
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'artist', ?2, ?3)",
                    (a_old_id, a_keep_id, rev),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (r_old_id, r_keep_id, rev),
                )?;
                // Re-credit compilation release to a_comp_id (who has no track plays on it).
                let comp_ac: i64 = c.query_row(
                    "SELECT r.display_artist_credit_id FROM release r
                     JOIN artist_credit_name acn
                       ON acn.artist_credit_id = r.display_artist_credit_id
                     WHERE acn.artist_id = ?1 LIMIT 1",
                    [a_comp_id],
                    |r| r.get(0),
                )?;
                c.execute(
                    "UPDATE release SET display_artist_credit_id = ?1 WHERE release_group_id = ?2",
                    (comp_ac, rg_comp_id),
                )?;
                // Attach "Duet Guest" onto every play of "Duet Lead".
                let guest_ha: i64 = c.query_row(
                    "SELECT id FROM heard_artist WHERE name = 'Duet Guest'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO play_event_artist (
                       play_event_id, heard_artist_id, listener_id, counted,
                       local_date_ymd, event_at_ms, rev
                     )
                     SELECT pa.play_event_id, ?1, pa.listener_id, pa.counted,
                            pa.local_date_ymd, pa.event_at_ms, ?2
                     FROM play_event_artist pa
                     JOIN heard_artist ha ON ha.id = pa.heard_artist_id
                     WHERE ha.name = 'Duet Lead'",
                    (guest_ha, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let y2025 = HistoryScope {
        from_date: Some("2025-01-01".into()),
        to_date: Some("2025-12-31".into()),
        ..HistoryScope::default()
    };

    // 1. Merged artist: a_keep is CameBack (2023 via a_old -> 2025 via a_keep), NOT New.
    let cb_artists = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(y2025.clone()),
                filter: Some(HeardFilter::CameBack),
                series_by: Some(SpanGranularity::Year),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let keep_artist_row = cb_artists
        .artists
        .iter()
        .find(|a| a.artist_id == Some(a_keep_uuid))
        .expect("merged artist must match CameBack across predecessor play");
    assert_eq!(
        keep_artist_row.heard.last_played_before_scope.as_deref(),
        Some("2023-02-01")
    );
    assert_eq!(
        keep_artist_row.heard.series.as_deref(),
        Some(
            &[PeriodPlays {
                period: "2025".into(),
                plays: keep_artist_row.heard.plays,
            }][..]
        )
    );

    // 2. Merged recording: r_keep is CameBack (2023 via r_old -> 2025 via r_keep), NOT New.
    let cb_songs = history
        .heard_songs(
            listener,
            HeardListParams {
                scope: Some(y2025.clone()),
                filter: Some(HeardFilter::CameBack),
                series_by: Some(SpanGranularity::Month),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let keep_song_row = cb_songs
        .songs
        .iter()
        .find(|s| s.subject == HistorySubject::song_recording(r_keep_uuid))
        .expect("merged recording must match CameBack across predecessor play");
    assert_eq!(
        keep_song_row.heard.last_played_before_scope.as_deref(),
        Some("2023-03-01")
    );
    assert_eq!(
        keep_song_row.heard.series.as_deref(),
        Some(
            &[PeriodPlays {
                period: "2025-05".into(),
                plays: 1,
            }][..]
        )
    );
    let new_songs = history
        .heard_songs(
            listener,
            HeardListParams {
                scope: Some(y2025.clone()),
                filter: Some(HeardFilter::New),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(
        !new_songs
            .songs
            .iter()
            .any(|s| s.subject == HistorySubject::song_recording(r_keep_uuid)),
        "merged recording with 2023 predecessor play must not be New in 2025"
    );

    // 3. Compilation/re-credited album: present in OnlyThen with `artistSubject: None`
    //    because `a_comp_id` has no counted plays on it; `subject` round-trips cleanly.
    let only_albums = history
        .heard_albums(
            listener,
            HeardListParams {
                scope: Some(y2025.clone()),
                filter: Some(HeardFilter::OnlyThen),
                series_by: Some(SpanGranularity::Month),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let comp_row = only_albums
        .albums
        .iter()
        .find(|a| a.name == *r_comp_album)
        .expect("re-credited compilation played 3x in 2025 must match OnlyThen");
    assert_eq!(
        comp_row.artist_subject, None,
        "compilation album must omit artistSubject when album artist has no plays on it"
    );
    assert_eq!(comp_row.heard.lifetime_plays, Some(3));
    assert_eq!(
        comp_row.heard.series.as_deref(),
        Some(
            &[PeriodPlays {
                period: "2025-06".into(),
                plays: 3,
            }][..]
        )
    );

    // 4. Duet scoped to Duet Lead: `history.artists` returns both Duet Lead and
    //    co-credited Duet Guest, with Duet Guest's `lifetimePlays` = 4 (3 duet + 1 solo)!
    let duet_scoped = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("duet lead".into())),
                    ..y2025.clone()
                }),
                filter: Some(HeardFilter::OnlyThen),
                series_by: Some(SpanGranularity::Month),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let guest_row = duet_scoped
        .artists
        .iter()
        .find(|a| a.name == "Duet Guest")
        .expect("co-credited duet artist must appear under lead artist scope");
    assert_eq!(guest_row.heard.plays, 3);
    assert_eq!(guest_row.heard.lifetime_plays, Some(4));

    // 5. Valid zero-play subjects (idle library artist & album-artist-only a_comp_uuid)
    //    answer empty (never NotFound) with filter and seriesBy.
    for empty_subj in [
        HistorySubject::artist_id(a_idle_uuid),
        HistorySubject::artist_id(a_comp_uuid),
        HistorySubject::artist_key("never heard".into()),
    ] {
        let res = history
            .heard_artists(
                listener,
                HeardListParams {
                    scope: Some(HistoryScope {
                        subject: Some(empty_subj),
                        ..y2025.clone()
                    }),
                    filter: Some(HeardFilter::New),
                    series_by: Some(SpanGranularity::Year),
                    ..HeardListParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(res.total, 0);
        assert!(res.artists.is_empty());
    }
}

#[test]
fn empty_landing_spanning_session_emits_one_cursor() {
    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = rig.account;

    // Build one 28-hour continuous session from 2025-09-09 22:00 (Tuesday) through
    // 2025-09-10 (Wednesday) to 2025-09-11 02:00 (Thursday), playing every 20 minutes.
    // The subject "Spanning Act" plays ONLY at 2025-09-09 22:00 and 2025-09-11 02:00.
    // A second distinct session of "Spanning Act" plays on 2025-09-12 10:00 (Friday).
    let start_ms = ritornel_domain::history::start_of_day_ms(20250909, "UTC").unwrap() + 22 * HOUR;
    let mut scrobbles = Vec::new();
    let mut seq = 1u64;
    let total_steps = 28 * 3; // 84 steps * 20 min = 28 hours -> 0..=84 (85 plays)
    for step in 0..=total_steps {
        let ts = start_ms + step * 20 * MINUTE;
        let artist = if step == 0 || step == total_steps {
            "Spanning Act"
        } else {
            "Filler Act"
        };
        scrobbles.push(scrobble(ts, artist, Some("Long LP"), "Track", seq));
        seq += 1;
    }
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, start_ms - DAY, NOW),
            full: false,
        })
        .unwrap();

    let to_cur = |c: ritornel_history::PlayCursor| PlayCursor {
        played_at_ms: c.at_ms,
        play_id: c.play_id.into(),
    };
    let subj = HistorySubject::artist_key("spanning act".into());

    // 1. Isolated 28-hour session, subject path: land on empty middle day 2025-09-10.
    //    Only `older` opens the session; `newer` is None (never returns the session twice).
    let empty_subj = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-09-10".into()),
                    to_date: Some("2025-09-10".into()),
                    subject: Some(subj.clone()),
                    time_of_week: None,
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(empty_subj.sessions.is_empty());
    assert!(empty_subj.older.is_some());
    assert!(empty_subj.newer.is_none());
    let via_older = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(subj.clone()),
                    ..HistoryScope::default()
                }),
                before: empty_subj.older.map(to_cur),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(via_older.sessions.len(), 1);
    assert_eq!(via_older.sessions[0].play_count, Some(85));
    assert_eq!(via_older.sessions[0].matched_count, Some(2));
    assert!(via_older.older.is_none() && via_older.newer.is_none());

    // 2. Isolated 28-hour session, all-music path with `timeOfWeek` excluding Wednesday
    //    (only Tuesday & Thursday match -> 2025-09-10 is empty while both sides match
    //    the SAME 28-hour session). Only `older` is emitted; `newer` is None!
    let tue_thu = TimeOfWeek {
        weekdays: Some(vec![Weekday::Tuesday, Weekday::Thursday]),
        from_hour: None,
        to_hour: None,
    };
    let empty_all = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-09-10".into()),
                    to_date: Some("2025-09-10".into()),
                    time_of_week: Some(tue_thu.clone()),
                    subject: None,
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(empty_all.sessions.is_empty());
    assert!(empty_all.older.is_some());
    assert!(empty_all.newer.is_none());
    let all_older = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    time_of_week: Some(tue_thu.clone()),
                    ..HistoryScope::default()
                }),
                before: empty_all.older.map(to_cur),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(all_older.sessions.len(), 1);
    assert_eq!(all_older.sessions[0].play_count, Some(85));
    assert!(all_older.older.is_none() && all_older.newer.is_none());

    // 3. Now add a distinct session on Thursday 2025-09-11 10:00 (> 8h later).
    //    Landing on 2025-09-10 emits `older` -> 28h session AND `newer` -> the
    //    later distinct session, so each session appears exactly once!
    let later_ms = ritornel_domain::history::start_of_day_ms(20250911, "UTC").unwrap() + 10 * HOUR;
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![scrobble(
                    later_ms,
                    "Spanning Act",
                    Some("Second LP"),
                    "Later Cut",
                    seq,
                )],
                later_ms - HOUR,
                NOW,
            ),
            full: false,
        })
        .unwrap();

    for scope_opt in [
        HistoryScope {
            from_date: Some("2025-09-10".into()),
            to_date: Some("2025-09-10".into()),
            subject: Some(subj.clone()),
            time_of_week: None,
        },
        HistoryScope {
            from_date: Some("2025-09-10".into()),
            to_date: Some("2025-09-10".into()),
            subject: None,
            time_of_week: Some(tue_thu.clone()),
        },
    ] {
        let land = history
            .history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(scope_opt.clone()),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert!(land.sessions.is_empty());
        assert!(land.older.is_some());
        assert!(land.newer.is_some());
        let page_scope = HistoryScope {
            from_date: None,
            to_date: None,
            time_of_week: scope_opt.time_of_week.clone(),
            subject: scope_opt.subject.clone(),
        };
        let o = history
            .history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(page_scope.clone()),
                    before: land.older.map(to_cur),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            )
            .unwrap();
        let n = history
            .history_sessions(
                listener,
                HistorySessionsParams {
                    scope: Some(page_scope),
                    after: land.newer.map(to_cur),
                    ..HistorySessionsParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(o.sessions.len(), 1);
        assert_eq!(n.sessions.len(), 1);
        assert_eq!(o.sessions[0].play_count, Some(85));
        assert_eq!(n.sessions[0].play_count, Some(1));
        assert_ne!(
            o.sessions[0].session_start_play_id,
            n.sessions[0].session_start_play_id
        );
    }
}

#[test]
fn session_5000_play_paging_true_ends_and_no_dead_cursors() {
    use std::sync::Arc;

    let clock = Arc::new(crate::testing::FixedClock::at(NOW));
    let entropy = Arc::new(crate::OsEntropy);
    let servers = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = crate::LibraryStore::create_in_memory(
        &server,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&library, listener, "UTC");

    // Seed ONE isolated 5,000-play session starting 2026-10-01 00:00 UTC (2 min apart =
    // ~6.94 days, ending on 2026-10-07). Mark subject "FiveMark" at indices 5, 1000, 4995.
    let base = ritornel_domain::history::start_of_day_ms(20261001, "UTC").unwrap();
    library
        .write(
            WriteRequest {
                method: "test.seed_5k_isolated",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                let c = w.connection();
                let rev = w.rev();
                let lid: i64 = c.query_row(
                    "SELECT id FROM listener WHERE public_uuid = ?1",
                    [listener.as_bytes()],
                    |r| r.get(0),
                )?;
                c.execute(
                    "WITH RECURSIVE seq(n) AS (
                       SELECT 0 UNION ALL SELECT n + 1 FROM seq WHERE n < 4999
                     )
                     INSERT INTO play_event
                       (public_uuid, listener_id, event_at_ms, local_date_ymd, local_hour,
                        local_dow, time_anchor, clock_basis, zone_basis, calendar_basis,
                        evidence_class, outcome, counts, count_basis, play_rule_version,
                        grouper_version, excluded, is_ours, rev)
                     SELECT randomblob(16), ?1, ?2 + n * 120000,
                            20261001 + ((n * 2) / 1440), ((n * 2) / 60) % 24,
                            (4 + ((n * 2) / 1440)) % 7,
                            'start', 'source_utc', 'assumed', 'zone', 'observed',
                            'listened', 1, 'source_verdict', 2, 7, 0, 0, ?3
                     FROM seq",
                    (lid, base, rev),
                )?;
                c.execute(
                    "INSERT INTO heard_artist (name_key, name, rev)
                     VALUES ('fivemark', 'FiveMark', ?1)",
                    [rev],
                )?;
                let ha = c.last_insert_rowid();
                for idx in [5i64, 1000, 4995] {
                    c.execute(
                        "INSERT INTO play_event_artist
                           (heard_artist_id, play_event_id, listener_id, counted,
                            local_date_ymd, event_at_ms, rev)
                         SELECT ?1, pe.id, ?2, 1, pe.local_date_ymd, pe.event_at_ms, ?3
                         FROM play_event pe
                         WHERE pe.listener_id = ?2 AND pe.event_at_ms = ?4",
                        (ha, lid, rev, base + idx * 120_000),
                    )?;
                }
                Ok(String::new())
            },
        )
        .unwrap();

    let ids: Vec<Id> = library
        .read(|c| {
            let mut s = c.prepare(
                "SELECT public_uuid FROM play_event
                 ORDER BY event_at_ms ASC, public_uuid ASC",
            )?;
            Ok(s.query_map([], |r| Ok(Id::from_bytes(r.get(0)?)))?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap();
    assert_eq!(ids.len(), 5000);
    let subj = HistorySubject::artist_key("fivemark".into());

    // Open at index 1,000 (within 4,096 of start -> starts at 0) and page
    // to both ends with anchors ONLY (`play_id: None`) at limits 7 and 500!
    let expected_end_ms = base + 4999 * 120_000;
    for lim in [500u32, 7] {
        let first = history
            .history_session(
                listener,
                HistorySessionParams {
                    play_id: Some(ids[1000].into()),
                    subject: Some(subj.clone()),
                    limit: Some(lim),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        // Index 1,000 is within 4,096 of BOTH ends (1,000 back, 3,999 forward), so
        // `first` starts at play 0 with both `startedAtMs` and `endedAtMs` known.
        assert_eq!(first.started_at_ms, Some(base));
        assert_eq!(first.ended_at_ms, Some(expected_end_ms));
        assert_eq!(first.play_count, Some(5000));
        assert_eq!(first.matched_count, Some(3));
        assert!(first.older_play_id.is_none());
        assert!(first.newer_play_id.is_some());

        let mut all_ids = Vec::with_capacity(5000);
        let mut matched_idx = Vec::new();
        for row in &first.plays {
            if row.matched == Some(true) {
                matched_idx.push(all_ids.len());
            }
            all_ids.push(row.play.play.play_id);
        }
        let mut after: Option<PlayId> = first.newer_play_id.map(Into::into);
        let mut last_ended: Option<i64> = None;
        while let Some(id) = after {
            let p = history
                .history_session(
                    listener,
                    HistorySessionParams {
                        subject: Some(subj.clone()),
                        after_play_id: Some(id),
                        limit: Some(lim),
                        ..HistorySessionParams::default()
                    },
                    TODAY,
                )
                .unwrap();
            assert_eq!(p.play_count, None);
            assert_eq!(p.matched_count, None);
            for row in &p.plays {
                if row.matched == Some(true) {
                    matched_idx.push(all_ids.len());
                }
                all_ids.push(row.play.play.play_id);
            }
            if p.newer_play_id.is_none() {
                last_ended = p.ended_at_ms;
            }
            after = p.newer_play_id.map(Into::into);
        }
        assert_eq!(all_ids, ids, "limit={lim}");
        assert_eq!(matched_idx, vec![5, 1000, 4995], "limit={lim}");
        // The anchor page reaching true end carries `endedAtMs`.
        assert_eq!(last_ended, Some(expected_end_ms), "limit={lim}");
    }

    // Forward from play 500 (4,499 plays from end > 4,096): `first.ended_at_ms`
    // is None, and the final anchor page reaching play 4,999 supplies `endedAtMs`.
    let from_500 = history
        .history_session(
            listener,
            HistorySessionParams {
                play_id: Some(ids[500].into()),
                subject: Some(subj.clone()),
                limit: Some(500),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(from_500.started_at_ms, Some(base));
    assert_eq!(from_500.ended_at_ms, None);
    let mut after_500: Option<PlayId> = from_500.newer_play_id.map(Into::into);
    let mut end_from_500 = None;
    while let Some(id) = after_500 {
        let p = history
            .history_session(
                listener,
                HistorySessionParams {
                    subject: Some(subj.clone()),
                    after_play_id: Some(id),
                    limit: Some(500),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        if p.newer_play_id.is_none() {
            end_from_500 = p.ended_at_ms;
        }
        after_500 = p.newer_play_id.map(Into::into);
    }
    assert_eq!(end_from_500, Some(expected_end_ms));

    // Backward: open at index 4,500 (> 4,096 from start) and page backward to true start.
    let mid_open = history
        .history_session(
            listener,
            HistorySessionParams {
                play_id: Some(ids[4500].into()),
                subject: Some(subj.clone()),
                limit: Some(500),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(mid_open.started_at_ms, None);
    assert_eq!(mid_open.ended_at_ms, Some(expected_end_ms));
    let mut before: Option<PlayId> = mid_open.older_play_id.map(Into::into);
    let mut reached_start_ms: Option<i64> = None;
    while let Some(id) = before {
        let p = history
            .history_session(
                listener,
                HistorySessionParams {
                    subject: Some(subj.clone()),
                    before_play_id: Some(id),
                    limit: Some(500),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        if p.older_play_id.is_none() {
            reached_start_ms = p.started_at_ms;
        }
        before = p.older_play_id.map(Into::into);
    }
    assert_eq!(reached_start_ms, Some(base));

    // All-music landing on first day (2026-10-01) gives `omittedAfter: None`
    // and emits NO dead `newer` cursor!
    let day1 = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-10-01".into()),
                    to_date: Some("2026-10-01".into()),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(day1.sessions.len(), 1);
    assert_eq!(day1.sessions[0].omitted_before, Some(0));
    assert_eq!(day1.sessions[0].omitted_after, None);
    assert!(day1.older.is_none());
    assert!(day1.newer.is_none(), "must not emit dead newer cursor");

    // Newest end (all-music) and subject path (both ends): NO dead cursors!
    let newest_all = history
        .history_sessions(listener, HistorySessionsParams::default(), TODAY)
        .unwrap();
    assert_eq!(newest_all.sessions.len(), 1);
    assert_eq!(newest_all.sessions[0].omitted_before, None);
    assert_eq!(newest_all.sessions[0].omitted_after, Some(3897));
    assert!(
        newest_all.older.is_none(),
        "must not emit dead older cursor"
    );
    assert!(
        newest_all.newer.is_none(),
        "must not emit dead newer cursor"
    );

    let subj_newest = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(subj.clone()),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(subj_newest.sessions.len(), 1);
    assert!(
        subj_newest.older.is_none(),
        "subject older must not be dead"
    );
    assert!(
        subj_newest.newer.is_none(),
        "subject newer must not be dead"
    );

    let subj_oldest = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-10-01".into()),
                    subject: Some(subj),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(subj_oldest.sessions.len(), 1);
    assert!(subj_oldest.older.is_none());
    assert!(
        subj_oldest.newer.is_none(),
        "subject newer must not be dead"
    );
}

#[test]
fn artist_key_prefers_unlinked_heard_row_over_namesake_library_artist() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(3);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();

    // Pick a library artist + one of their tracks.
    let (_, lib_artist_uuid, lib_artist_name, lib_album, lib_title): (
        i64,
        ritornel_contract::ArtistId,
        String,
        String,
        String,
    ) = library
        .read(|c| {
            Ok(c.query_row(
                "SELECT a.id, a.public_uuid, a.display_name, rel.display_title, ta.display_title
                 FROM track ta
                 JOIN release rel ON rel.id = ta.release_id
                 JOIN recording r ON r.id = ta.recording_id
                 JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id
                 JOIN artist a ON a.id = acn.artist_id
                 ORDER BY a.id, ta.id
                 LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        Id::from_bytes(r.get(1)?).into(),
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                    ))
                },
            )?)
        })
        .unwrap();

    let key = ritornel_domain::normalize::artist_key(&lib_artist_name);
    let t1 = NOW - 5 * DAY;
    let t2 = NOW - 4 * DAY;
    let t3 = NOW - 3 * DAY;
    // Two plays bound to the library artist, plus one unbound scrobble under a
    // distinct unlinked heard_artist row sharing the exact same `name_key`.
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![
                    scrobble(t1, &lib_artist_name, Some(&lib_album), &lib_title, 1),
                    scrobble(t2, &lib_artist_name, Some(&lib_album), &lib_title, 2),
                    scrobble(t3, "Temp Namesake", Some("Tape"), "Unlinked Cut", 3),
                ],
                t1 - DAY,
                NOW,
            ),
            full: false,
        })
        .unwrap();

    // Retarget the unlinked heard_artist row so its `name_key` matches the library
    // artist while keeping `artist_id = NULL, library_artist_id = NULL` (as happens
    // when two library artists share a key or an unlinked namesake exists).
    let key_copy = key.clone();
    library
        .write(
            WriteRequest {
                method: "test.unlinked_namesake",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                w.connection().execute(
                    "UPDATE heard_artist
                     SET name_key = ?1, name = ?2, artist_id = NULL, library_artist_id = NULL
                     WHERE name = 'Temp Namesake'",
                    (key_copy.as_str(), lib_artist_name.as_str()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let key_subj = HistorySubject::artist_key(key);
    let id_subj = HistorySubject::artist_id(lib_artist_uuid);

    // Key subject resolves strictly to the unlinked heard_artist row (1 play);
    // ID subject resolves strictly to the library artist (2 plays).
    let span_key = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(key_subj.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Year,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let span_id = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(id_subj.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Year,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(span_key.plays, 1);
    assert_eq!(span_id.plays, 2);

    let plays_key = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    subject: Some(key_subj.clone()),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    let plays_id = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(HistoryScope {
                    subject: Some(id_subj.clone()),
                    ..HistoryScope::default()
                }),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(plays_key.plays.len(), 1);
    assert_eq!(plays_id.plays.len(), 2);

    let sess_key = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(key_subj),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    let sess_id = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(id_subj),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(sess_key.sessions.len(), 1);
    assert_eq!(sess_id.sessions.len(), 2);
}

/// One evening from Friday 22:50 to Saturday 00:30, a play every ten minutes,
/// of two artists in turn, and a Wednesday's session of one of them.
#[test]
fn page_round_a_play_keeps_to_the_time_of_week() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");
    let day = |ymd| ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap();
    let friday = day(20250606) + 22 * HOUR + 50 * MINUTE;
    let wednesday = day(20250611) + 12 * HOUR;
    let artist = |n: i64| if n % 2 == 0 { "Even Act" } else { "Odd Act" };
    let mut records: Vec<ImportRecord> = (0..11)
        .map(|n| {
            let title = format!("Evening {n:02}");
            scrobble(friday + n * 10 * MINUTE, artist(n), None, &title, n as u64)
        })
        .collect();
    records.push(scrobble(wednesday, "Even Act", None, "Noon", 20));
    rig.ingest(&batch(records, friday - DAY, wednesday + DAY));

    let scope = |weekday, subject: Option<&str>| {
        Some(HistoryScope {
            subject: subject.map(|key| HistorySubject::artist_key(key.into())),
            time_of_week: Some(TimeOfWeek {
                weekdays: Some(vec![weekday]),
                from_hour: None,
                to_hour: None,
            }),
            ..HistoryScope::default()
        })
    };
    let every = history
        .history_plays(listener, HistoryPlaysParams::default(), TODAY)
        .unwrap();
    let id = |title: &str| -> Id {
        let of = |e: &&ritornel_history::HistoryPlayEntry| e.play.title.as_deref() == Some(title);
        every.plays.iter().find(of).unwrap().play.play_id
    };
    let plays = |title: &str, scope, limit| {
        let params = HistoryPlaysParams {
            around_play_id: Some(id(title).into()),
            scope,
            limit: Some(limit),
            ..HistoryPlaysParams::default()
        };
        history.history_plays(listener, params, TODAY)
    };
    let titles = |page: &ritornel_history::HistoryPlaysPage| -> Vec<String> {
        let title = |e: &ritornel_history::HistoryPlayEntry| e.play.title.clone().unwrap();
        page.plays.iter().map(title).collect()
    };

    // Saturday's plays are 07 to 10. The page never reaches Friday's or
    // Wednesday's, and says that nothing lies beyond it.
    let page = plays("Evening 08", scope(Weekday::Saturday, None), 50).unwrap();
    assert_eq!(
        titles(&page),
        ["Evening 07", "Evening 08", "Evening 09", "Evening 10"]
    );
    assert!(page.older.is_none() && page.newer.is_none());
    // The first of them goes on with Friday's session, and does not start one.
    assert!(page.plays.iter().all(|entry| !entry.session_start));
    let started = Some(id("Evening 00"));
    assert!(
        page.plays
            .iter()
            .all(|entry| entry.session_start_play_id == started)
    );
    let page = plays("Evening 08", scope(Weekday::Saturday, None), 2).unwrap();
    assert_eq!(titles(&page), ["Evening 08", "Evening 09"]);
    assert!(page.older.is_some() && page.newer.is_some());
    let page = plays("Evening 08", scope(Weekday::Saturday, Some("even act")), 50).unwrap();
    assert_eq!(titles(&page), ["Evening 08", "Evening 10"]);

    // A play the scope leaves out has no page round it.
    for (title, weekday, subject) in [
        ("Evening 02", Weekday::Saturday, None),
        ("Evening 02", Weekday::Saturday, Some("even act")),
        ("Evening 08", Weekday::Saturday, Some("odd act")),
        ("Noon", Weekday::Saturday, None),
    ] {
        let refused = plays(title, scope(weekday, subject), 50);
        assert!(
            matches!(refused, Err(Error::NotFound(_))),
            "{title}: {refused:?}"
        );
    }

    // A session is in scope for any play it holds, whichever play is named.
    let sessions = |title: &str, scope| {
        let params = HistorySessionsParams {
            around_play_id: Some(id(title).into()),
            scope,
            ..HistorySessionsParams::default()
        };
        history.history_sessions(listener, params, TODAY)
    };
    for (title, subject) in [
        ("Evening 02", None),
        ("Evening 08", None),
        ("Evening 01", Some("even act")),
    ] {
        let page = sessions(title, scope(Weekday::Saturday, subject)).unwrap();
        assert_eq!(page.sessions.len(), 1, "{title}");
        assert_eq!(page.sessions[0].play_count, Some(11), "{title}");
        assert!(page.older.is_none() && page.newer.is_none(), "{title}");
    }
    for (title, subject) in [("Noon", None), ("Noon", Some("even act"))] {
        let refused = sessions(title, scope(Weekday::Saturday, subject));
        assert!(
            matches!(refused, Err(Error::NotFound(_))),
            "{title}: {refused:?}"
        );
    }
}

#[test]
fn session_11_shape_sweep_all_landings_limits_and_when() {
    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = rig.account;

    // 11 mixed session shapes from 1 to 300 plays, including one crossing midnight
    // (session 4 starts at 23:50 on 2025-04-12 and crosses into 2025-04-13), with an
    // empty month (2025-05) between sessions 5 and 6, and distinct weekdays for `timeOfWeek`.
    struct Shape {
        ymd: i64,
        hour: i64,
        min: i64,
        len: usize,
        matches: &'static [usize],
    }
    let shapes = [
        Shape {
            ymd: 20250401,
            hour: 10,
            min: 0,
            len: 1,
            matches: &[0],
        }, // Tue
        Shape {
            ymd: 20250403,
            hour: 10,
            min: 0,
            len: 2,
            matches: &[0, 1],
        }, // Thu
        Shape {
            ymd: 20250406,
            hour: 10,
            min: 0,
            len: 5,
            matches: &[2],
        }, // Sun
        Shape {
            ymd: 20250409,
            hour: 10,
            min: 0,
            len: 12,
            matches: &[0, 11],
        }, // Wed
        Shape {
            ymd: 20250412,
            hour: 23,
            min: 50,
            len: 8,
            matches: &[1, 6],
        }, // Sat->Sun
        Shape {
            ymd: 20250420,
            hour: 14,
            min: 0,
            len: 45,
            matches: &[5, 25, 40],
        }, // Sun
        Shape {
            ymd: 20250602,
            hour: 9,
            min: 0,
            len: 120,
            matches: &[10, 100],
        }, // Mon
        Shape {
            ymd: 20250606,
            hour: 16,
            min: 0,
            len: 250,
            matches: &[50, 200],
        }, // Fri
        Shape {
            ymd: 20250610,
            hour: 11,
            min: 0,
            len: 300,
            matches: &[0, 150, 299],
        }, // Tue
        Shape {
            ymd: 20250614,
            hour: 18,
            min: 0,
            len: 3,
            matches: &[1],
        }, // Sat
        Shape {
            ymd: 20250618,
            hour: 20,
            min: 0,
            len: 19,
            matches: &[4, 9, 14],
        }, // Wed
    ];
    let mut scrobbles = Vec::new();
    let mut seq = 1u64;
    for s in &shapes {
        let base = ritornel_domain::history::start_of_day_ms(s.ymd, "UTC").unwrap()
            + s.hour * HOUR
            + s.min * MINUTE;
        for i in 0..s.len {
            let artist = if s.matches.contains(&i) {
                "Sweep Star"
            } else {
                "Sweep Crowd"
            };
            scrobbles.push(scrobble(
                base + (i as i64) * 3 * MINUTE,
                artist,
                Some("Sweep LP"),
                "Cut",
                seq,
            ));
            seq += 1;
        }
    }
    // 12th shape: a 3-play zoneless session inside empty May (2025-05-15 12:00 UTC)
    // so both all-music and subject empty landings (including landing directly on
    // 2025-05-15) must reach it without skipping or duplicating.
    let zoneless_base =
        ritornel_domain::history::start_of_day_ms(20250515, "UTC").unwrap() + 12 * HOUR;
    for i in 0..3 {
        let artist = if i == 1 { "Sweep Star" } else { "Sweep Crowd" };
        scrobbles.push(scrobble(
            zoneless_base + i * 3 * MINUTE,
            artist,
            Some("Sweep LP"),
            "Cut",
            seq,
        ));
        seq += 1;
    }
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                scrobbles,
                ritornel_domain::history::start_of_day_ms(20250301, "UTC").unwrap(),
                NOW,
            ),
            full: false,
        })
        .unwrap();
    library
        .write(
            WriteRequest {
                method: "test.make_sweep_zoneless",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                let c = w.connection();
                c.execute(
                    "UPDATE play_event SET local_date_ymd = NULL, local_dow = NULL,
                     local_hour = NULL, zone_basis = 'none', calendar_basis = 'none'
                     WHERE event_at_ms >= ?1 AND event_at_ms <= ?2",
                    (zoneless_base, zoneless_base + 10 * MINUTE),
                )?;
                c.execute(
                    "UPDATE play_event_artist SET local_date_ymd = NULL
                     WHERE event_at_ms >= ?1 AND event_at_ms <= ?2",
                    (zoneless_base, zoneless_base + 10 * MINUTE),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let subj = HistorySubject::artist_key("sweep star".into());
    let to_cur = |c: ritornel_history::PlayCursor| PlayCursor {
        played_at_ms: c.at_ms,
        play_id: c.play_id.into(),
    };
    type Sig = (
        Option<Id>,
        Option<u64>,
        Option<u64>,
        Option<i64>,
        Option<i64>,
        Option<u64>,
        Option<u64>,
        Vec<(Id, Option<u64>, Option<u64>, Option<bool>)>,
    );
    let sig = |s: &ritornel_history::HistorySessionEntry| -> Sig {
        (
            s.session_start_play_id,
            s.play_count,
            s.matched_count,
            s.started_at_ms,
            s.ended_at_ms,
            s.omitted_before,
            s.omitted_after,
            s.plays
                .iter()
                .map(|p| (p.play.play.play_id, p.position, p.omitted_before, p.matched))
                .collect(),
        )
    };

    // Sweep both with subject and without subject, with and without a weekday `timeOfWeek`.
    let weekend = TimeOfWeek {
        weekdays: Some(vec![Weekday::Saturday, Weekday::Sunday]),
        from_hour: None,
        to_hour: None,
    };
    for (subject_opt, when_opt, expected_n) in [
        (Some(subj.clone()), None, 12usize),
        (None, None, 12usize),
        // Shapes 2 (Sun), 4 (Sat->Sun), 5 (Sun), 7 (Fri 16:00 + 250*3m -> Sat 04:30), 9 (Sat).
        // The zoneless session in May has no local weekday, so `timeOfWeek` keeps 5.
        (Some(subj.clone()), Some(weekend.clone()), 5usize),
        (None, Some(weekend.clone()), 5usize),
    ] {
        // Baseline full walk at limit=50 newest-first -> backward.
        let mut baseline: Vec<Sig> = Vec::new();
        let mut before: Option<PlayCursor> = None;
        loop {
            let p = history
                .history_sessions(
                    listener,
                    HistorySessionsParams {
                        scope: Some(HistoryScope {
                            subject: subject_opt.clone(),
                            time_of_week: when_opt.clone(),
                            ..HistoryScope::default()
                        }),
                        before,
                        limit: Some(50),
                        ..HistorySessionsParams::default()
                    },
                    TODAY,
                )
                .unwrap();
            assert!(!p.sessions.is_empty(), "dead cursor encountered");
            let mut chunk: Vec<Sig> = p.sessions.iter().map(sig).collect();
            chunk.reverse();
            baseline.extend(chunk);
            before = p.older.map(to_cur);
            if before.is_none() {
                break;
            }
        }
        baseline.reverse();
        assert_eq!(baseline.len(), expected_n);

        // Pick a play from the middle session for `aroundPlayId`.
        let mid_play = baseline[baseline.len() / 2].0.unwrap();

        // Test 11 landings across limits 1, 2, 3, 7, 50, paging BOTH older and newer!
        let landings: Vec<(Option<&str>, Option<&str>, Option<Id>)> = vec![
            (None, None, None),                             // 1. newest
            (Some("2025-04-01"), None, None),               // 2. from earliest
            (Some("2025-04-01"), Some("2025-06-30"), None), // 3. range straddling zoneless May
            (Some("2025-04-12"), Some("2025-04-12"), None), // 4. active day (midnight)
            (Some("2025-04-15"), Some("2025-04-15"), None), // 5. empty day between
            (Some("2025-05-01"), Some("2025-05-31"), None), // 6. empty month with zoneless inside
            (Some("2025-05-15"), Some("2025-05-15"), None), // 7. zoneless session's own UTC day
            (None, Some("2025-03-15"), None),               // 8. to-only empty landing before first
            (Some("2025-01-01"), Some("2025-01-31"), None), // 9. before first play
            (Some("2025-12-01"), Some("2025-12-31"), None), // 10. after last play
            (None, None, Some(mid_play)),                   // 11. aroundPlayId
        ];
        for lim in [1u32, 2, 3, 7, 50] {
            for &(fd, td, around) in &landings {
                let first = history
                    .history_sessions(
                        listener,
                        HistorySessionsParams {
                            scope: Some(HistoryScope {
                                from_date: fd.map(str::to_owned),
                                to_date: td.map(str::to_owned),
                                subject: subject_opt.clone(),
                                time_of_week: when_opt.clone(),
                            }),
                            around_play_id: around.map(Into::into),
                            limit: Some(lim),
                            ..HistorySessionsParams::default()
                        },
                        TODAY,
                    )
                    .unwrap();
                let mut left: Vec<Sig> = Vec::new();
                let mut cur = first.older.map(to_cur);
                while let Some(c) = cur {
                    let p = history
                        .history_sessions(
                            listener,
                            HistorySessionsParams {
                                scope: Some(HistoryScope {
                                    subject: subject_opt.clone(),
                                    time_of_week: when_opt.clone(),
                                    ..HistoryScope::default()
                                }),
                                before: Some(c),
                                limit: Some(lim),
                                ..HistorySessionsParams::default()
                            },
                            TODAY,
                        )
                        .unwrap();
                    assert!(!p.sessions.is_empty(), "dead older cursor lim={lim}");
                    let mut chunk: Vec<Sig> = p.sessions.iter().map(sig).collect();
                    chunk.reverse();
                    left.extend(chunk);
                    cur = p.older.map(to_cur);
                }
                left.reverse();
                let mut right: Vec<Sig> = Vec::new();
                let mut cur = first.newer.map(to_cur);
                while let Some(c) = cur {
                    let p = history
                        .history_sessions(
                            listener,
                            HistorySessionsParams {
                                scope: Some(HistoryScope {
                                    subject: subject_opt.clone(),
                                    time_of_week: when_opt.clone(),
                                    ..HistoryScope::default()
                                }),
                                after: Some(c),
                                limit: Some(lim),
                                ..HistorySessionsParams::default()
                            },
                            TODAY,
                        )
                        .unwrap();
                    assert!(!p.sessions.is_empty(), "dead newer cursor lim={lim}");
                    right.extend(p.sessions.iter().map(sig));
                    cur = p.newer.map(to_cur);
                }
                let mut combined = left;
                combined.extend(first.sessions.iter().map(sig));
                combined.extend(right);
                assert_eq!(
                    combined,
                    baseline,
                    "sweep mismatch lim={lim} landing=({fd:?},{td:?},{around:?}) \
                     subj={} when={}",
                    subject_opt.is_some(),
                    when_opt.is_some()
                );
            }
        }
    }
}

#[test]
fn song_album_artist_subject_matches_heard_album_across_all_song_paths() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(8);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();

    let (own_rg_id, comp_rg_id, comp_curator_id, own_artist_uuid, own_rid, comp_rid) = library
        .read(|c| {
            let mut rows = c.prepare(
                "SELECT r.id, r.release_group_id, acn.artist_id, a.public_uuid, t.recording_id
                     FROM release r
                     JOIN artist_credit_name acn
                       ON acn.artist_credit_id = r.display_artist_credit_id AND acn.position = 0
                     JOIN artist a ON a.id = acn.artist_id
                     JOIN track t ON t.release_id = r.id
                     WHERE r.listed = 1
                     GROUP BY r.release_group_id
                     ORDER BY r.id",
            )?;
            let list: Vec<(i64, i64, i64, [u8; 16], i64)> = rows
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<Result<_, _>>()?;
            let first = list[0];
            let second = list.iter().copied().find(|x| x.2 != first.2).unwrap();
            let third = list
                .iter()
                .copied()
                .find(|x| x.2 != first.2 && x.2 != second.2)
                .unwrap();
            Ok((
                first.1,
                second.1,
                third.2,
                Id::from_bytes(first.3),
                first.4,
                second.4,
            ))
        })
        .unwrap();

    // Fetch display names for the two bound tracks + re-credit `comp_rg_id` to
    // `comp_curator_id` (who has zero track plays on `comp_rg_id`).
    let (own_artist, own_album, own_title, comp_artist, comp_album, comp_title, own_rec_uuid) =
        library
            .read(|c| {
                let q = |rid: i64| -> rusqlite::Result<(String, String, String, [u8; 16])> {
                    c.query_row(
                        "SELECT ac.display_text, rel.display_title,
                                rec.display_title, rec.public_uuid
                         FROM recording rec
                         JOIN track t ON t.recording_id = rec.id
                         JOIN release rel ON rel.id = t.release_id
                         JOIN artist_credit ac ON ac.id = rec.display_artist_credit_id
                         WHERE rec.id = ?1 LIMIT 1",
                        [rid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                };
                let (oa, oal, ot, oru) = q(own_rid)?;
                let (ca, cal, ct, _) = q(comp_rid)?;
                Ok((oa, oal, ot, ca, cal, ct, Id::from_bytes(oru)))
            })
            .unwrap();

    library
        .write(
            WriteRequest {
                method: "test.cp4_recredit",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let curator_ac: i64 = c.query_row(
                    "SELECT r.display_artist_credit_id FROM release r
                     JOIN artist_credit_name acn
                       ON acn.artist_credit_id = r.display_artist_credit_id
                     WHERE acn.artist_id = ?1 LIMIT 1",
                    [comp_curator_id],
                    |r| r.get(0),
                )?;
                c.execute(
                    "UPDATE release SET display_artist_credit_id = ?1 WHERE release_group_id = ?2",
                    (curator_ac, comp_rg_id),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let day_ms = |ymd: i64, hour: i64| {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hour * HOUR
    };
    let mut scrobbles = Vec::new();
    let mut seq = 1u64;
    let mut add = |ms: i64, artist: &str, album: &str, title: &str| {
        scrobbles.push(scrobble(ms, artist, Some(album), title, seq));
        seq += 1;
    };
    // Session 1: own song -> compilation song -> unbound song (so neighbors also sees all three!)
    let t0 = day_ms(20260510, 12);
    add(t0, &own_artist, &own_album, &own_title);
    add(t0 + 4 * MINUTE, &comp_artist, &comp_album, &comp_title);
    add(t0 + 8 * MINUTE, "Streamed Duo", "Floating LP", "Drift Song");
    // Second session so own -> unbound also appears cleanly in neighbors
    let t1 = day_ms(20260511, 12);
    add(t1, &own_artist, &own_album, &own_title);
    add(t1 + 4 * MINUTE, &comp_artist, &comp_album, &comp_title);

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, day_ms(20260101, 0), NOW),
            full: false,
        })
        .unwrap();

    // Build ground-truth map from `history.albums` (subject -> (artistSubject, artistName)).
    let albums = history
        .heard_albums(listener, HeardListParams::default(), TODAY)
        .unwrap();
    let album_artist_map: std::collections::HashMap<
        HistorySubject,
        (Option<HistorySubject>, String),
    > = albums
        .albums
        .iter()
        .map(|a| {
            (
                a.subject.clone().unwrap(),
                (a.artist_subject.clone(), a.artist_name.clone()),
            )
        })
        .collect();
    let own_rg_uuid: ritornel_contract::ReleaseGroupId = library
        .read(|c| {
            let b: [u8; 16] = c.query_row(
                "SELECT public_uuid FROM release_group WHERE id = ?1",
                [own_rg_id],
                |r| r.get(0),
            )?;
            Ok(Id::from_bytes(b).into())
        })
        .unwrap();
    let comp_rg_uuid: ritornel_contract::ReleaseGroupId = library
        .read(|c| {
            let b: [u8; 16] = c.query_row(
                "SELECT public_uuid FROM release_group WHERE id = ?1",
                [comp_rg_id],
                |r| r.get(0),
            )?;
            Ok(Id::from_bytes(b).into())
        })
        .unwrap();
    assert_eq!(
        album_artist_map[&HistorySubject::album_group(own_rg_uuid)].0,
        Some(HistorySubject::artist_id(own_artist_uuid.into()))
    );
    assert_eq!(
        album_artist_map[&HistorySubject::album_group(comp_rg_uuid)].0,
        None,
        "compilation album must omit artistSubject"
    );

    // 1. All-time `history.songs` (`scan_lifetime_songs`)
    let all_songs = history
        .heard_songs(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert_eq!(all_songs.songs.len(), 3);
    for song in &all_songs.songs {
        assert!(!song.albums.is_empty());
        for alb in &song.albums {
            let (ref expected_subj, ref expected_name) = album_artist_map[&alb.subject];
            assert_eq!(
                alb.artist_subject, *expected_subj,
                "all-time SongAlbum.artistSubject must match HeardAlbum.artistSubject for {}",
                alb.name
            );
            assert_eq!(
                alb.artist_name.as_deref(),
                (!expected_name.is_empty()).then_some(expected_name.as_str()),
                "all-time SongAlbum.artistName must match HeardAlbum.artistName for {}",
                alb.name
            );
        }
    }

    // 2. Date-filtered `history.songs` (`hydrate_song_window` path)
    let filtered_songs = history
        .heard_songs(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-05-01".to_owned()),
                    to_date: Some("2026-05-31".to_owned()),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(filtered_songs.songs.len(), 3);
    for song in &filtered_songs.songs {
        for alb in &song.albums {
            let (ref expected_subj, ref expected_name) = album_artist_map[&alb.subject];
            assert_eq!(
                alb.artist_subject, *expected_subj,
                "filtered SongAlbum.artistSubject must match HeardAlbum.artistSubject"
            );
            assert_eq!(
                alb.artist_name.as_deref(),
                (!expected_name.is_empty()).then_some(expected_name.as_str()),
                "filtered SongAlbum.artistName must match HeardAlbum.artistName"
            );
        }
    }

    // 3. `history.neighbors` returns dedicated `NeighborSong` (no `albums` list)
    //    while preserving song subject and transition count.
    let next = history
        .history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(HistorySubject::song_recording(own_rec_uuid.into())),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(next.songs.len(), 1);
    assert_eq!(next.songs[0].transitions, 2);
    assert_eq!(next.songs[0].days, 2);
    let _ = &album_artist_map[&HistorySubject::album_group(comp_rg_uuid)];

    // 4. `history.search` carries identical `SongAlbum.artistName` and `artistSubject`.
    for song in &all_songs.songs {
        let found = history
            .history_search(
                listener,
                HistorySearchParams {
                    query: song.title.clone(),
                    scope: None,
                    limit: Some(10),
                },
                TODAY,
            )
            .unwrap();
        let hit = found
            .songs
            .iter()
            .find(|s| s.subject == song.subject)
            .expect("song found in history.search");
        assert_eq!(hit.albums, song.albums);
    }
}

#[test]
fn history_span_about_describes_artists_albums_songs_merges_and_empty_scopes() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(12);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();

    // Pick 5 distinct library artists/albums:
    // 0: portrait artist + album with cover & stored dominant_color
    // 1: fallback-cover artist (no portrait) + album re-credited as compilation
    // 2: artist merged into artist 0 (predecessor -> canonical) + unplayed curator
    // 3: unplayed library artist & recording (0 plays anywhere)
    #[allow(clippy::type_complexity)]
    let picked: Vec<(
        i64,
        [u8; 16],
        String,
        i64,
        [u8; 16],
        String,
        i64,
        [u8; 16],
        String,
        Option<i64>,
    )> = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT a.id, a.public_uuid, a.display_name,
                            rg.id, rg.public_uuid, r.display_title,
                            rec.id, rec.public_uuid, rec.display_title,
                            r.display_image_id
                     FROM release r
                     JOIN release_group rg ON rg.id = r.release_group_id
                     JOIN artist_credit_name acn
                       ON acn.artist_credit_id = r.display_artist_credit_id AND acn.position = 0
                     JOIN artist a ON a.id = acn.artist_id
                     JOIN track t ON t.release_id = r.id
                     JOIN recording rec ON rec.id = t.recording_id
                     WHERE r.listed = 1
                     GROUP BY a.id
                     ORDER BY a.id
                     LIMIT 6",
            )?;
            let out = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                    ))
                })?
                .collect::<Result<_, _>>()?;
            Ok(out)
        })
        .unwrap();
    assert!(picked.len() >= 5);
    let p0 = &picked[0];
    let p1 = &picked[1];
    let p2 = &picked[2];
    let p3 = &picked[3];
    let p4 = &picked[4];

    let portrait_uuid = [0xA4u8; 16];
    let packed_portrait: i64 = (180 << 8) | 70;
    let packed_cover0: i64 = (35 << 8) | 85;
    let packed_cover1: i64 = (120 << 8) | 60;
    let (p0_a, p0_rec, p0_img, p1_rg, p1_img, p2_a, p2_rec, p4_a) =
        (p0.0, p0.6, p0.9, p1.3, p1.9, p2.0, p2.6, p4.0);
    library
        .write(
            WriteRequest {
                method: "test.cp4_about_setup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let rev = write.rev();
                let c = write.connection();
                if let Some(img0) = p0_img {
                    c.execute(
                        "UPDATE image SET dominant_color = ?1 WHERE id = ?2",
                        (packed_cover0, img0),
                    )?;
                }
                if let Some(img1) = p1_img {
                    c.execute(
                        "UPDATE image SET dominant_color = ?1 WHERE id = ?2",
                        (packed_cover1, img1),
                    )?;
                }
                c.execute(
                    "INSERT INTO image
                       (public_uuid, content_hash, dominant_color, mime_type, size_bytes, rev)
                     VALUES (?1, randomblob(32), ?2, 'image/jpeg', 128, ?3)",
                    (&portrait_uuid[..], packed_portrait, rev),
                )?;
                let portrait_img = c.last_insert_rowid();
                let folder_id: i64 =
                    c.query_row("SELECT id FROM source LIMIT 1", [], |r| r.get(0))?;
                c.execute(
                    "INSERT INTO artist_image
                       (artist_id, kind, image_id, folder_id, path, matched_by, rev)
                     VALUES (?1, 'portrait', ?2, ?3, 'p0.jpg', 'name', ?4)",
                    (p0_a, portrait_img, folder_id, rev),
                )?;
                // Merge p2's artist into p0 and p2's recording into p0's recording.
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'artist', ?2, ?3)",
                    (p2_a, p0_a, rev),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (p2_rec, p0_rec, rev),
                )?;
                // Re-credit p1's album to p4 (curator with no plays on p1's album).
                let curator_ac: i64 = c.query_row(
                    "SELECT r.display_artist_credit_id FROM release r
                     JOIN artist_credit_name acn
                       ON acn.artist_credit_id = r.display_artist_credit_id
                     WHERE acn.artist_id = ?1 LIMIT 1",
                    [p4_a],
                    |r| r.get(0),
                )?;
                c.execute(
                    "UPDATE release SET display_artist_credit_id = ?1 WHERE release_group_id = ?2",
                    (curator_ac, p1_rg),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let day_ms = |ymd: i64, hour: i64| {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hour * HOUR
    };
    let mut scrobbles = Vec::new();
    let mut seq = 1u64;
    let mut add = |ms: i64, artist: &str, album: Option<&str>, title: &str| {
        scrobbles.push(scrobble(ms, artist, album, title, seq));
        seq += 1;
    };
    // Plays in 2025 only (so querying 2026 tests 0-plays-in-scope-but-plays-elsewhere).
    add(day_ms(20250601, 10), &p0.2, Some(&p0.5), &p0.8);
    add(day_ms(20250602, 10), &p1.2, Some(&p1.5), &p1.8);
    // Unbound song with two spellings: 1st play is lowercase "night fog" (1x),
    // 2nd and 3rd plays are "Night Fog" (2x) so most-played spelling differs
    // from first-seen spelling (killing any first-spelling mutant).
    add(
        day_ms(20250603, 10),
        "Velvet Static",
        Some("B-Sides"),
        "night fog",
    );
    add(
        day_ms(20250604, 10),
        "Velvet Static",
        Some("Echoes EP"),
        "Night Fog",
    );
    add(
        day_ms(20250605, 10),
        "Velvet Static",
        Some("Echoes EP"),
        "Night Fog",
    );

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, day_ms(20250101, 0), NOW),
            full: false,
        })
        .unwrap();

    let span_of = |subj: Option<HistorySubject>, from: Option<&str>, to: Option<&str>| {
        history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(HistoryScope {
                        from_date: from.map(str::to_owned),
                        to_date: to.map(str::to_owned),
                        time_of_week: None,
                        subject: subj,
                    }),
                    by: SpanGranularity::Year,
                    top: None,
                    layers: None,
                },
                TODAY,
            )
            .unwrap()
    };

    // 1. Unscoped span omits `about`.
    assert_eq!(span_of(None, None, None).about, None);

    // 2. Portrait artist (stepping to the artist gets the portrait via `about`).
    let a0_subj = HistorySubject::artist_id(Id::from_bytes(p0.1).into());
    let s_a0 = span_of(
        Some(a0_subj.clone()),
        Some("2026-01-01"),
        Some("2026-12-31"),
    );
    assert_eq!(s_a0.plays, 0);
    let about_a0 = s_a0
        .about
        .expect("artist described even with 0 plays in scope");
    assert_eq!(about_a0.subject.as_ref(), Some(&a0_subj));
    assert_eq!(about_a0.name, p0.2);
    assert_eq!(about_a0.artist_name, None);
    assert_eq!(about_a0.album_name, None);
    assert_eq!(
        about_a0.image_id,
        Some(Id::from_bytes(portrait_uuid).into())
    );
    assert_eq!(about_a0.portrait, Some(true));
    assert_eq!(
        about_a0.dominant_color,
        Some(DominantColor {
            hue: 180,
            saturation: 70
        })
    );

    // 3. Merged artist queried by predecessor ID resolves to canonical name & subject.
    let a2_old_subj = HistorySubject::artist_id(Id::from_bytes(p2.1).into());
    let about_merged = span_of(Some(a2_old_subj), None, None).about.unwrap();
    assert_eq!(about_merged.subject.as_ref(), Some(&a0_subj));
    assert_eq!(about_merged.name, p0.2);

    // 4. Fallback-cover artist (p1 has no portrait; falls back to own cover, portrait=false).
    let a1_subj = HistorySubject::artist_id(Id::from_bytes(p1.1).into());
    let about_a1 = span_of(Some(a1_subj.clone()), None, None).about.unwrap();
    assert_eq!(about_a1.name, p1.2);
    if about_a1.image_id.is_some() {
        assert_eq!(about_a1.portrait, Some(false));
    }

    // 5. Compilation library album (p1 re-credited to p4): omits artistSubject, keeps art/colour.
    let alb1_subj = HistorySubject::album_group(Id::from_bytes(p1.4).into());
    let about_comp = span_of(
        Some(alb1_subj.clone()),
        Some("2026-01-01"),
        Some("2026-12-31"),
    )
    .about
    .unwrap();
    assert_eq!(about_comp.subject.as_ref(), Some(&alb1_subj));
    assert_eq!(about_comp.name, p1.5);
    assert_eq!(about_comp.artist_subject, None);
    assert!(about_comp.artist_name.is_some());
    assert_eq!(about_comp.portrait, None);
    assert_eq!(
        about_comp.dominant_color,
        p1.9.map(|_| DominantColor {
            hue: 120,
            saturation: 60
        })
    );

    // 6. Bound song (merged predecessor ID, 0 plays in 2026): describes song, album, colour.
    let r0_subj = HistorySubject::song_recording(Id::from_bytes(p0.7).into());
    let r2_old_subj = HistorySubject::song_recording(Id::from_bytes(p2.7).into());
    let about_song = span_of(Some(r2_old_subj), Some("2026-01-01"), Some("2026-12-31"))
        .about
        .unwrap();
    assert_eq!(about_song.subject.as_ref(), Some(&r0_subj));
    assert_eq!(about_song.name, p0.8);
    assert_eq!(about_song.artist_subject, Some(a0_subj.clone()));
    assert_eq!(about_song.album_name.as_deref(), Some(p0.5.as_str()));
    assert_eq!(
        about_song.album_subject,
        Some(HistorySubject::album_group(Id::from_bytes(p0.4).into()))
    );
    assert_eq!(
        about_song.dominant_color,
        p0.9.map(|_| DominantColor {
            hue: 35,
            saturation: 85
        })
    );

    // 7. Unplayed library artist & unplayed library recording (0 plays anywhere): still described!
    let a3_subj = HistorySubject::artist_id(Id::from_bytes(p3.1).into());
    let s_unplayed_a = span_of(Some(a3_subj.clone()), None, None);
    assert_eq!(s_unplayed_a.plays, 0);
    assert_eq!(s_unplayed_a.about.as_ref().unwrap().name, p3.2);
    let r3_subj = HistorySubject::song_recording(Id::from_bytes(p3.7).into());
    let s_unplayed_r = span_of(Some(r3_subj.clone()), None, None);
    assert_eq!(s_unplayed_r.plays, 0);
    let about_r3 = s_unplayed_r
        .about
        .expect("unplayed library recording described");
    assert_eq!(about_r3.name, p3.8);
    assert_eq!(about_r3.album_name.as_deref(), Some(p3.5.as_str()));
    assert_eq!(
        about_r3.album_subject,
        Some(HistorySubject::album_group(Id::from_bytes(p3.4).into()))
    );

    // 8. Unbound artist, unbound album, and unbound song (best spelling + primary album),
    //    queried in 2026 (0 plays in scope, plays in 2025).
    let ua_subj = HistorySubject::artist_key("velvet static".to_owned());
    let about_ua = span_of(
        Some(ua_subj.clone()),
        Some("2026-01-01"),
        Some("2026-12-31"),
    )
    .about
    .unwrap();
    assert_eq!(about_ua.name, "Velvet Static");
    assert_eq!(about_ua.subject.as_ref(), Some(&ua_subj));

    let ualb_subj = HistorySubject::album_keys("velvet static".to_owned(), "echoes ep".to_owned());
    let about_ualb = span_of(
        Some(ualb_subj.clone()),
        Some("2026-01-01"),
        Some("2026-12-31"),
    )
    .about
    .unwrap();
    assert_eq!(about_ualb.name, "Echoes EP");
    assert_eq!(about_ualb.artist_name.as_deref(), Some("Velvet Static"));
    assert_eq!(about_ualb.artist_subject, Some(ua_subj.clone()));

    let usong_subj = HistorySubject::song_keys("velvet static".to_owned(), "night fog".to_owned());
    let s_usong = span_of(
        Some(usong_subj.clone()),
        Some("2026-01-01"),
        Some("2026-12-31"),
    );
    assert_eq!(s_usong.plays, 0);
    let about_usong = s_usong
        .about
        .expect("unbound song described when played elsewhere");
    assert_eq!(about_usong.subject.as_ref(), Some(&usong_subj));
    assert_eq!(about_usong.name, "Night Fog");
    assert_eq!(about_usong.artist_name.as_deref(), Some("Velvet Static"));
    assert_eq!(about_usong.artist_subject, Some(ua_subj));
    assert_eq!(about_usong.album_name.as_deref(), Some("Echoes EP"));
    assert_eq!(about_usong.album_subject, Some(ualb_subj));

    // 9. Unknown opaque keys return `about: None` (never fabricate display names).
    assert_eq!(
        span_of(
            Some(HistorySubject::artist_key("never heard xyz".to_owned())),
            None,
            None
        )
        .about,
        None
    );
    assert_eq!(
        span_of(
            Some(HistorySubject::album_keys(
                "velvet static".to_owned(),
                "no such album".to_owned()
            )),
            None,
            None
        )
        .about,
        None
    );
    assert_eq!(
        span_of(
            Some(HistorySubject::song_keys(
                "velvet static".to_owned(),
                "no such song".to_owned()
            )),
            None,
            None
        )
        .about,
        None
    );
}

#[test]
fn history_search_matching_rules_edge_cases_and_differential_agreement() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(12);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();

    // Pick 5 library artists for:
    // - p_merged_keep + p_merged_old (artist & recording merge -> 1 canonical row)
    // - p_comp_track (on album re-credited to unplayed p_unplayed_curator)
    // - p_unplayed (never played -> must NEVER appear in history.search)
    // Plus we create:
    // - two namesake library artists both named "Moss Arcade"
    // - a guest-only unlisted library artist (`listed = 0`)
    // - streamed-only music covering accents ("Café & Tea" / "Björk"), punctuation ("AC/DC",
    //   "Don't Look", "!!!"), leading "The" ("The Pines"), 1-char ("X"), and Spotify stream_import.
    let picked: Vec<(i64, String, i64, String, i64, String)> = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT a.id, a.display_name, rg.id, r.display_title, rec.id, rec.display_title
                 FROM release r
                 JOIN release_group rg ON rg.id = r.release_group_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id = r.display_artist_credit_id AND acn.position = 0
                 JOIN artist a ON a.id = acn.artist_id
                 JOIN track t ON t.release_id = r.id
                 JOIN recording rec ON rec.id = t.recording_id
                 WHERE r.listed = 1
                 GROUP BY a.id
                 ORDER BY a.id
                 LIMIT 5",
            )?;
            let out = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })?
                .collect::<Result<_, _>>()?;
            Ok(out)
        })
        .unwrap();
    let p_keep = &picked[0];
    let p_old = &picked[1];
    let p_comp = &picked[2];
    let p_curator = &picked[3];
    let p_unplayed = &picked[4];

    let day_ms = |ymd: i64, hour: i64| {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hour * HOUR
    };
    let mut scrobbles = Vec::new();
    let mut seq = 1u64;
    let mut add = |ymd: i64, hour: i64, artist: &str, album: Option<&str>, title: &str| {
        scrobbles.push(scrobble(day_ms(ymd, hour), artist, album, title, seq));
        seq += 1;
    };

    // Merged artist/recording plays across 2025 and 2026
    add(20250410, 10, &p_keep.1, Some(&p_keep.3), &p_keep.5);
    add(20260410, 10, &p_old.1, Some(&p_old.3), &p_old.5);
    add(20260411, 10, &p_old.1, Some(&p_old.3), &p_old.5);
    // Compilation track plays
    add(20260501, 10, &p_comp.1, Some(&p_comp.3), &p_comp.5);
    add(20260502, 10, &p_comp.1, Some(&p_comp.3), &p_comp.5);
    // Accents, punctuation, "&", leading "The", 1-char, streamed-only
    add(20260601, 14, "Björk", Some("Café & Tea"), "Don't Blink");
    add(20260602, 14, "Björk", Some("Café & Tea"), "Don't Blink");
    add(20260603, 14, "Björk", Some("Café & Tea"), "Don't Blink");
    add(20260604, 14, "AC/DC", Some("Back/In"), "High-Voltage");
    add(20260605, 14, "The Pines", Some("North Woods"), "Low Tide");
    add(20260606, 14, "The Pines", Some("North Woods"), "Low Tide");
    add(20260607, 14, "Pines", Some("Coastline"), "Salt Air");
    add(20260608, 14, "X", Some("Los Angeles"), "Xanadu");
    add(20260609, 14, "!!!", Some("Louden Up"), "Hello");
    // Unbound artist played only in 2025 (for date-scope exclusion check)
    add(20250701, 20, "Zebra Echo", Some("Zebra LP"), "Zebra Song");

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, day_ms(20250101, 0), NOW),
            full: false,
        })
        .unwrap();

    // Apply merges, re-credit compilation, create two namesake library artists
    // ("Moss Arcade") + a guest-only unlisted artist ("Guest Velvet") + a Spotify stream_import!
    let ns_a_bytes = [0xC1u8; 16];
    let ns_b_bytes = [0xC2u8; 16];
    let guest_bytes = [0xC3u8; 16];
    let ns_a_uuid = Id::from_bytes(ns_a_bytes);
    let ns_b_uuid = Id::from_bytes(ns_b_bytes);
    let guest_uuid = Id::from_bytes(guest_bytes);
    let (p_keep_a, p_keep_rec, p_old_a, p_old_rec, p_comp_a, p_comp_rg, p_cur_a, p_unp_a) = (
        p_keep.0,
        p_keep.4,
        p_old.0,
        p_old.4,
        p_comp.0,
        p_comp.2,
        p_curator.0,
        p_unplayed.0,
    );
    library
        .write(
            WriteRequest {
                method: "test.cp4_search_setup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let rev = write.rev();
                let c = write.connection();
                // Merge p_old -> p_keep
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'artist', ?2, ?3)",
                    (p_old_a, p_keep_a, rev),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (p_old_rec, p_keep_rec, rev),
                )?;
                // Re-credit compilation album p_comp to p_curator (unplayed on p_comp)
                let curator_ac: i64 = c.query_row(
                    "SELECT r.display_artist_credit_id FROM release r
                     JOIN artist_credit_name acn
                       ON acn.artist_credit_id = r.display_artist_credit_id
                     WHERE acn.artist_id = ?1 LIMIT 1",
                    [p_cur_a],
                    |r| r.get(0),
                )?;
                c.execute(
                    "UPDATE release SET display_artist_credit_id = ?1 WHERE release_group_id = ?2",
                    (curator_ac, p_comp_rg),
                )?;
                // Rename p_unplayed to a distinctive unplayed name to search directly.
                c.execute(
                    "UPDATE artist
                     SET display_name = 'Unplayed Phantom', filed_name = 'unplayed phantom'
                     WHERE id = ?1",
                    [p_unp_a],
                )?;
                // Two namesake library artists ("Moss Arcade") + guest-only artist ("Guest Velvet")
                let insert_artist = |c: &rusqlite::Connection,
                                     uuid: &[u8; 16],
                                     name: &str,
                                     filed: &str,
                                     listed: i64|
                 -> rusqlite::Result<i64> {
                    c.execute(
                        "INSERT INTO artist (public_uuid, display_name, filed_name, listed, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        (&uuid[..], name, filed, listed, rev),
                    )?;
                    Ok(c.last_insert_rowid())
                };
                let ns_a = insert_artist(c, &ns_a_bytes, "Moss Arcade", "moss arcade", 1)?;
                let ns_b = insert_artist(c, &ns_b_bytes, "Moss Arcade", "moss arcade", 1)?;
                let guest = insert_artist(c, &guest_bytes, "Guest Velvet", "guest velvet", 0)?;
                c.execute(
                    "INSERT INTO heard_artist (artist_id, rev) VALUES (?1, ?2)",
                    (ns_a, rev),
                )?;
                let ha_ns_a = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO heard_artist (artist_id, rev) VALUES (?1, ?2)",
                    (ns_b, rev),
                )?;
                let ha_ns_b = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO heard_artist (artist_id, rev) VALUES (?1, ?2)",
                    (guest, rev),
                )?;
                let ha_guest = c.last_insert_rowid();
                // Attach ha_guest as a guest artist on p_comp's plays.
                let comp_ha: i64 = c.query_row(
                    "SELECT id FROM heard_artist WHERE artist_id = ?1",
                    [p_comp_a],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO play_event_artist (
                       play_event_id, heard_artist_id, listener_id, counted,
                       local_date_ymd, event_at_ms, rev
                     )
                     SELECT pa.play_event_id, ?1, pa.listener_id, pa.counted,
                            pa.local_date_ymd, pa.event_at_ms, ?2
                     FROM play_event_artist pa
                     WHERE pa.heard_artist_id = ?3",
                    (ha_guest, rev, comp_ha),
                )?;
                // Attach 2 plays to ns_a and 1 play to ns_b via spotify stream_import.
                let listener_row: i64 =
                    c.query_row("SELECT id FROM listener LIMIT 1", [], |r| r.get(0))?;
                let source_id: i64 =
                    c.query_row("SELECT id FROM source LIMIT 1", [], |r| r.get(0))?;
                let endpoint_id: i64 =
                    c.query_row("SELECT id FROM history_endpoint LIMIT 1", [], |r| r.get(0))?;
                for (idx, (ha_id, ymd, title)) in [
                    (ha_ns_a, 20260710i64, "Spotted Stream"),
                    (ha_ns_a, 20260711i64, "Spotted Stream"),
                    (ha_ns_b, 20260712i64, "Second Moss Song"),
                ]
                .into_iter()
                .enumerate()
                {
                    let at_ms = day_ms(ymd, 16);
                    let mut si_uuid = [0xD0u8; 16];
                    si_uuid[15] = u8::try_from(idx + 1).unwrap();
                    let pkey = if idx < 2 {
                        "spotify:track:test0".to_owned()
                    } else {
                        format!("spotify:track:test{idx}")
                    };
                    let si_id: i64 = match c.query_row(
                        "SELECT id FROM source_item
                         WHERE source_id = ?1 AND item_kind = 'spotify_track'
                           AND provider_key = ?2",
                        (source_id, pkey.as_str()),
                        |r| r.get(0),
                    ) {
                        Ok(id) => id,
                        Err(_) => {
                            c.execute(
                                "INSERT INTO source_item (
                                   public_uuid, source_id, item_kind, provider_key,
                                   first_seen_at_ms, rev
                                 ) VALUES (?1, ?2, 'spotify_track', ?3, ?4, ?5)",
                                (&si_uuid[..], source_id, pkey.as_str(), at_ms, rev),
                            )?;
                            c.last_insert_rowid()
                        }
                    };
                    let mut obs_uuid = [0xE0u8; 16];
                    obs_uuid[15] = u8::try_from(idx + 1).unwrap();
                    let rec_json = serde_json::json!({
                        "artist": "Moss Arcade",
                        "title": title,
                    })
                    .to_string();
                    let ext_key = format!("sp_{idx}");
                    c.execute(
                        "INSERT INTO history_observation (
                           public_uuid, endpoint_id, external_key, kind, source_item_id,
                           listener_id, captured_at_ms, received_at_ms, zone_basis,
                           played_at_ms, ingested_at_revision, record_version, record, rev
                         ) VALUES (
                           ?1, ?2, ?3, 'stream_import', ?4, ?5, ?6, ?6, 'none',
                           ?6, ?7, 1, ?8, ?7
                         )",
                        (
                            &obs_uuid[..],
                            endpoint_id,
                            ext_key.as_bytes(),
                            si_id,
                            listener_row,
                            at_ms,
                            rev,
                            rec_json,
                        ),
                    )?;
                    let obs_id = c.last_insert_rowid();
                    let mut pe_uuid = [0xF0u8; 16];
                    pe_uuid[15] = u8::try_from(idx + 1).unwrap();
                    c.execute(
                        "INSERT INTO play_event (
                           public_uuid, listener_id, source_item_id,
                           event_at_ms, time_anchor, clock_basis,
                           zone_name, zone_basis, utc_offset_minutes,
                           local_date_ymd, month_day, local_hour, local_dow, calendar_basis,
                           evidence_class, outcome, counts, count_basis,
                           play_rule_version, grouper_version, excluded, is_ours, rev
                         ) VALUES (?1, ?2, ?3, ?4, 'start', 'source_utc',
                                   'UTC', 'captured', 0, ?5, ?6, 16, 5, 'zone',
                                   'observed', 'listened', 1, 'source_verdict',
                                   1, 1, 0, 0, ?7)",
                        (
                            &pe_uuid[..],
                            listener_row,
                            si_id,
                            at_ms,
                            ymd,
                            ymd % 10_000,
                            rev,
                        ),
                    )?;
                    let pe_id = c.last_insert_rowid();
                    c.execute(
                        "INSERT INTO play_event_observation (
                           play_event_id, observation_id, role, rev
                         ) VALUES (?1, ?2, 'primary', ?3)",
                        (pe_id, obs_id, rev),
                    )?;
                    c.execute(
                        "INSERT INTO play_event_artist (
                           play_event_id, heard_artist_id, listener_id, counted,
                           local_date_ymd, event_at_ms, rev
                         ) VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6)",
                        (pe_id, ha_id, listener_row, ymd, at_ms, rev),
                    )?;
                }
                Ok(String::new())
            },
        )
        .unwrap();

    let search = |q: &str, scope: Option<HistoryScope>, limit: Option<u32>| {
        history.history_search(
            listener,
            HistorySearchParams {
                query: q.to_owned(),
                scope,
                limit,
            },
            TODAY,
        )
    };

    // 1. Validation: scope.subject -> Invalid; limit 0/21 -> Invalid; empty -> empty lists.
    assert!(matches!(
        search(
            "",
            Some(HistoryScope {
                subject: Some(HistorySubject::artist_key("x".to_owned())),
                ..HistoryScope::default()
            }),
            None
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(search("x", None, Some(0)), Err(Error::Invalid(_))));
    assert!(matches!(
        search("x", None, Some(21)),
        Err(Error::Invalid(_))
    ));
    let empty = search("   ", None, None).unwrap();
    assert!(empty.artists.is_empty() && empty.albums.is_empty() && empty.songs.is_empty());

    // 2. Accents & "&" <-> "and" & apostrophe punctuation & "artist title" query:
    let bjork = search("bjork", None, None).unwrap();
    assert_eq!(bjork.artists.len(), 1);
    assert_eq!(bjork.artists[0].name, "Björk");
    assert_eq!(bjork.artists[0].heard.plays, 3);
    assert_eq!(bjork.albums[0].name, "Café & Tea");
    assert_eq!(bjork.songs[0].title, "Don't Blink");

    let cafe_and = search("cafe and", None, None).unwrap();
    assert_eq!(cafe_and.albums.len(), 1);
    assert_eq!(cafe_and.albums[0].name, "Café & Tea");

    let artist_title = search("bjork dont", None, None).unwrap();
    assert_eq!(artist_title.songs.len(), 1);
    assert_eq!(artist_title.songs[0].title, "Don't Blink");

    // 3. Slash/dash punctuation and pure punctuation ("!!!")
    let acdc = search("ac dc", None, None).unwrap();
    assert_eq!(acdc.artists[0].name, "AC/DC");
    let acdc_song = search("ac/dc high", None, None).unwrap();
    assert_eq!(acdc_song.songs[0].title, "High-Voltage");
    let bangs = search("!!!", None, None).unwrap();
    assert_eq!(bangs.artists[0].name, "!!!");

    // 4. Leading "the" behavior: "The Pines" (2 plays) and "Pines" (1 play) share `artist_key`
    //    "pines" -> one heard_artist row ("The Pines", 3 plays); "the pines", "pines", and "the"
    //    all match it, while "the" does not match "Björk", and "the pines low" finds "Low Tide".
    let the_pines = search("the pines", None, None).unwrap();
    assert_eq!(the_pines.artists.len(), 1);
    assert_eq!(the_pines.artists[0].name, "The Pines");
    assert_eq!(the_pines.artists[0].heard.plays, 3);
    let pines_only = search("pines", None, None).unwrap();
    assert_eq!(pines_only.artists[0].name, "The Pines");
    assert_eq!(pines_only.artists[0].heard.plays, 3);
    let just_the = search("the", None, None).unwrap();
    assert!(just_the.artists.iter().any(|a| a.name == "The Pines"));
    assert!(!just_the.artists.iter().any(|a| a.name == "Björk"));
    let the_pines_low = search("the pines low", None, None).unwrap();
    assert_eq!(the_pines_low.songs.len(), 1);
    assert_eq!(the_pines_low.songs[0].title, "Low Tide");

    // 5. One-character query ("x") finds "X" and "Xanadu".
    let one_char = search("x", None, None).unwrap();
    assert!(one_char.artists.iter().any(|a| a.name == "X"));
    assert!(one_char.songs.iter().any(|s| s.title == "Xanadu"));

    // 6. Namesakes (both "Moss Arcade" library artists, ordered by plays, distinct subjects)
    //    AND Spotify stream_import songs found!
    let moss = search("moss", None, None).unwrap();
    assert_eq!(moss.artists.len(), 2);
    assert_eq!(moss.artists[0].artist_id, Some(ns_a_uuid.into()));
    assert_eq!(moss.artists[0].heard.plays, 2);
    assert_eq!(moss.artists[1].artist_id, Some(ns_b_uuid.into()));
    assert_eq!(moss.artists[1].heard.plays, 1);
    assert!(
        moss.songs
            .iter()
            .any(|s| s.title == "Spotted Stream" && s.heard.plays == 2)
    );
    assert!(
        moss.songs
            .iter()
            .any(|s| s.title == "Second Moss Song" && s.heard.plays == 1)
    );

    // 7. Guest-only unlisted artist found in history.search!
    let guest_res = search("guest velvet", None, None).unwrap();
    assert_eq!(guest_res.artists.len(), 1);
    assert_eq!(guest_res.artists[0].artist_id, Some(guest_uuid.into()));
    assert_eq!(guest_res.artists[0].heard.plays, 2);

    // 8. Unplayed library artist is absent!
    let phantom = search("unplayed phantom", None, None).unwrap();
    assert!(phantom.artists.is_empty() && phantom.albums.is_empty() && phantom.songs.is_empty());

    // 9. Merged artist & merged recording: ONE canonical row with combined plays (1 + 2 = 3).
    let merged_q = search(&p_keep.1, None, None).unwrap();
    let keep_artists: Vec<_> = merged_q
        .artists
        .iter()
        .filter(|a| a.name == p_keep.1)
        .collect();
    assert_eq!(keep_artists.len(), 1);
    assert_eq!(keep_artists[0].heard.plays, 3);
    let merged_song_q = search(&p_keep.5, None, None).unwrap();
    let keep_songs: Vec<_> = merged_song_q
        .songs
        .iter()
        .filter(|s| s.title == p_keep.5)
        .collect();
    assert_eq!(keep_songs.len(), 1);
    assert_eq!(keep_songs[0].heard.plays, 3);

    // 10. Compilation album found with `artistSubject: None`.
    let comp_q = search(&p_comp.3, None, None).unwrap();
    let comp_row = comp_q
        .albums
        .iter()
        .find(|a| a.name == p_comp.3)
        .expect("compilation album in search");
    assert_eq!(comp_row.artist_subject, None);

    // 11. Date-scoped search excludes 2025-only "Zebra Echo" in 2026 and counts 2026 plays only
    //     on merged artist while preserving all-time lifetime facts!
    let scope_2026 = HistoryScope {
        from_date: Some("2026-01-01".to_owned()),
        to_date: Some("2026-12-31".to_owned()),
        ..HistoryScope::default()
    };
    let zebra_2026 = search("zebra", Some(scope_2026.clone()), None).unwrap();
    assert!(
        zebra_2026.artists.is_empty()
            && zebra_2026.albums.is_empty()
            && zebra_2026.songs.is_empty()
    );
    let zebra_all = search("zebra", None, None).unwrap();
    assert_eq!(zebra_all.artists.len(), 1);

    let merged_2026 = search(&p_keep.1, Some(scope_2026.clone()), None).unwrap();
    let keep_2026 = merged_2026
        .artists
        .iter()
        .find(|a| a.name == p_keep.1)
        .unwrap();
    assert_eq!(keep_2026.heard.plays, 2);
    assert_eq!(keep_2026.heard.lifetime_plays, Some(3));
    assert_eq!(
        keep_2026.heard.last_played_before_scope.as_deref(),
        Some("2025-04-10")
    );

    // 12. Differential agreement against `history.artists`, `history.albums`, `history.songs`
    //     (both All time and 2026 scope) + verbatim subject round-trip on every hit!
    for scope_opt in [None, Some(scope_2026)] {
        let list_params = HeardListParams {
            scope: scope_opt.clone(),
            limit: Some(100),
            ..HeardListParams::default()
        };
        let all_artists = history
            .heard_artists(listener, list_params.clone(), TODAY)
            .unwrap();
        let all_albums = history
            .heard_albums(listener, list_params.clone(), TODAY)
            .unwrap();
        let all_songs = history.heard_songs(listener, list_params, TODAY).unwrap();
        let artist_by_subj: std::collections::HashMap<_, _> = all_artists
            .artists
            .iter()
            .map(|a| (a.subject.clone().unwrap(), a))
            .collect();
        let album_by_subj: std::collections::HashMap<_, _> = all_albums
            .albums
            .iter()
            .map(|a| (a.subject.clone().unwrap(), a))
            .collect();
        let song_by_subj: std::collections::HashMap<_, _> = all_songs
            .songs
            .iter()
            .map(|s| (s.subject.clone(), s))
            .collect();

        for q in ["a", "e", "o", "moss", "bjork", "pines", &p_keep.1] {
            let res = search(q, scope_opt.clone(), Some(20)).unwrap();
            for row in &res.artists {
                let subj = row.subject.as_ref().expect("artist subject");
                assert_eq!(
                    Some(row),
                    artist_by_subj.get(subj).copied(),
                    "artist search row diverged from history.artists for q={q:?}"
                );
                let span = history
                    .history_span(
                        listener,
                        HistorySpanParams {
                            scope: Some(HistoryScope {
                                subject: Some(subj.clone()),
                                ..scope_opt.clone().unwrap_or_default()
                            }),
                            by: SpanGranularity::Year,
                            top: None,
                            layers: None,
                        },
                        TODAY,
                    )
                    .unwrap();
                assert_eq!(span.plays, row.heard.plays);
                assert!(span.about.is_some());
            }
            for row in &res.albums {
                let subj = row.subject.as_ref().expect("album subject");
                assert_eq!(
                    Some(row),
                    album_by_subj.get(subj).copied(),
                    "album search row diverged from history.albums for q={q:?}"
                );
                let span = history
                    .history_span(
                        listener,
                        HistorySpanParams {
                            scope: Some(HistoryScope {
                                subject: Some(subj.clone()),
                                ..scope_opt.clone().unwrap_or_default()
                            }),
                            by: SpanGranularity::Year,
                            top: None,
                            layers: None,
                        },
                        TODAY,
                    )
                    .unwrap();
                assert_eq!(span.plays, row.heard.plays);
                assert!(span.about.is_some());
            }
            for row in &res.songs {
                assert_eq!(
                    Some(row),
                    song_by_subj.get(&row.subject).copied(),
                    "song search row diverged from history.songs for q={q:?}"
                );
                let span = history
                    .history_span(
                        listener,
                        HistorySpanParams {
                            scope: Some(HistoryScope {
                                subject: Some(row.subject.clone()),
                                ..scope_opt.clone().unwrap_or_default()
                            }),
                            by: SpanGranularity::Year,
                            top: None,
                            layers: None,
                        },
                        TODAY,
                    )
                    .unwrap();
                assert_eq!(span.plays, row.heard.plays);
                assert!(span.about.is_some());
            }
        }
    }
}

#[test]
fn calendar_years_leap_day_and_local_midnight_gone_quiet() {
    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    let account = rig.account;
    set_zone(library, listener, "America/New_York");

    let ny = |ymd: i64, hour: i64| {
        ritornel_domain::history::start_of_day_ms(ymd, "America/New_York").unwrap() + hour * HOUR
    };
    let mut seq = 1u64;
    let mut scrobbles = Vec::new();
    let mut push = |at: i64, artist: &str, album: &str, title: &str| {
        scrobbles.push(scrobble(at, artist, Some(album), title, seq));
        seq += 1;
    };

    // Leap-day came_back pairs:
    // - "Feb28 Short": 2024-02-28 -> 2025-02-27 (not a calendar year)
    // - "Feb28 Exact": 2024-02-28 -> 2025-02-28 (exact calendar year)
    // - "Feb29 Exact": 2024-02-29 -> 2025-02-28 (29 Feb + 1y = 28 Feb)
    // - "Feb29 Short": 2024-02-29 -> 2025-02-27 (1 day short)
    push(ny(20240228, 12), "Feb28 Short", "A1", "T1");
    push(ny(20250227, 12), "Feb28 Short", "A1", "T1");
    push(ny(20240228, 12), "Feb28 Exact", "A2", "T2");
    push(ny(20250228, 12), "Feb28 Exact", "A2", "T2");
    push(ny(20240229, 12), "Feb29 Exact", "A3", "T3");
    push(ny(20250228, 12), "Feb29 Exact", "A3", "T3");
    push(ny(20240229, 12), "Feb29 Short", "A4", "T4");
    push(ny(20250227, 12), "Feb29 Short", "A4", "T4");

    // Local-midnight gone_quiet: played 2021-11-15 in America/New_York.
    // On 2026-11-14 23:59:59 NY (already 2026-11-15 04:59:59 UTC!), server local
    // today is still 2026-11-14 -> NOT gone_quiet. One second later at
    // 2026-11-15 00:00:00 NY -> IS gone_quiet!
    push(ny(20211115, 22), "Midnight Quiet", "MQ LP", "MQ Song");

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, ny(20210101, 0), ny(20261201, 0)),
            full: false,
        })
        .unwrap();

    let y2025 = HistoryScope {
        from_date: Some("2025-01-01".into()),
        to_date: Some("2025-12-31".into()),
        ..HistoryScope::default()
    };
    let cb = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(y2025),
                filter: Some(HeardFilter::CameBack),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let mut cb_names: Vec<&str> = cb.artists.iter().map(|a| a.name.as_str()).collect();
    cb_names.sort_unstable();
    assert_eq!(cb_names, vec!["Feb28 Exact", "Feb29 Exact"]);

    let ny_midnight =
        ritornel_domain::history::start_of_day_ms(20261115, "America/New_York").unwrap();
    let just_before_midnight = Today {
        now_ms: ny_midnight - 1_000,
        year: 2026,
        month: 11,
        date: 20261114,
    };
    let at_midnight = Today {
        now_ms: ny_midnight,
        year: 2026,
        month: 11,
        date: 20261115,
    };
    let before = history
        .heard_artists(
            listener,
            HeardListParams {
                filter: Some(HeardFilter::GoneQuiet),
                ..HeardListParams::default()
            },
            just_before_midnight,
        )
        .unwrap();
    assert!(before.artists.is_empty());

    let after = history
        .heard_artists(
            listener,
            HeardListParams {
                filter: Some(HeardFilter::GoneQuiet),
                ..HeardListParams::default()
            },
            at_midnight,
        )
        .unwrap();
    assert_eq!(
        after
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Midnight Quiet"]
    );
}

#[test]
fn neighbors_looks_past_uncounted_and_excluded_differential_against_plays() {
    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    let account = rig.account;
    set_zone(library, listener, "UTC");

    let d1 = ritornel_domain::history::start_of_day_ms(20250501, "UTC").unwrap() + 10 * HOUR;
    let d2 = ritornel_domain::history::start_of_day_ms(20250502, "UTC").unwrap() + 10 * HOUR;

    // Seed plays across several sessions, then mark specific rows uncounted (`counts = 0`)
    // or excluded (`excluded = 1`) to test every look-past case:
    // Session 1 (d1):
    //   0: PrevOk (+0m)
    //   1: SkipBetweenPrev (+3m, counts=0)
    //   2: Anchor (+6m)
    //   3: ExcludedAfterAnchor (+9m, excluded=1)
    //   4: SkipAfterAnchor (+12m, counts=0)
    //   5: NextOk (+15m)
    // Session 2 (d1 + 2h):
    //   6: Anchor (+0m)
    //   7: BridgeSkip (+20m, counts=0)  -- bridges 20m + 20m (total 40m, still same session!)
    //   8: BridgedNext (+40m)
    // Session 3 (d1 + 5h):
    //   9: Anchor (+0m)
    //  10: SkipSameSide (+3m, counts=0)
    //  11: Anchor (+6m) -- nearest counted after #9 is SAME song -> NO neighbor (stop here!)
    //  12: AfterSelf (+9m) -- neighbor of #11, NOT #9!
    // Session 4 (d2):
    //  13: SkipAtEdge (+0m, counts=0)
    //  14: Anchor (+35m) -- 35m gap after SkipAtEdge -> new session, NO previous!
    //  15: SkipAtEnd (+38m, counts=0)
    //  16: AfterEdgeGap (+73m) -- 35m gap after SkipAtEnd -> new session, NO next!
    let plan: Vec<(i64, &str, &str, u8)> = vec![
        // (at_ms, title, album, flags: 0=counted, 1=uncounted, 2=excluded)
        (d1, "PrevOk", "Alb P", 0),
        (d1 + 3 * MINUTE, "SkipBetweenPrev", "Alb S", 1),
        (d1 + 6 * MINUTE, "Anchor", "Alb A", 0),
        (d1 + 9 * MINUTE, "ExcludedAfterAnchor", "Alb E", 2),
        (d1 + 12 * MINUTE, "SkipAfterAnchor", "Alb S", 1),
        (d1 + 15 * MINUTE, "NextOk", "Alb N", 0),
        (d1 + 2 * HOUR, "Anchor", "Alb A", 0),
        (d1 + 2 * HOUR + 20 * MINUTE, "BridgeSkip", "Alb S", 1),
        (d1 + 2 * HOUR + 40 * MINUTE, "BridgedNext", "Alb B", 0),
        (d1 + 5 * HOUR, "Anchor", "Alb A", 0),
        (d1 + 5 * HOUR + 3 * MINUTE, "SkipSameSide", "Alb S", 1),
        (d1 + 5 * HOUR + 6 * MINUTE, "Anchor", "Alb A", 0),
        (d1 + 5 * HOUR + 9 * MINUTE, "AfterSelf", "Alb F", 0),
        (d2, "SkipAtEdge", "Alb S", 1),
        (d2 + 35 * MINUTE, "Anchor", "Alb A", 0),
        (d2 + 38 * MINUTE, "SkipAtEnd", "Alb S", 1),
        (d2 + 73 * MINUTE, "AfterEdgeGap", "Alb G", 0),
    ];
    let scrobbles: Vec<_> = plan
        .iter()
        .enumerate()
        .map(|(i, &(at, title, album, _))| {
            scrobble(at, "Neighbor Band", Some(album), title, (i + 1) as u64)
        })
        .collect();
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, d1 - HOUR, d2 + 4 * HOUR),
            full: false,
        })
        .unwrap();

    let mutations: Vec<(i64, u8)> = plan
        .iter()
        .filter(|x| x.3 != 0)
        .map(|x| (x.0, x.3))
        .collect();
    library
        .write(
            WriteRequest {
                method: "test.mark_skips_and_exclusions",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                let c = w.connection();
                for (at, flag) in mutations {
                    if flag == 1 {
                        c.execute(
                            "UPDATE play_event SET counts = 0 WHERE event_at_ms = ?1",
                            [at],
                        )?;
                    } else {
                        c.execute(
                            "UPDATE play_event SET excluded = 1 WHERE event_at_ms = ?1",
                            [at],
                        )?;
                    }
                    c.execute(
                        "UPDATE play_event_artist SET counted = 0 WHERE event_at_ms = ?1",
                        [at],
                    )?;
                }
                Ok(String::new())
            },
        )
        .unwrap();

    let anchor_subj = HistorySubject::song_keys("neighbor band".into(), "anchor".into());

    // Reference oracle directly from `history.plays` (session boundaries come straight from
    // `history.plays`, walking past `!counts` plays while stopping at `session_start` and
    // stopping without looking further on self-transition).
    let log = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                limit: Some(500),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    let plays = &log.plays;
    assert_eq!(plays.len(), plan.len());

    for dir in [NeighborDirection::Next, NeighborDirection::Previous] {
        let mut expected: std::collections::BTreeMap<String, u64> =
            std::collections::BTreeMap::new();
        for (i, p) in plays.iter().enumerate() {
            if !p.play.counts
                || p.play.excluded
                || p.play.song_subject.as_ref() != Some(&anchor_subj)
            {
                continue;
            }
            match dir {
                NeighborDirection::Next => {
                    for next_p in &plays[i + 1..] {
                        if next_p.session_start {
                            break;
                        }
                        if !next_p.play.counts || next_p.play.excluded {
                            continue;
                        }
                        if next_p.play.song_subject.as_ref() != Some(&anchor_subj) {
                            *expected
                                .entry(next_p.play.title.clone().unwrap())
                                .or_default() += 1;
                        }
                        break;
                    }
                }
                NeighborDirection::Previous => {
                    let mut j = i;
                    while j > 0 {
                        if plays[j].session_start {
                            break;
                        }
                        j -= 1;
                        let prev_p = &plays[j];
                        if !prev_p.play.counts || prev_p.play.excluded {
                            continue;
                        }
                        if prev_p.play.song_subject.as_ref() != Some(&anchor_subj) {
                            *expected
                                .entry(prev_p.play.title.clone().unwrap())
                                .or_default() += 1;
                        }
                        break;
                    }
                }
            }
        }
        let res = history
            .history_neighbors(
                listener,
                HistoryNeighborsParams {
                    scope: HistoryScope {
                        from_date: Some("2025-05-01".into()),
                        subject: Some(anchor_subj.clone()),
                        ..HistoryScope::default()
                    },
                    direction: dir,
                    order: None,
                    limit: Some(50),
                    offset: None,
                },
                TODAY,
            )
            .unwrap();
        let actual: std::collections::BTreeMap<String, u64> = res
            .songs
            .iter()
            .map(|s| (s.title.clone(), s.transitions))
            .collect();
        assert_eq!(actual, expected, "neighbors mismatch for {dir:?}");
    }
    // Pin explicit expected sets so the oracle itself can't silently degenerate.
    let next = history
        .history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(anchor_subj.clone()),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: Some(50),
                offset: None,
            },
            TODAY,
        )
        .unwrap();
    let mut next_titles: Vec<&str> = next.songs.iter().map(|s| s.title.as_str()).collect();
    next_titles.sort_unstable();
    assert_eq!(next_titles, vec!["AfterSelf", "BridgedNext", "NextOk"]);
    assert_eq!(
        next.songs
            .iter()
            .find(|s| s.title == "AfterSelf")
            .unwrap()
            .transitions,
        1
    );

    let prev = history
        .history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(anchor_subj),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Previous,
                order: None,
                limit: Some(50),
                offset: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(
        prev.songs
            .iter()
            .map(|s| s.title.as_str())
            .collect::<Vec<_>>(),
        vec!["PrevOk"]
    );
}

#[test]
fn key_subjects_never_resolve_to_namesake_library_entities_for_artist_album_and_song() {
    use crate::invent::testing::library_drawing;

    let drawn = library_drawing(3);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();

    // Pick a library artist, release group, and recording from the seeded catalog.
    let (
        lib_artist_uuid,
        lib_artist_name,
        lib_group_uuid,
        lib_album_title,
        lib_rec_uuid,
        lib_song_title,
    ): (
        ritornel_contract::ArtistId,
        String,
        ritornel_contract::ReleaseGroupId,
        String,
        RecordingId,
        String,
    ) = library
        .read(|c| {
            Ok(c.query_row(
                "SELECT a.public_uuid, a.display_name, rg.public_uuid, rel.display_title,
                        rec.public_uuid, rec.display_title
                 FROM track t
                 JOIN recording rec ON rec.id = t.recording_id
                 JOIN release rel ON rel.id = t.release_id
                 JOIN release_group rg ON rg.id = rel.release_group_id
                 JOIN artist_credit_name acn ON acn.artist_credit_id = rel.display_artist_credit_id
                 JOIN artist a ON a.id = acn.artist_id
                 WHERE acn.position = 0
                 ORDER BY rec.id LIMIT 1",
                [],
                |row| {
                    Ok((
                        Id::from_bytes(row.get(0)?).into(),
                        row.get(1)?,
                        Id::from_bytes(row.get(2)?).into(),
                        row.get(3)?,
                        Id::from_bytes(row.get(4)?).into(),
                        row.get(5)?,
                    ))
                },
            )?)
        })
        .unwrap();
    let akey = ritornel_domain::normalize::artist_key(&lib_artist_name);
    let alb_key = ritornel_domain::normalize::album_key(&lib_album_title);
    let song_key = ritornel_domain::normalize::title_key(&lib_song_title);

    let t1 = NOW - 5 * DAY;
    let t2 = NOW - 4 * DAY;
    let t3 = NOW - 3 * DAY;

    // Two bound plays of the library artist/album/recording ONLY (no unlinked namesake yet).
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![
                    scrobble(
                        t1,
                        &lib_artist_name,
                        Some(&lib_album_title),
                        &lib_song_title,
                        1,
                    ),
                    scrobble(
                        t2,
                        &lib_artist_name,
                        Some(&lib_album_title),
                        &lib_song_title,
                        2,
                    ),
                ],
                t1 - DAY,
                NOW,
            ),
            full: false,
        })
        .unwrap();

    // Before any unlinked heard row exists, key subjects MUST return empty and `about: None`
    // (never falling back to the namesake library artist, release group, or recording).
    let artist_key_subj = HistorySubject::artist_key(akey.clone());
    let album_key_subj = HistorySubject::album_keys(akey.clone(), alb_key.clone());
    let song_key_subj = HistorySubject::song_keys(akey.clone(), song_key.clone());
    for subj in [&artist_key_subj, &album_key_subj, &song_key_subj] {
        let sp = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(HistoryScope {
                        subject: Some(subj.clone()),
                        ..HistoryScope::default()
                    }),
                    by: SpanGranularity::Year,
                    top: None,
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(
            sp.plays, 0,
            "key subject must not match library entity: {subj:?}"
        );
        assert_eq!(sp.about, None, "key subject about must be None: {subj:?}");
    }

    // Now add 1 unbound play under an unlinked namesake heard_artist + heard_album + song.
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![scrobble(
                    t3,
                    "Temp Namesake Artist",
                    Some("Temp Namesake Album"),
                    &lib_song_title,
                    3,
                )],
                t3 - DAY,
                NOW,
            ),
            full: false,
        })
        .unwrap();

    let akey_c = akey.clone();
    let alb_key_c = alb_key.clone();
    let aname_c = lib_artist_name.clone();
    let alb_name_c = lib_album_title.clone();
    library
        .write(
            WriteRequest {
                method: "test.unlinked_namesake_all_three",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                let c = w.connection();
                c.execute(
                    "UPDATE heard_artist
                     SET name_key = ?1, name = ?2, artist_id = NULL, library_artist_id = NULL
                     WHERE name = 'Temp Namesake Artist'",
                    (akey_c.as_str(), aname_c.as_str()),
                )?;
                c.execute(
                    "UPDATE heard_album
                     SET name_key = ?1, name = ?2, release_group_id = NULL, library_group_id = NULL
                     WHERE name = 'Temp Namesake Album'",
                    (alb_key_c.as_str(), alb_name_c.as_str()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Key subjects now resolve strictly to the 1 unlinked play, while ID subjects resolve
    // strictly to the 2 bound library plays — across artist, album, and song!
    let pairs = [
        (artist_key_subj, HistorySubject::artist_id(lib_artist_uuid)),
        (album_key_subj, HistorySubject::album_group(lib_group_uuid)),
        (song_key_subj, HistorySubject::song_recording(lib_rec_uuid)),
    ];
    for (k_subj, id_subj) in pairs {
        let sp_k = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(HistoryScope {
                        subject: Some(k_subj.clone()),
                        ..HistoryScope::default()
                    }),
                    by: SpanGranularity::Year,
                    top: None,
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        let sp_id = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(HistoryScope {
                        subject: Some(id_subj.clone()),
                        ..HistoryScope::default()
                    }),
                    by: SpanGranularity::Year,
                    top: None,
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(
            sp_k.plays, 1,
            "key subject should match only unlinked play: {k_subj:?}"
        );
        assert_eq!(
            sp_id.plays, 2,
            "ID subject should match only library plays: {id_subj:?}"
        );
        assert_eq!(
            sp_k.about.as_ref().and_then(|a| a.subject.as_ref()),
            Some(&k_subj)
        );
        assert_eq!(
            sp_id.about.as_ref().and_then(|a| a.subject.as_ref()),
            Some(&id_subj)
        );
    }
}

#[test]
fn session_boundary_exact_gaps_29_59_30_00_and_30_01() {
    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    let account = rig.account;
    set_zone(library, listener, "UTC");

    // Four plays with no duration (start-to-start gap):
    // p0 at t0
    // p1 at t0 + 29m59s (1_799_000 ms) -> same session (session_start = false)
    // p2 at p1 + 30m00s (1_800_000 ms) -> new session (session_start = true)
    // p3 at p2 + 30m01s (1_801_000 ms) -> new session (session_start = true)
    let t0 = ritornel_domain::history::start_of_day_ms(20250701, "UTC").unwrap() + 12 * HOUR;
    let t1 = t0 + 29 * MINUTE + 59_000;
    let t2 = t1 + 30 * MINUTE;
    let t3 = t2 + 30 * MINUTE + 1_000;
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![
                    scrobble(t0, "Gap Band", Some("Gap LP"), "One", 1),
                    scrobble(t1, "Gap Band", Some("Gap LP"), "Two", 2),
                    scrobble(t2, "Gap Band", Some("Gap LP"), "Three", 3),
                    scrobble(t3, "Gap Band", Some("Gap LP"), "Four", 4),
                ],
                t0 - HOUR,
                t3 + HOUR,
            ),
            full: false,
        })
        .unwrap();

    let log = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                limit: Some(10),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    let starts: Vec<bool> = log.plays.iter().map(|p| p.session_start).collect();
    assert_eq!(starts, vec![true, false, true, true]);

    let sessions = history
        .history_sessions(listener, HistorySessionsParams::default(), TODAY)
        .unwrap();
    let counts: Vec<Option<u64>> = sessions.sessions.iter().map(|s| s.play_count).collect();
    assert_eq!(counts, vec![Some(2), Some(1), Some(1)]);
}

#[test]
fn span_day_hour_first_last_instants_dst_guards_and_differential() {
    use crate::invent::testing::library_drawing;
    use ritornel_contract::{SpanLayers, Weekday};

    let drawn = library_drawing(3);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "America/New_York");
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();

    // Pick two distinct library artists and one track each from the seeded catalog.
    let seeded: Vec<(ritornel_contract::ArtistId, String, String, String)> = library
        .read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT a.public_uuid, a.display_name, rel.display_title, r.display_title \
                 FROM track t \
                 JOIN recording r ON r.id = t.recording_id \
                 JOIN release rel ON rel.id = t.release_id \
                 JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id \
                   AND acn.position = 0 \
                 JOIN artist a ON a.id = acn.artist_id \
                 GROUP BY a.id \
                 ORDER BY a.id \
                 LIMIT 2",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                out.push((
                    Id::from_bytes(row.get::<_, [u8; 16]>(0)?).into(),
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                ));
            }
            Ok(out)
        })
        .unwrap();
    assert!(seeded.len() >= 2);
    let (a_main, main_name, main_album, main_title) = seeded[0].clone();
    let (_a_guest, guest_name, guest_album, guest_title) = seeded[1].clone();

    // Helper: epoch ms from (YYYYMMDD, HH, MM) in UTC.
    let utc_ms = |ymd: i64, hh: i64, mm: i64| -> i64 {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hh * HOUR + mm * MINUTE
    };

    // 1. Earlier-year cohort setup:
    //    - main_artist first heard in 2023 (bound play)
    //    - streamed-only artist "Stream Cohort" first heard in 2024
    //    - guest_artist first heard in 2024, then solo in 2025
    //    - compilation album play in 2025
    let t_2023 = utc_ms(20230615, 15, 0); // 2023-06-15 11:00 EDT
    let t_2024_stream = utc_ms(20240410, 16, 30); // 2024-04-10 12:30 EDT
    let t_2024_guest = utc_ms(20240505, 18, 0); // 2024-05-05 14:00 EDT

    // 2. 2025-03-09: America/New_York 23-hour spring-forward DST day
    //    01:30 EST = 06:30 UTC (hour 01), 02:xx skipped, 03:15 EDT = 07:15 UTC (hour 03).
    let t_dst_spring_1 = utc_ms(20250309, 6, 30);
    let t_dst_spring_2 = utc_ms(20250309, 7, 15);
    let t_dst_spring_3 = utc_ms(20250309, 7, 45);
    let t_mar_other = utc_ms(20250314, 14, 10); // 10:10 EDT
    let t_mar_late = utc_ms(20250314, 23, 50); // 19:50 EDT

    // 3. 2025-11-02: America/New_York 25-hour fall-back DST day
    //    01:10 EDT (UTC-4) = 05:10 UTC (hour 01, first occurrence)
    //    01:50 EST (UTC-5) = 06:50 UTC (hour 01, second occurrence)
    //    Both share local_hour = 1 and fold into 2025-11-02T01 with exact min/max instants.
    let t_dst_fall_edt = utc_ms(20251102, 5, 10);
    let t_dst_fall_est = utc_ms(20251102, 6, 50);
    let t_dst_fall_afternoon = utc_ms(20251102, 19, 20); // 14:20 EST

    // 4. Future-dated play (after TODAY = 2026-09-01) and undated play:
    let t_future = utc_ms(20270101, 12, 0);

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![
                    scrobble(t_2023, &main_name, Some(&main_album), &main_title, 1),
                    scrobble(
                        t_2024_stream,
                        "Stream Cohort",
                        Some("Stream LP"),
                        "Drift",
                        2,
                    ),
                    scrobble(
                        t_2024_guest,
                        &guest_name,
                        Some(&guest_album),
                        &guest_title,
                        3,
                    ),
                    scrobble(
                        t_dst_spring_1,
                        &main_name,
                        Some(&main_album),
                        &main_title,
                        4,
                    ),
                    scrobble(
                        t_dst_spring_2,
                        "Stream Cohort",
                        Some("Stream LP"),
                        "Drift",
                        5,
                    ),
                    scrobble(
                        t_dst_spring_3,
                        "Various Artists",
                        Some("Autumn Comp"),
                        "Comp Track",
                        6,
                    ),
                    scrobble(
                        t_mar_other,
                        &guest_name,
                        Some(&guest_album),
                        &guest_title,
                        7,
                    ),
                    scrobble(t_mar_late, "Brand New 2025", Some("Debut EP"), "Spark", 8),
                    scrobble(
                        t_dst_fall_edt,
                        &main_name,
                        Some(&main_album),
                        &main_title,
                        9,
                    ),
                    scrobble(
                        t_dst_fall_est,
                        "Stream Cohort",
                        Some("Stream LP"),
                        "Second Pass",
                        10,
                    ),
                    scrobble(
                        t_dst_fall_afternoon,
                        "Brand New 2025",
                        Some("Debut EP"),
                        "Spark",
                        11,
                    ),
                    scrobble(t_future, "Future Ghost", Some("Tomorrow LP"), "Ahead", 12),
                ],
                t_2023 - HOUR,
                t_future + HOUR,
            ),
            full: false,
        })
        .unwrap();
    history.match_library().unwrap();

    // Add a multi-artist duet play in 2025-03-14 (hour 10) where guest_artist is
    // primary and main_artist is guest, plus an undated play and a zoneless play.
    let t_zoneless = utc_ms(20250312, 12, 0);
    library
        .write(
            WriteRequest {
                method: "test.span_setup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let conn = write.connection();
                let rev = write.rev();
                let listener_key: i64 =
                    conn.query_row("SELECT id FROM listener LIMIT 1", [], |r| r.get(0))?;
                let main_ha_id: i64 = conn.query_row(
                    "SELECT id FROM heard_artist WHERE coalesce(artist_id, library_artist_id) = \
                     (SELECT id FROM artist WHERE public_uuid = ?1) LIMIT 1",
                    [a_main.as_bytes()],
                    |r| r.get(0),
                )?;
                let mar_other_pe_id: i64 = conn.query_row(
                    "SELECT id FROM play_event WHERE listener_id = ?1 AND event_at_ms = ?2 LIMIT 1",
                    (listener_key, t_mar_other),
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT OR IGNORE INTO play_event_artist \
                     (play_event_id, heard_artist_id, listener_id, counted, local_date_ymd, \
                      event_at_ms, rev) \
                     VALUES (?1, ?2, ?3, 1, 20250314, ?4, ?5)",
                    (mar_other_pe_id, main_ha_id, listener_key, t_mar_other, rev),
                )?;
                conn.execute(
                    "INSERT INTO play_event \
                     (public_uuid, listener_id, event_at_ms, local_date_ymd, local_hour, \
                      local_dow, clock_basis, time_anchor, zone_basis, calendar_basis, \
                      evidence_class, outcome, counts, count_basis, play_rule_version, \
                      grouper_version, excluded, is_ours, rev) \
                     VALUES (?1, ?2, ?3, NULL, NULL, NULL, 'source_utc', 'start', 'none', 'none', \
                             'observed', 'listened', 1, 'source_verdict', 2, 7, 0, 1, ?4)",
                    ([0x91u8; 16], listener_key, t_zoneless, rev),
                )?;
                conn.execute(
                    "INSERT INTO play_event \
                     (public_uuid, listener_id, event_at_ms, local_date_ymd, local_hour, \
                      local_dow, clock_basis, time_anchor, zone_basis, calendar_basis, \
                      evidence_class, outcome, counts, count_basis, play_rule_version, \
                      grouper_version, excluded, is_ours, rev) \
                     VALUES (?1, ?2, NULL, NULL, NULL, NULL, 'none', 'none', 'none', 'none', \
                             'observed', 'listened', 1, 'source_verdict', 2, 7, 0, 1, ?3)",
                    ([0x92u8; 16], listener_key, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // --- 1. Request-only guards ---
    // day_hour without dates or with only one bound -> Invalid
    for bad_scope in [
        None,
        Some(HistoryScope {
            from_date: Some("2025-03-01".into()),
            ..HistoryScope::default()
        }),
        Some(HistoryScope {
            to_date: Some("2025-03-31".into()),
            ..HistoryScope::default()
        }),
        // 65 inclusive calendar days (even on an empty range!) -> Invalid
        Some(HistoryScope {
            from_date: Some("2020-01-01".into()),
            to_date: Some("2020-03-05".into()),
            ..HistoryScope::default()
        }),
    ] {
        let err = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: bad_scope,
                    by: SpanGranularity::DayHour,
                    top: None,
                    layers: None,
                },
                TODAY,
            )
            .unwrap_err();
        assert!(matches!(err, crate::Error::Invalid(_)), "{err:?}");
    }
    // 64 inclusive calendar days -> Ok
    history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2020-01-01".into()),
                    to_date: Some("2020-03-04".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::DayHour,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    // `top` on day_hour: 3 days (72 > 64) -> Invalid; 2 days (48 <= 64) -> Ok
    let err_top3 = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-03-09".into()),
                    to_date: Some("2025-03-11".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::DayHour,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Artists,
                    limit: Some(2),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap_err();
    assert!(matches!(err_top3, crate::Error::Invalid(_)));
    history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-03-09".into()),
                    to_date: Some("2025-03-10".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::DayHour,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Artists,
                    limit: Some(2),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    // seriesBy: day_hour guards (65 -> Invalid, 64 -> Ok)
    let err_series65 = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-03-01".into()),
                    to_date: Some("2025-05-04".into()),
                    ..HistoryScope::default()
                }),
                series_by: Some(SpanGranularity::DayHour),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap_err();
    assert!(matches!(err_series65, crate::Error::Invalid(_)));
    history
        .heard_artists(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-03-01".into()),
                    to_date: Some("2025-05-03".into()),
                    ..HistoryScope::default()
                }),
                series_by: Some(SpanGranularity::DayHour),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    // layers + scope.subject -> Invalid
    let err_layers_subj = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_id(a_main)),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: None,
                layers: Some(SpanLayers::ArtistFirstPlayedYear),
            },
            TODAY,
        )
        .unwrap_err();
    assert!(matches!(err_layers_subj, crate::Error::Invalid(_)));
    // Confirm full year by day (365/366 days, no `top`) is allowed.
    let year_day_plain = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-01-01".into()),
                    to_date: Some("2025-12-31".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Day,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(year_day_plain.plays, 8);
    assert_eq!(year_day_plain.days, 3);

    // --- 2. DST spring-forward (23h) and fall-back (25h) checks ---
    let mar_dh = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-03-01".into()),
                    to_date: Some("2025-03-31".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::DayHour,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let mar_periods: Vec<&str> = mar_dh.buckets.iter().map(|b| b.period.as_str()).collect();
    assert_eq!(
        mar_periods,
        vec![
            "2025-03-09T01",
            "2025-03-09T03",
            "2025-03-14T10",
            "2025-03-14T19"
        ],
        "2025-03-09T02 skipped on spring-forward day; zoneless/undated/future excluded"
    );
    assert_eq!(
        mar_dh.days, 2,
        "HistorySpan.days counts distinct calendar days"
    );
    assert_eq!(mar_dh.buckets[0].days, 1);
    assert_eq!(mar_dh.buckets[0].first_played_at_ms, Some(t_dst_spring_1));
    assert_eq!(mar_dh.buckets[0].last_played_at_ms, Some(t_dst_spring_1));
    assert_eq!(mar_dh.buckets[1].plays, 2);
    assert_eq!(mar_dh.buckets[1].first_played_at_ms, Some(t_dst_spring_2));
    assert_eq!(mar_dh.buckets[1].last_played_at_ms, Some(t_dst_spring_3));

    let nov_dh = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-11-01".into()),
                    to_date: Some("2025-11-30".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::DayHour,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(nov_dh.buckets.len(), 2);
    assert_eq!(nov_dh.buckets[0].period, "2025-11-02T01");
    assert_eq!(
        nov_dh.buckets[0].plays, 2,
        "both EDT and EST 01:xx fold into T01"
    );
    assert_eq!(nov_dh.buckets[0].first_played_at_ms, Some(t_dst_fall_edt));
    assert_eq!(nov_dh.buckets[0].last_played_at_ms, Some(t_dst_fall_est));
    assert_eq!(nov_dh.buckets[1].period, "2025-11-02T14");
    assert_eq!(
        nov_dh.buckets[1].first_played_at_ms,
        Some(t_dst_fall_afternoon)
    );
    assert_eq!(nov_dh.days, 1);

    // --- 3. Differential: day_hour summed back up == by: day ---
    let check_day_hour_matches_day = |scope: HistoryScope, layers: Option<SpanLayers>| {
        let day = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(scope.clone()),
                    by: SpanGranularity::Day,
                    top: None,
                    layers,
                },
                TODAY,
            )
            .unwrap();
        let dh = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(scope),
                    by: SpanGranularity::DayHour,
                    top: None,
                    layers,
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(dh.plays, day.plays);
        assert_eq!(dh.days, day.days);
        assert_eq!(dh.first_played_date, day.first_played_date);
        assert_eq!(dh.last_played_date, day.last_played_date);
        assert_eq!(dh.undated, day.undated);
        assert_eq!(dh.series, day.series);

        let mut grouped: std::collections::BTreeMap<
            String,
            (u64, i64, i64, std::collections::BTreeMap<u32, u64>),
        > = std::collections::BTreeMap::new();
        for b in &dh.buckets {
            assert_eq!(b.days, 1);
            let day_key = b.period[..10].to_owned();
            let first = b.first_played_at_ms.expect("firstPlayedAtMs present");
            let last = b.last_played_at_ms.expect("lastPlayedAtMs present");
            assert!(first <= last);
            let e = grouped
                .entry(day_key)
                .or_insert((0, i64::MAX, i64::MIN, Default::default()));
            e.0 += b.plays;
            e.1 = e.1.min(first);
            e.2 = e.2.max(last);
            for l in &b.layers {
                *e.3.entry(l.series).or_default() += l.plays;
            }
        }
        assert_eq!(grouped.len(), day.buckets.len());
        for (d, (period, (plays, first, last, layers_map))) in day.buckets.iter().zip(grouped) {
            assert_eq!(d.period, period);
            assert_eq!(d.plays, plays);
            assert_eq!(d.first_played_at_ms, Some(first));
            assert_eq!(d.last_played_at_ms, Some(last));
            let expected_layers: Vec<(u32, u64)> = layers_map.into_iter().collect();
            let actual_layers: Vec<(u32, u64)> =
                d.layers.iter().map(|l| (l.series, l.plays)).collect();
            assert_eq!(actual_layers, expected_layers);
        }
    };

    let mar = HistoryScope {
        from_date: Some("2025-03-01".into()),
        to_date: Some("2025-03-31".into()),
        ..HistoryScope::default()
    };
    check_day_hour_matches_day(mar.clone(), None);
    check_day_hour_matches_day(mar.clone(), Some(SpanLayers::ArtistFirstPlayedYear));
    check_day_hour_matches_day(
        HistoryScope {
            subject: Some(HistorySubject::artist_id(a_main)),
            ..mar.clone()
        },
        Some(SpanLayers::Albums),
    );
    check_day_hour_matches_day(
        HistoryScope {
            subject: Some(HistorySubject::artist_key("stream cohort".into())),
            ..mar.clone()
        },
        None,
    );
    check_day_hour_matches_day(
        HistoryScope {
            time_of_week: Some(TimeOfWeek {
                weekdays: Some(vec![Weekday::Sunday]),
                from_hour: None,
                to_hour: None,
            }),
            ..mar.clone()
        },
        Some(SpanLayers::ArtistFirstPlayedYear),
    );

    // --- 4. Differential: firstPlayedAtMs / lastPlayedAtMs vs history.plays ---
    let mar_day = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(mar.clone()),
                by: SpanGranularity::Day,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let mar_plays = history
        .history_plays(
            listener,
            HistoryPlaysParams {
                scope: Some(mar.clone()),
                limit: Some(500),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        )
        .unwrap();
    let mut plays_by_day: std::collections::BTreeMap<String, (i64, i64)> = Default::default();
    for p in &mar_plays.plays {
        if !p.play.counts || p.play.excluded {
            continue;
        }
        let (Some(d), Some(ms)) = (p.play.local_date, p.play.at_ms) else {
            continue;
        };
        let key = format!("{:04}-{:02}-{:02}", d / 10_000, (d / 100) % 100, d % 100);
        let e = plays_by_day.entry(key).or_insert((i64::MAX, i64::MIN));
        e.0 = e.0.min(ms);
        e.1 = e.1.max(ms);
    }
    for b in &mar_day.buckets {
        let (first, last) = plays_by_day[&b.period];
        assert_eq!(b.first_played_at_ms, Some(first));
        assert_eq!(b.last_played_at_ms, Some(last));
    }

    // --- 5. Differential: monthly cohort counts vs history.stream ---
    // Compares cohort years, monthly totals, and per-month cohort counts only
    // (leading artists per cohort live only on legacy `history.stream`).
    let stream = history.history_stream(listener, TODAY).unwrap();
    let all_month_cohorts = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Month,
                top: None,
                layers: Some(SpanLayers::ArtistFirstPlayedYear),
            },
            TODAY,
        )
        .unwrap();
    // Every cohort series has no subject/art and ascending year order.
    let cohort_years: Vec<i32> = all_month_cohorts
        .series
        .iter()
        .map(|s| {
            assert!(s.subject.is_none());
            assert!(s.image_id.is_none());
            assert!(s.dominant_color.is_none());
            s.name.parse::<i32>().unwrap()
        })
        .collect();
    let stream_years: Vec<i32> = stream.layers.iter().map(|l| l.year).collect();
    assert_eq!(cohort_years, stream_years);
    // Undated/zoneless/future plays still counted in all-time span totals.
    assert_eq!(all_month_cohorts.undated, 3);
    // Reconstruct (YYYY-MM, cohort_year) -> plays from stream and compare to span.
    let from_ym = stream.from_month.as_deref().unwrap();
    let fy: i32 = from_ym[..4].parse().unwrap();
    let fm: i32 = from_ym[5..7].parse().unwrap();
    let mut stream_cells: std::collections::BTreeMap<(String, i32), u64> = Default::default();
    for layer in &stream.layers {
        for (i, &n) in layer.plays.iter().enumerate() {
            if n == 0 {
                continue;
            }
            let m0 = fy * 12 + (fm - 1) + i as i32;
            let ym = format!("{:04}-{:02}", m0.div_euclid(12), m0.rem_euclid(12) + 1);
            stream_cells.insert((ym, layer.year), n);
        }
    }
    let mut span_cells: std::collections::BTreeMap<(String, i32), u64> = Default::default();
    for b in &all_month_cohorts.buckets {
        let sum_layers: u64 = b.layers.iter().map(|l| l.plays).sum();
        assert_eq!(sum_layers, b.plays);
        for l in &b.layers {
            let y = cohort_years[l.series as usize];
            span_cells.insert((b.period.clone(), y), l.plays);
        }
    }
    assert_eq!(span_cells, stream_cells);

    // Also verify dated year-by-day cohorts summed by month match history.stream
    // over 2025, AND verify `timeOfWeek` preserves all-time cohort years (main_artist
    // stays in 2023 cohort even when filtered to 2025 Sundays!).
    let y2025_day_cohorts = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-01-01".into()),
                    to_date: Some("2025-12-31".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Day,
                top: None,
                layers: Some(SpanLayers::ArtistFirstPlayedYear),
            },
            TODAY,
        )
        .unwrap();
    let y2025_years: Vec<i32> = y2025_day_cohorts
        .series
        .iter()
        .map(|s| s.name.parse::<i32>().unwrap())
        .collect();
    let mut y2025_cells: std::collections::BTreeMap<(String, i32), u64> = Default::default();
    for b in &y2025_day_cohorts.buckets {
        assert_eq!(b.layers.iter().map(|l| l.plays).sum::<u64>(), b.plays);
        let ym = b.period[..7].to_owned();
        for l in &b.layers {
            *y2025_cells
                .entry((ym.clone(), y2025_years[l.series as usize]))
                .or_default() += l.plays;
        }
    }
    let stream_2025: std::collections::BTreeMap<(String, i32), u64> = stream_cells
        .into_iter()
        .filter(|((ym, _), _)| ym.starts_with("2025-"))
        .collect();
    assert_eq!(y2025_cells, stream_2025);

    // Combined `layers: artist_first_played_year` + `top.kind: songs` on 2 days works too.
    let mar_top_songs_cohorts = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-03-09".into()),
                    to_date: Some("2025-03-10".into()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::DayHour,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Songs,
                    limit: Some(2),
                }),
                layers: Some(SpanLayers::ArtistFirstPlayedYear),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(mar_top_songs_cohorts.buckets.len(), 2);
    for b in &mar_top_songs_cohorts.buckets {
        assert!(b.top.as_ref().is_some_and(|t| !t.is_empty()));
        assert_eq!(b.layers.iter().map(|l| l.plays).sum::<u64>(), b.plays);
    }
}

#[test]
fn history_search_exact_first_totals_invalidation_concurrency_and_capture() {
    use crate::invent::testing::library_drawing;
    use ritornel_domain::history::PlayRule;
    use ritornel_history::{LISTEN_RECORD_VERSION, ListenRecord, SendStamps};

    let drawn = library_drawing(12);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();

    // Pick 3 invented library tracks with covers (whose `image.dominant_color`
    // is seeded below) for artwork/colour parity, merge, rename, and unbound
    // capture tests.
    type SeedTrackRow = (i64, String, i64, [u8; 16], i64, String, [u8; 16], [u8; 16]);
    let lib_tracks: Vec<SeedTrackRow> = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT a.id, a.display_name, rg.id, rg.public_uuid, rec.id, rec.display_title,
                        t.public_uuid, si.public_uuid
                 FROM release r
                 JOIN release_group rg ON rg.id = r.release_group_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id = r.display_artist_credit_id AND acn.position = 0
                 JOIN artist a ON a.id = acn.artist_id
                 JOIN track t ON t.release_id = r.id
                 JOIN recording rec ON rec.id = t.recording_id
                 JOIN placement p ON p.track_id = t.id
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE r.listed = 1 AND r.display_image_id IS NOT NULL
                 GROUP BY a.id
                 ORDER BY a.id
                 LIMIT 3",
            )?;
            let out = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                })?
                .collect::<Result<_, _>>()?;
            Ok(out)
        })
        .unwrap();
    assert_eq!(lib_tracks.len(), 3);
    let (a0_id, ref a0_name, _, _, rec0_id, ref rec0_title, _, _) = lib_tracks[0];
    let (a1_id, ref a1_name, _, _, rec1_id, ref rec1_title, _, _) = lib_tracks[1];
    let (_, _, _, _, _, ref cap_title, cap_track_uuid, cap_item_uuid) = lib_tracks[2];

    let day_ms = |ymd: i64, hour: i64| {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hour * HOUR
    };
    let mut scrobbles = Vec::new();
    let mut seq = 1u64;
    let mut add = |ymd: i64, hour: i64, artist: &str, album: Option<&str>, title: &str| {
        scrobbles.push(scrobble(day_ms(ymd, hour), artist, album, title, seq));
        seq += 1;
    };

    // Exact-match-first fixtures: less-played exact match vs more-played prefix match in each kind.
    // Artists: "A" (2 plays) vs "Arcade Fire" (8 plays)
    for i in 0..8 {
        add(20260201 + i, 12, "Arcade Fire", Some("Suburbs"), "Ready");
    }
    for i in 0..2 {
        add(20260220 + i, 12, "A", Some("Hi-Fi"), "Nothing");
    }
    // Albums: "Night" (2 plays) vs "Night Drives" (7 plays) under same artist "Moss"
    for i in 0..7 {
        add(20260301 + i, 12, "Moss", Some("Night Drives"), "Low Tide");
    }
    for i in 0..2 {
        add(20260315 + i, 12, "Moss", Some("Night"), "Low");
    }
    // Library tracks 0 & 1 (with `invent`-populated dominant_color)
    add(20260401, 10, a0_name, None, rec0_title);
    add(20260402, 10, a1_name, None, rec1_title);

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, day_ms(20260101, 0), NOW),
            full: false,
        })
        .unwrap();

    // Real Spotify `stream_import` via `apply_streams`
    let sp_start = day_ms(20260501, 15);
    history
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x66; 16]),
            vec![ritornel_contract::SpotifyStream {
                ended_at_ms: sp_start + 180_000,
                played_ms: 180_000,
                track_uri: "spotify:track:cp4real01".to_owned(),
                title: "Spotify Horizon".to_owned(),
                artist: "Solar Drift".to_owned(),
                album: Some("Orbit EP".to_owned()),
                reason_start: Some("trackdone".to_owned()),
                reason_end: Some("trackdone".to_owned()),
                shuffle: Some(false),
                skipped: Some(false),
                offline: Some(false),
                offline_timestamp: None,
                incognito: Some(false),
                platform: Some(ritornel_contract::Platform::Mac),
                hardware_kind: Some(ritornel_contract::HardwareKind::Computer),
                via: Some(ritornel_contract::PlayedVia::App),
            }],
            "test".to_owned(),
        )
        .unwrap();

    // Real unbound `capture` via `ingest_listen` (after unbinding track 2's source item)
    let cap_item_id = Id::from_bytes(cap_item_uuid);
    let cap_track_id = Id::from_bytes(cap_track_uuid);
    let server_id: Id = library
        .read(|c| {
            let b: [u8; 16] =
                c.query_row("SELECT public_uuid FROM server LIMIT 1", [], |r| r.get(0))?;
            Ok(Id::from_bytes(b))
        })
        .unwrap();
    library
        .write(
            WriteRequest {
                method: "test.unbind_capture_item",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::STATS),
            move |write| {
                write.connection().execute(
                    "DELETE FROM placement WHERE source_item_id = (
                       SELECT id FROM source_item WHERE public_uuid = ?1)",
                    [cap_item_id.as_bytes().as_slice()],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let cap_boot = Id::from_bytes([0x67; 16]);
    let cap_start = day_ms(20260505, 16);
    let cap_rec = ListenRecord {
        record_version: LISTEN_RECORD_VERSION,
        observation_id: Id::from_bytes([0x68; 16]).into(),
        listener_id: listener.into(),
        actor_session_id: None,
        played_on_server_id: server_id.into(),
        track_id: cap_track_id.into(),
        audio_asset_id: Id::from_bytes([0x69; 16]).into(),
        copy_kind: "master".into(),
        player_id: None,
        hardware_kind: None,
        via: None,
        source_item_id: cap_item_id.into(),
        source_revision_number: 1,
        started_at_ms: cap_start,
        zone_name: Some("UTC".into()),
        started_mono_ms: 10_000,
        boot_id: cap_boot.into(),
        start_reason: "user_pick".into(),
        continues_observation_id: None,
        start_position_ms: 0,
        track_duration_ms: 180_000,
        played_ms: 180_000,
        heard_ranges: vec![[0, 180_000]],
        heard_ranges_approximate: false,
        max_position_ms: 180_000,
        seek_count: 0,
        pause_count: 0,
        end_position_ms: 180_000,
        end_reason: "finished".into(),
        ended_at_ms: cap_start + 180_000,
        handoff_mono_ms: None,
        ended_mono_ms: Some(190_000),
        context_kind: "album".into(),
        context_id: None,
        shuffle: false,
        output_name: None,
        platform: None,
    };
    history
        .ingest_listen(
            &cap_rec,
            SendStamps {
                sent_at_ms: cap_start + 190_000,
                sent_mono_ms: 200_000,
                sent_boot: cap_boot,
            },
            None,
        )
        .unwrap();

    // 1. Concurrent first searches on a fresh index build it EXACTLY once!
    let builds_before = library.search_cache().build_count();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let (r_t1, r_t2) = std::thread::scope(|s| {
        let b1 = std::sync::Arc::clone(&barrier);
        let b2 = std::sync::Arc::clone(&barrier);
        let h1 = s.spawn(move || {
            b1.wait();
            library
                .history()
                .history_search(
                    listener,
                    HistorySearchParams {
                        query: "a".to_owned(),
                        scope: None,
                        limit: Some(5),
                    },
                    TODAY,
                )
                .unwrap()
        });
        let h2 = s.spawn(move || {
            b2.wait();
            library
                .history()
                .history_search(
                    listener,
                    HistorySearchParams {
                        query: "a".to_owned(),
                        scope: None,
                        limit: Some(5),
                    },
                    TODAY,
                )
                .unwrap()
        });
        (h1.join().unwrap(), h2.join().unwrap())
    });
    assert_eq!(r_t1, r_t2);
    assert_eq!(
        library.search_cache().build_count() - builds_before,
        1,
        "two concurrent first searches must build the index exactly once"
    );

    let search = |q: &str, scope: Option<HistoryScope>, limit: u32| {
        history
            .history_search(
                listener,
                HistorySearchParams {
                    query: q.to_owned(),
                    scope,
                    limit: Some(limit),
                },
                TODAY,
            )
            .unwrap()
    };

    // 2. Exact-match-first at `limit: 1` in each kind (all-time AND scoped) + exact `totals`!
    let scope_2026 = Some(HistoryScope {
        from_date: Some("2026-01-01".to_owned()),
        to_date: Some("2026-12-31".to_owned()),
        ..HistoryScope::default()
    });
    for scope in [None, scope_2026.clone()] {
        let a_hit = search("a", scope.clone(), 1);
        assert_eq!(a_hit.artists.len(), 1);
        assert_eq!(
            a_hit.artists[0].name, "A",
            "exact artist beats 8-play prefix"
        );
        assert!(a_hit.totals.artists >= 2);

        let night_hit = search("night", scope.clone(), 1);
        assert_eq!(night_hit.albums.len(), 1);
        assert_eq!(
            night_hit.albums[0].name, "Night",
            "exact album title beats 7-play prefix"
        );
        assert_eq!(night_hit.totals.albums, 2);

        // Album exact match checks title alone, not artist + title:
        let moss_night = search("moss night", scope.clone(), 2);
        assert_eq!(moss_night.albums.len(), 2);
        assert_eq!(
            moss_night.albums[0].name, "Night Drives",
            "artist+title is not exact match on title alone, so plays rank first"
        );

        let low_hit = search("low", scope.clone(), 1);
        assert_eq!(low_hit.songs.len(), 1);
        assert_eq!(
            low_hit.songs[0].title, "Low",
            "exact song title beats 7-play prefix"
        );
        assert_eq!(low_hit.totals.songs, 2);

        let moss_low = search("moss low", scope.clone(), 2);
        assert_eq!(moss_low.songs.len(), 2);
        assert_eq!(moss_low.songs[0].title, "Low Tide");
    }

    // 3. Mid-word match refused in every kind + capture never leaks on non-matching queries!
    for mid in ["rcade", "rives", "ide", "zzznotfound"] {
        let r = search(mid, None, 10);
        assert!(r.artists.is_empty() && r.albums.is_empty() && r.songs.is_empty());
        assert_eq!(
            (r.totals.artists, r.totals.albums, r.totals.songs),
            (0, 0, 0)
        );
    }

    // 4. Real Spotify stream & real unbound capture both found and match `heard_songs`.
    let sp_hit = search("spotify horizon", None, 5);
    assert_eq!(sp_hit.songs.len(), 1);
    assert_eq!(sp_hit.songs[0].title, "Spotify Horizon");
    assert_eq!(sp_hit.songs[0].artist_name, "Solar Drift");
    let cap_hit = search(cap_title, None, 10);
    assert!(
        cap_hit.songs.iter().any(|s| s.title == *cap_title),
        "real unbound capture must be found by title"
    );

    // 5. Image + stored `dominant_color` parity across `about`, `search`, and ranked lists.
    library
        .write(
            WriteRequest {
                method: "test.seed_image_dominant_color",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                write
                    .connection()
                    .execute("UPDATE image SET dominant_color = (210 << 8) | 64", [])?;
                Ok(String::new())
            },
        )
        .unwrap();
    let all_artists = history
        .heard_artists(listener, HeardListParams::default(), TODAY)
        .unwrap();
    let a0_row = all_artists
        .artists
        .iter()
        .find(|a| a.name == *a0_name)
        .expect("a0 in heard_artists");
    assert!(
        a0_row.dominant_color.is_some(),
        "seeded image.dominant_color must flow into heard_artists"
    );
    let a0_search = search(a0_name, None, 5);
    let a0_found = a0_search
        .artists
        .iter()
        .find(|a| a.subject == a0_row.subject)
        .expect("a0 in history.search");
    assert_eq!(a0_found.image_id, a0_row.image_id);
    assert_eq!(a0_found.portrait, a0_row.portrait);
    assert_eq!(a0_found.dominant_color, a0_row.dominant_color);
    let a0_about = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: a0_row.subject.clone(),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Year,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap()
        .about
        .expect("about for a0");
    assert_eq!(a0_about.image_id, a0_row.image_id);
    assert_eq!(a0_about.portrait, a0_row.portrait);
    assert_eq!(a0_about.dominant_color, a0_row.dominant_color);
    let all_albums = history
        .heard_albums(listener, HeardListParams::default(), TODAY)
        .unwrap();
    let alb_row = all_albums
        .albums
        .iter()
        .find(|a| a.dominant_color.is_some())
        .expect("seeded album with dominant_color");
    let alb_found = search(&alb_row.name, None, 20)
        .albums
        .into_iter()
        .find(|a| a.subject == alb_row.subject)
        .expect("album in history.search");
    assert_eq!(alb_found.image_id, alb_row.image_id);
    assert_eq!(alb_found.dominant_color, alb_row.dominant_color);
    let alb_about = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: alb_row.subject.clone(),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Year,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap()
        .about
        .expect("about for album");
    assert_eq!(alb_about.image_id, alb_row.image_id);
    assert_eq!(alb_about.dominant_color, alb_row.dominant_color);
    let all_songs = history
        .heard_songs(listener, HeardListParams::default(), TODAY)
        .unwrap();
    let song_row = all_songs
        .songs
        .iter()
        .find(|s| s.dominant_color.is_some())
        .expect("seeded song with dominant_color");
    let song_found = search(&song_row.title, None, 20)
        .songs
        .into_iter()
        .find(|s| s.subject == song_row.subject)
        .expect("song in history.search");
    assert_eq!(song_found.image_id, song_row.image_id);
    assert_eq!(song_found.dominant_color, song_row.dominant_color);
    let song_about = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(song_row.subject.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Year,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap()
        .about
        .expect("about for song");
    assert_eq!(song_about.image_id, song_row.image_id);
    assert_eq!(song_about.dominant_color, song_row.dominant_color);

    // 6. Index invalidation on all 4 mutation kinds:
    // (a) New play
    assert_eq!(search("fresh comet", None, 5).totals.artists, 0);
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![scrobble(
                    day_ms(20260601, 10),
                    "Fresh Comet",
                    Some("Comet LP"),
                    "Comet Song",
                    999,
                )],
                day_ms(20260601, 0),
                NOW,
            ),
            full: false,
        })
        .unwrap();
    let after_new = search("fresh comet", None, 5);
    assert_eq!(after_new.totals.artists, 1);
    assert_eq!(after_new.artists[0].name, "Fresh Comet");

    // (b) Exclusion
    let comet_obs: i64 = library
        .read(|c| {
            Ok(c.query_row(
                "SELECT peo.observation_id FROM play_event_observation peo
                 JOIN play_event_artist pa ON pa.play_event_id = peo.play_event_id
                 JOIN heard_artist ha ON ha.id = pa.heard_artist_id
                 WHERE ha.name_key = 'fresh comet' LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    library
        .write(
            WriteRequest {
                method: "test.exclude_comet",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::STATS),
            move |write| {
                ritornel_history::test_helpers::exclude(
                    write,
                    &[comet_obs],
                    "test",
                    None,
                    PlayRule::CURRENT,
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let after_exclude = search("fresh comet", None, 5);
    assert_eq!(
        after_exclude.totals.artists, 0,
        "excluded play must invalidate search index immediately"
    );

    // (c) Merge (`a1 -> a0` and `rec1 -> rec0`)
    library
        .write(
            WriteRequest {
                method: "test.merge_for_search",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let rev = write.rev();
                write.connection().execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'artist', ?2, ?3)",
                    (a1_id, a0_id, rev),
                )?;
                write.connection().execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (rec1_id, rec0_id, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let after_merge = search(a0_name, None, 5);
    let merged_a0 = after_merge
        .artists
        .iter()
        .find(|a| a.name == *a0_name)
        .expect("canonical merged artist");
    assert_eq!(
        merged_a0.heard.plays, 2,
        "merge must invalidate search index and sum plays"
    );

    // (d) Library rename
    library
        .write(
            WriteRequest {
                method: "test.rename_for_search",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "UPDATE artist
                     SET display_name = 'Quartz Lantern', filed_name = 'quartz lantern'
                     WHERE id = ?1",
                    [a0_id],
                )?;
                write.connection().execute(
                    "UPDATE recording SET display_title = 'Lantern Glow' WHERE id = ?1",
                    [rec0_id],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let renamed = search("quartz lantern", None, 5);
    assert_eq!(renamed.artists.len(), 1);
    assert_eq!(renamed.artists[0].name, "Quartz Lantern");
    assert_eq!(renamed.artists[0].heard.plays, 2);
    let renamed_song = search("lantern glow", None, 5);
    assert_eq!(renamed_song.songs.len(), 1);
    assert_eq!(renamed_song.songs[0].title, "Lantern Glow");
}

#[test]
fn history_search_differential_thousands_of_queries() {
    use crate::invent::testing::library_drawing;
    use ritornel_domain::normalize::{album_key, artist_key, title_key};

    let drawn = library_drawing(10);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();

    let day_ms = |ymd: i64, hour: i64| {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hour * HOUR
    };
    let mut scrobbles = Vec::new();
    let mut seq = 1u64;
    let mut add = |ymd: i64, hour: i64, artist: &str, album: Option<&str>, title: &str| {
        scrobbles.push(scrobble(day_ms(ymd, hour), artist, album, title, seq));
        seq += 1;
    };

    // Rich adversarial fixture: accents, punctuation, leading "The", exact names,
    // shared titles across artists, non-Latin script, weekend vs weekday plays,
    // 2025 vs 2026 plays, and future-dated play.
    type DiffEntry<'a> = (&'a str, Option<&'a str>, &'a str, i64, i64, usize);
    let entries: &[DiffEntry<'_>] = &[
        (
            "The Pines",
            Some("North Woods"),
            "Low Tide",
            20260606,
            14,
            4,
        ), // Saturday
        ("The", Some("The"), "The", 20260607, 14, 2), // Sunday
        ("Björk", Some("Café & Tea"), "Étoile", 20260606, 15, 3), // Saturday
        ("AC/DC", Some("Back/In"), "High-Voltage", 20260608, 10, 5), // Monday
        (
            "R.E.M.",
            Some("Night Drives +"),
            "Don't Stop",
            20260609,
            10,
            3,
        ),
        ("A", Some("Night"), "Low", 20260607, 16, 1), // Sunday exact
        (
            "Arcade Fire",
            Some("Night Drives"),
            "Low Tide",
            20250607,
            16,
            6,
        ), // 2025 Saturday
        (
            "東京バンド",
            Some("東京ナイト"),
            "東京の夜",
            20260606,
            18,
            2,
        ),
        (
            "Simon & Garfunkel",
            Some("Bridge"),
            "America",
            20260610,
            12,
            3,
        ),
        (
            "Moss Arcade",
            Some("Glasshouse"),
            "First Light",
            20260607,
            19,
            2,
        ),
    ];
    for &(art, alb, title, ymd, hr, n) in entries {
        for _ in 0..n {
            add(ymd, hr, art, alb, title);
        }
    }
    // Future-dated play (counts all-time, excluded from dated scopes)
    add(20270601, 10, "Future Echo", Some("Tomorrow"), "Later");

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, day_ms(20250101, 0), NOW + 365 * 86_400_000),
            full: false,
        })
        .unwrap();

    // Real Spotify stream_import + itemless observation
    let sp_start = day_ms(20260606, 20);
    history
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x77; 16]),
            vec![ritornel_contract::SpotifyStream {
                ended_at_ms: sp_start + 200_000,
                played_ms: 200_000,
                track_uri: "spotify:track:diff01".to_owned(),
                title: "Stream Love".to_owned(),
                artist: "Étoile Noir".to_owned(),
                album: Some("Café Live".to_owned()),
                reason_start: Some("trackdone".to_owned()),
                reason_end: Some("trackdone".to_owned()),
                shuffle: Some(false),
                skipped: Some(false),
                offline: Some(false),
                offline_timestamp: None,
                incognito: Some(false),
                platform: Some(ritornel_contract::Platform::Mac),
                hardware_kind: Some(ritornel_contract::HardwareKind::Computer),
                via: Some(ritornel_contract::PlayedVia::App),
            }],
            "diff-test".to_owned(),
        )
        .unwrap();

    // Build ground-truth matching function directly from `heard_artists` / `heard_albums` /
    // `heard_songs` (exact-match-first, then plays desc, then list order).
    let has_word_prefix = |norm: &str, prefix: &str| -> bool {
        !norm.is_empty() && norm.split_whitespace().any(|w| w.starts_with(prefix))
    };

    // Build > 1,200 generated queries (1-char, 2-char, words, pairs, accents, punctuation, CJK).
    let mut queries: Vec<String> = Vec::new();
    for ch in 'a'..='z' {
        queries.push(ch.to_string());
    }
    for ch in '0'..='9' {
        queries.push(ch.to_string());
    }
    let prefixes = [
        "a",
        "ac",
        "am",
        "an",
        "ar",
        "ba",
        "bj",
        "br",
        "ca",
        "dc",
        "do",
        "dr",
        "et",
        "fi",
        "fu",
        "ga",
        "gl",
        "hi",
        "la",
        "li",
        "lo",
        "mo",
        "ni",
        "no",
        "pi",
        "re",
        "si",
        "st",
        "th",
        "ti",
        "to",
        "vo",
        "wo",
        "zz",
        "the",
        "and",
        "low",
        "night",
        "love",
        "cafe",
        "bjork",
        "etoile",
        "pines",
        "moss",
        "rem",
        "dont",
        "stream",
        "future",
        "東",
        "東京",
        "東京の夜",
    ];
    for p in prefixes {
        queries.push(p.to_owned());
    }
    // Cross-product of common query words (two-word artist+title & multi-word queries)
    let words = [
        "a",
        "ac",
        "dc",
        "the",
        "pines",
        "low",
        "tide",
        "night",
        "drives",
        "bjork",
        "cafe",
        "and",
        "tea",
        "etoile",
        "moss",
        "arcade",
        "fire",
        "rem",
        "dont",
        "stop",
        "simon",
        "garfunkel",
        "stream",
        "love",
        "high",
        "voltage",
        "first",
        "light",
        "north",
        "woods",
        "future",
        "zz",
        "glass",
        "america",
        "bridge",
    ];
    for &w1 in &words {
        for &w2 in &words {
            queries.push(format!("{w1} {w2}"));
        }
    }
    assert!(queries.len() > 1_200, "got {} queries", queries.len());

    let scopes = [
        None,
        Some(HistoryScope {
            from_date: Some("2026-01-01".to_owned()),
            to_date: Some("2026-12-31".to_owned()),
            ..HistoryScope::default()
        }),
        Some(HistoryScope {
            time_of_week: Some(TimeOfWeek {
                weekdays: Some(vec![Weekday::Saturday, Weekday::Sunday]),
                from_hour: None,
                to_hour: None,
            }),
            ..HistoryScope::default()
        }),
    ];

    for scope in scopes {
        let lp = HeardListParams {
            scope: scope.clone(),
            limit: Some(500),
            ..HeardListParams::default()
        };
        let all_artists = history
            .heard_artists(listener, lp.clone(), TODAY)
            .unwrap()
            .artists;
        let all_albums = history
            .heard_albums(listener, lp.clone(), TODAY)
            .unwrap()
            .albums;
        let all_songs = history.heard_songs(listener, lp, TODAY).unwrap().songs;

        for q in &queries {
            let res = history
                .history_search(
                    listener,
                    HistorySearchParams {
                        query: q.clone(),
                        scope: scope.clone(),
                        limit: Some(5),
                    },
                    TODAY,
                )
                .unwrap();

            let q_album_exact = album_key(q);
            let q_artist_exact = artist_key(q);
            let q_song_exact = title_key(q);
            let mut q_words: Vec<&str> = q_album_exact.split_whitespace().collect();
            if q_words.len() > 1 && q_words[0] == "the" {
                q_words.remove(0);
            }

            // Expected artists (exact first, preserving `heard_artists` plays+tie order)
            let mut exp_a_exact = Vec::new();
            let mut exp_a_other = Vec::new();
            for row in &all_artists {
                let norm_name = album_key(&row.name);
                let matched = !q_words.is_empty()
                    && q_words
                        .iter()
                        .all(|w| has_word_prefix(&row.key, w) || has_word_prefix(&norm_name, w));
                if matched {
                    if row.key == q_artist_exact {
                        exp_a_exact.push(row.clone());
                    } else {
                        exp_a_other.push(row.clone());
                    }
                }
            }
            exp_a_exact.extend(exp_a_other);
            assert_eq!(
                res.totals.artists,
                exp_a_exact.len() as u64,
                "artist total mismatch for q={q:?} scope={scope:?}"
            );
            exp_a_exact.truncate(5);
            assert_eq!(
                res.artists, exp_a_exact,
                "artist rows mismatch for q={q:?} scope={scope:?}"
            );

            // Expected albums
            let mut exp_al_exact = Vec::new();
            let mut exp_al_other = Vec::new();
            for row in &all_albums {
                let norm_name = album_key(&row.name);
                let norm_art = album_key(&row.artist_name);
                let matched = !q_words.is_empty()
                    && q_words.iter().all(|w| {
                        has_word_prefix(&row.key, w)
                            || has_word_prefix(&norm_name, w)
                            || has_word_prefix(&row.artist_key, w)
                            || has_word_prefix(&norm_art, w)
                    });
                if matched {
                    if row.key == q_album_exact {
                        exp_al_exact.push(row.clone());
                    } else {
                        exp_al_other.push(row.clone());
                    }
                }
            }
            exp_al_exact.extend(exp_al_other);
            assert_eq!(
                res.totals.albums,
                exp_al_exact.len() as u64,
                "album total mismatch for q={q:?} scope={scope:?}"
            );
            exp_al_exact.truncate(5);
            assert_eq!(
                res.albums, exp_al_exact,
                "album rows mismatch for q={q:?} scope={scope:?}"
            );

            // Expected songs
            let mut exp_s_exact = Vec::new();
            let mut exp_s_other = Vec::new();
            for row in &all_songs {
                let norm_title = title_key(&row.title);
                let norm_title_alb = album_key(&row.title);
                let norm_art = album_key(&row.artist_name);
                let akey = artist_key(&row.artist_name);
                let matched = !q_words.is_empty()
                    && q_words.iter().all(|w| {
                        has_word_prefix(&norm_title, w)
                            || has_word_prefix(&norm_title_alb, w)
                            || has_word_prefix(&akey, w)
                            || has_word_prefix(&norm_art, w)
                    });
                if matched {
                    if norm_title == q_song_exact {
                        exp_s_exact.push(row.clone());
                    } else {
                        exp_s_other.push(row.clone());
                    }
                }
            }
            exp_s_exact.extend(exp_s_other);
            assert_eq!(
                res.totals.songs,
                exp_s_exact.len() as u64,
                "song total mismatch for q={q:?} scope={scope:?}"
            );
            exp_s_exact.truncate(5);
            assert_eq!(
                res.songs, exp_s_exact,
                "song rows mismatch for q={q:?} scope={scope:?}"
            );
        }
    }
}

#[test]
fn span_previous_and_next_date_boundaries_subjects_when_exclusions_and_scopes() {
    use crate::invent::testing::library_drawing;
    use ritornel_contract::{SpanGranularity, TimeOfWeek, Weekday};

    let drawn = library_drawing(4);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();

    // Pick 3 distinct library artists (artist A, artist B to merge into A,
    // and artist C for other plays) along with their albums and recordings.
    type SeedRec = (
        i64,
        ritornel_contract::ArtistId,
        String,
        ritornel_contract::ReleaseGroupId,
        String,
        i64,
        ritornel_contract::RecordingId,
        String,
    );
    let seeded: Vec<SeedRec> = library
        .read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT a.id, a.public_uuid, a.display_name, \
                        rg.public_uuid, rel.display_title, \
                        r.id, r.public_uuid, r.display_title \
                 FROM track t \
                 JOIN recording r ON r.id = t.recording_id \
                 JOIN release rel ON rel.id = t.release_id \
                 JOIN release_group rg ON rg.id = rel.release_group_id \
                 JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id \
                   AND acn.position = 0 \
                 JOIN artist a ON a.id = acn.artist_id \
                 GROUP BY a.id \
                 ORDER BY a.id \
                 LIMIT 3",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                out.push((
                    row.get(0)?,
                    Id::from_bytes(row.get::<_, [u8; 16]>(1)?).into(),
                    row.get(2)?,
                    Id::from_bytes(row.get::<_, [u8; 16]>(3)?).into(),
                    row.get(4)?,
                    row.get(5)?,
                    Id::from_bytes(row.get::<_, [u8; 16]>(6)?).into(),
                    row.get(7)?,
                ));
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(seeded.len(), 3);
    let (a_id_row, a_id, a_name, a_rg, a_alb, _a_rec_row, a_rec, a_title) = seeded[0].clone();
    let (b_id_row, _b_id, b_name, _b_rg, b_alb, _b_rec_row, _b_rec, b_title) = seeded[1].clone();
    let (_c_id_row, _c_id, c_name, _c_rg, c_alb, _c_rec_row, _c_rec, c_title) = seeded[2].clone();

    let utc_ms = |ymd: i64, hh: i64, mm: i64| -> i64 {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hh * HOUR + mm * MINUTE
    };
    let today = Today {
        date: 20260601,
        year: 2026,
        month: 6,
        now_ms: utc_ms(20260601, 12, 0),
    };

    // Timeline (UTC):
    // - 2020-05-10 (Sun 20:15): merged-predecessor artist B (multi-year gap)
    // - 2024-12-30 (Mon 10:15): excluded-only day (artist C, marked excluded=1)
    // - 2024-12-31 (Tue 20:15): artist C + unbound ("Misty Harbor" / "Harbor Echo" / "Foghorn")
    // - 2025-01-02 (Thu 09:15): artist A (bound song + album) across year boundary
    // - 2025-03-15 (Sat 21:15): artist C (weekend evening)
    // - 2025-06-10 (Tue 10:15): unbound song "Foghorn" again
    // - 2025-09-01 (Mon 11:15): artist C uncounted-only day (counts=0)
    // - 2025-12-31 (Wed 22:15): artist A (end of 2025, evening)
    // - 2026-01-03 (Sat 21:15): unbound song "Foghorn" across next year boundary (weekend evening)
    // - 2026-06-15 (Mon 12:15): future-stamped play (after today.now_ms)
    let ts_2020 = utc_ms(20200510, 20, 15);
    let ts_excl = utc_ms(20241230, 10, 15);
    let ts_2024_end = utc_ms(20241231, 20, 15);
    let ts_2025_start = utc_ms(20250102, 9, 15);
    let ts_zoneless = utc_ms(20250201, 12, 0);
    let ts_2025_mar = utc_ms(20250315, 21, 15);
    let ts_2025_jun = utc_ms(20250610, 10, 15);
    let ts_uncounted = utc_ms(20250901, 11, 15);
    let ts_2025_end = utc_ms(20251231, 22, 15);
    let ts_2026_start = utc_ms(20260103, 21, 15);
    let ts_future = utc_ms(20260615, 12, 15);

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(
                vec![
                    scrobble(ts_2020, &b_name, Some(&b_alb), &b_title, 1),
                    scrobble(ts_excl, &c_name, Some(&c_alb), &c_title, 2),
                    scrobble(ts_2024_end, &c_name, Some(&c_alb), &c_title, 3),
                    scrobble(
                        ts_2024_end + 60_000,
                        "Misty Harbor",
                        Some("Harbor Echo"),
                        "Foghorn",
                        4,
                    ),
                    scrobble(ts_2025_start, &a_name, Some(&a_alb), &a_title, 5),
                    scrobble(ts_zoneless, &c_name, Some(&c_alb), &c_title, 12),
                    scrobble(ts_2025_mar, &c_name, Some(&c_alb), &c_title, 6),
                    scrobble(
                        ts_2025_jun,
                        "Misty Harbor",
                        Some("Harbor Echo"),
                        "Foghorn",
                        7,
                    ),
                    scrobble(ts_uncounted, &c_name, Some(&c_alb), &c_title, 8),
                    scrobble(ts_2025_end, &a_name, Some(&a_alb), &a_title, 9),
                    scrobble(
                        ts_2026_start,
                        "Misty Harbor",
                        Some("Harbor Echo"),
                        "Foghorn",
                        10,
                    ),
                    scrobble(ts_future, &a_name, Some(&a_alb), &a_title, 11),
                ],
                ts_2020 - MINUTE,
                ts_future + MINUTE,
            ),
            full: false,
        })
        .unwrap();

    // Mark 2024-12-30 excluded=1, 2025-09-01 counts=0, merge artist B -> artist A
    // via entity_successor, and clear local_date_ymd on 2025-02-01 (zoneless play).
    library
        .write(
            WriteRequest {
                method: "test.span_adj_setup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                c.execute(
                    "UPDATE play_event SET excluded = 1 WHERE event_at_ms = ?1",
                    [ts_excl],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET counted = 0 \
                     WHERE play_event_id IN (SELECT id FROM play_event WHERE event_at_ms = ?1)",
                    [ts_excl],
                )?;
                c.execute(
                    "UPDATE play_event SET counts = 0 WHERE event_at_ms = ?1",
                    [ts_uncounted],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET counted = 0 \
                     WHERE play_event_id IN (SELECT id FROM play_event WHERE event_at_ms = ?1)",
                    [ts_uncounted],
                )?;
                let rev = write.rev();
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev) \
                     VALUES (?1, 'artist', ?2, ?3)",
                    (b_id_row, a_id_row, rev),
                )?;
                c.execute(
                    "UPDATE play_event \
                     SET local_date_ymd = NULL, local_dow = NULL, local_hour = NULL, \
                         month_day = NULL \
                     WHERE event_at_ms = ?1",
                    [ts_zoneless],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET local_date_ymd = NULL \
                     WHERE play_event_id IN (SELECT id FROM play_event WHERE event_at_ms = ?1)",
                    [ts_zoneless],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let call = |from: Option<&str>,
                to: Option<&str>,
                subject: Option<HistorySubject>,
                when: Option<TimeOfWeek>| {
        let by = if from.is_some() && to.is_some() {
            SpanGranularity::Day
        } else {
            SpanGranularity::Month
        };
        history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(HistoryScope {
                        from_date: from.map(str::to_owned),
                        to_date: to.map(str::to_owned),
                        subject,
                        time_of_week: when,
                    }),
                    by,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap()
    };

    // 1. Unbounded or single-bounded scopes never emit previousDate / nextDate.
    let all_time = call(None, None, None, None);
    assert_eq!(all_time.previous_date, None);
    assert_eq!(all_time.next_date, None);
    let open_end = call(Some("2025-01-01"), None, None, None);
    assert_eq!(open_end.previous_date, None);
    assert_eq!(open_end.next_date, None);
    let open_start = call(None, Some("2025-12-31"), None, None);
    assert_eq!(open_start.previous_date, None);
    assert_eq!(open_start.next_date, None);

    // 2. Across year boundaries both ways, skipping excluded-only day (2024-12-30),
    //    uncounted-only day (2025-09-01), zoneless play (2025-02-01), and future play (2026-06-15).
    let d_2025_01_02 = call(Some("2025-01-02"), Some("2025-01-02"), None, None);
    assert_eq!(d_2025_01_02.previous_date.as_deref(), Some("2024-12-31"));
    assert_eq!(d_2025_01_02.next_date.as_deref(), Some("2025-03-15"));

    let d_2024_12_31 = call(Some("2024-12-31"), Some("2024-12-31"), None, None);
    assert_eq!(d_2024_12_31.previous_date.as_deref(), Some("2020-05-10"));
    assert_eq!(d_2024_12_31.next_date.as_deref(), Some("2025-01-02"));

    let d_2025_12_31 = call(Some("2025-12-31"), Some("2025-12-31"), None, None);
    assert_eq!(d_2025_12_31.previous_date.as_deref(), Some("2025-06-10"));
    assert_eq!(d_2025_12_31.next_date.as_deref(), Some("2026-01-03"));

    // 3. First and last days of history (future play on 2026-06-15 is ignored).
    let first_day = call(Some("2020-05-10"), Some("2020-05-10"), None, None);
    assert_eq!(first_day.previous_date, None);
    assert_eq!(first_day.next_date.as_deref(), Some("2024-12-31"));

    let last_day = call(Some("2026-01-03"), Some("2026-01-03"), None, None);
    assert_eq!(last_day.previous_date.as_deref(), Some("2025-12-31"));
    assert_eq!(last_day.next_date, None);

    // 4. Empty gap landing (no plays inside 2022) still gives both adjacent dates.
    let gap_year = call(Some("2022-01-01"), Some("2022-12-31"), None, None);
    assert_eq!(gap_year.plays, 0);
    assert_eq!(gap_year.previous_date.as_deref(), Some("2020-05-10"));
    assert_eq!(gap_year.next_date.as_deref(), Some("2024-12-31"));

    // 5. Same answers at Day, Month, and Year scopes when no other plays sit
    //    inside the enclosing month/year (2025-03 has only 2025-03-15; 2025 has
    //    2024-12-31 before and 2026-01-03 after).
    let mar_day = call(Some("2025-03-15"), Some("2025-03-15"), None, None);
    let mar_month = call(Some("2025-03-01"), Some("2025-03-31"), None, None);
    assert_eq!(mar_day.previous_date, mar_month.previous_date);
    assert_eq!(mar_day.next_date, mar_month.next_date);
    assert_eq!(mar_month.previous_date.as_deref(), Some("2025-01-02"));
    assert_eq!(mar_month.next_date.as_deref(), Some("2025-06-10"));

    let full_2025 = call(Some("2025-01-01"), Some("2025-12-31"), None, None);
    assert_eq!(full_2025.previous_date.as_deref(), Some("2024-12-31"));
    assert_eq!(full_2025.next_date.as_deref(), Some("2026-01-03"));

    // 6. Merged library artist A (includes predecessor B's 2020-05-10 play):
    //    nearest days differ from all-music's (2024-12-31 / 2025-03-15).
    let artist_a = Some(HistorySubject::artist_id(a_id));
    let a_day = call(
        Some("2025-01-02"),
        Some("2025-01-02"),
        artist_a.clone(),
        None,
    );
    let a_month = call(
        Some("2025-01-01"),
        Some("2025-01-31"),
        artist_a.clone(),
        None,
    );
    assert_eq!(a_day.previous_date.as_deref(), Some("2020-05-10"));
    assert_eq!(a_day.next_date.as_deref(), Some("2025-12-31"));
    assert_eq!(a_month.previous_date, a_day.previous_date);
    assert_eq!(a_month.next_date, a_day.next_date);
    let a_year = call(Some("2025-01-01"), Some("2025-12-31"), artist_a, None);
    assert_eq!(a_year.previous_date.as_deref(), Some("2020-05-10"));
    assert_eq!(a_year.next_date, None);

    // 7. Library album and bound song subjects (A's album/song played 2025-01-02 & 2025-12-31,
    //    not 2020-05-10 which was B's different album/song).
    let alb_subj = Some(HistorySubject::album_group(a_rg));
    let alb_span = call(Some("2025-06-01"), Some("2025-06-30"), alb_subj, None);
    assert_eq!(alb_span.previous_date.as_deref(), Some("2025-01-02"));
    assert_eq!(alb_span.next_date.as_deref(), Some("2025-12-31"));

    let song_subj = Some(HistorySubject::song_recording(a_rec));
    let song_span = call(Some("2025-06-01"), Some("2025-06-30"), song_subj, None);
    assert_eq!(song_span.previous_date.as_deref(), Some("2025-01-02"));
    assert_eq!(song_span.next_date.as_deref(), Some("2025-12-31"));

    // 8. Unbound artist, unbound album, and unbound song subjects ("Misty Harbor" / "Foghorn").
    let ub_artist = Some(HistorySubject::artist_key("misty harbor".to_owned()));
    let ub_album = Some(HistorySubject::album_keys(
        "misty harbor".to_owned(),
        "harbor echo".to_owned(),
    ));
    let ub_song = Some(HistorySubject::song_keys(
        "misty harbor".to_owned(),
        "foghorn".to_owned(),
    ));
    for subj in [ub_artist, ub_album, ub_song] {
        let s = call(Some("2025-06-10"), Some("2025-06-10"), subj, None);
        assert_eq!(s.previous_date.as_deref(), Some("2024-12-31"));
        assert_eq!(s.next_date.as_deref(), Some("2026-01-03"));
    }

    // 9. Unknown unbound subject (ResolvedSubject::Empty) gives None/None.
    let unknown = call(
        Some("2025-01-01"),
        Some("2025-12-31"),
        Some(HistorySubject::artist_key("nobody here".to_owned())),
        None,
    );
    assert_eq!(unknown.previous_date, None);
    assert_eq!(unknown.next_date, None);

    // 10. `scope.timeOfWeek` honoured: weekend evenings (Sat/Sun 20:00..=23:00) match only
    //     2020-05-10 (Sun 20:15), 2025-03-15 (Sat 21:15), and 2026-01-03 (Sat 21:15).
    let weekend_eve = Some(TimeOfWeek {
        weekdays: Some(vec![Weekday::Saturday, Weekday::Sunday]),
        from_hour: Some(20),
        to_hour: Some(23),
    });
    let w_mid = call(
        Some("2025-03-15"),
        Some("2025-03-15"),
        None,
        weekend_eve.clone(),
    );
    assert_eq!(w_mid.previous_date.as_deref(), Some("2020-05-10"));
    assert_eq!(w_mid.next_date.as_deref(), Some("2026-01-03"));
    // Stepping to `nextDate` with the same `timeOfWeek` lands on a day with plays.
    let w_next = call(Some("2026-01-03"), Some("2026-01-03"), None, weekend_eve);
    assert!(w_next.plays > 0);
    assert_eq!(w_next.previous_date.as_deref(), Some("2025-03-15"));
    assert_eq!(w_next.next_date, None);
}

#[test]
fn history_session_middle_gap_expansion_sweeps_zoneless_ties_and_over_walk_bound() {
    use std::sync::Arc;

    let clock = Arc::new(crate::testing::FixedClock::at(NOW));
    let entropy = Arc::new(crate::OsEntropy);
    let servers = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = crate::LibraryStore::create_in_memory(
        &server,
        WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        },
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&library, listener, "UTC");

    // 1. Build a 160-play many-window session (matches at indices 5, 25, 65, 110, 150)
    //    producing 5 windows and 4 middle gaps (lengths 15, 35, 40, 35) plus leading
    //    gap (3) and trailing gap (7), followed by a second 5-play session and an
    //    undated 1-play session.
    //    Include:
    //      - zoneless plays (local_date_ymd = NULL, utc_offset_minutes = NULL) on both
    //        left and right gap edges (indices 7, 23, 27, 63) and inside a gap (12);
    //      - exact-instant ties (same event_at_ms, distinct public_uuid) straddling
    //        the edge of gap 2->3 (indices 26, 27, 28, 29 all share the same instant).
    let base = ritornel_domain::history::start_of_day_ms(20260701, "UTC").unwrap() + 10 * HOUR;
    let matches = [5usize, 25, 65, 110, 150];
    let zoneless_indices = [7usize, 12, 23, 27, 63];
    let s1_ids: Vec<Id> = (0..160usize)
        .map(|i| {
            let mut bytes = [0u8; 16];
            bytes[0] = 0x91;
            bytes[14..16].copy_from_slice(&(i as u16).to_be_bytes());
            Id::from_bytes(bytes)
        })
        .collect();
    let s2_ids: Vec<Id> = (0..5usize)
        .map(|i| {
            let mut bytes = [0u8; 16];
            bytes[0] = 0x92;
            bytes[15] = i as u8;
            Id::from_bytes(bytes)
        })
        .collect();
    let undated_id = Id::from_bytes([0x93u8; 16]);
    let s1_seed = s1_ids.clone();
    let s2_seed = s2_ids.clone();
    library
        .write(
            WriteRequest {
                method: "test.seed_middle_gap_sweep",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let rev = write.rev();
                let lkey: i64 = c.query_row("SELECT id FROM listener LIMIT 1", [], |r| r.get(0))?;
                c.execute(
                    "INSERT INTO heard_artist (name_key, name, rev)
                     VALUES ('gapstar', 'Gap Star', ?1)",
                    [rev],
                )?;
                let star_ha = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO heard_artist (name_key, name, rev)
                     VALUES ('gapcrowd', 'Gap Crowd', ?1)",
                    [rev],
                )?;
                let crowd_ha = c.last_insert_rowid();

                let mut pe_stmt = c.prepare(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, event_at_ms, time_anchor, clock_basis,
                        zone_name, zone_basis, utc_offset_minutes, local_date_ymd,
                        local_hour, local_dow, calendar_basis, evidence_class,
                        played_ms, track_duration_ms, outcome, counts, count_basis,
                        play_rule_version, grouper_version, excluded, is_ours, rev)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                             'observed', 120000, 180000, 'listened', 1, 'source_verdict',
                             2, 7, 0, 0, ?13)",
                )?;
                let mut pa_stmt = c.prepare(
                    "INSERT INTO play_event_artist
                       (play_event_id, listener_id, heard_artist_id, counted,
                        local_date_ymd, event_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6)",
                )?;

                for (i, id) in s1_seed.iter().enumerate() {
                    // Indices 26..=29 share the exact same instant (ties across gap edge 27).
                    let slot = if (26..=29).contains(&i) { 26 } else { i };
                    let at = base + (slot as i64) * 3 * MINUTE;
                    let is_zoneless = zoneless_indices.contains(&i);
                    let (zone_name, zone_basis, offset, ymd, hour, dow, cal_basis) = if is_zoneless
                    {
                        (None, "none", None, None, None, None, "none")
                    } else {
                        (
                            Some("UTC"),
                            "assumed",
                            Some(0i32),
                            Some(20260701i64),
                            Some(10 + (slot as i64 * 3) / 60),
                            Some(3i64),
                            "zone",
                        )
                    };
                    pe_stmt.execute((
                        id.as_bytes().as_slice(),
                        lkey,
                        Some(at),
                        "start",
                        "source_utc",
                        zone_name,
                        zone_basis,
                        offset,
                        ymd,
                        hour,
                        dow,
                        cal_basis,
                        rev,
                    ))?;
                    let pe_id = c.last_insert_rowid();
                    let ha = if matches.contains(&i) {
                        star_ha
                    } else {
                        crowd_ha
                    };
                    pa_stmt.execute((pe_id, lkey, ha, ymd, Some(at), rev))?;
                }

                // Second 5-play session 2 hours after session 1 ends.
                let s2_base = base + 160 * 3 * MINUTE + 2 * HOUR;
                for (i, id) in s2_seed.iter().enumerate() {
                    let at = s2_base + (i as i64) * 3 * MINUTE;
                    pe_stmt.execute((
                        id.as_bytes().as_slice(),
                        lkey,
                        Some(at),
                        "start",
                        "source_utc",
                        Some("UTC"),
                        "assumed",
                        Some(0i32),
                        Some(20260701i64),
                        Some(20i64),
                        Some(3i64),
                        "zone",
                        rev,
                    ))?;
                    let pe_id = c.last_insert_rowid();
                    pa_stmt.execute((pe_id, lkey, crowd_ha, Some(20260701i64), Some(at), rev))?;
                }

                // Undated 1-play session.
                pe_stmt.execute((
                    undated_id.as_bytes().as_slice(),
                    lkey,
                    Option::<i64>::None,
                    "none",
                    "none",
                    Option::<&str>::None,
                    "none",
                    Option::<i32>::None,
                    Option::<i64>::None,
                    Option::<i64>::None,
                    Option::<i64>::None,
                    "none",
                    rev,
                ))?;
                let und_pe = c.last_insert_rowid();
                pa_stmt.execute((
                    und_pe,
                    lkey,
                    star_ha,
                    Option::<i64>::None,
                    Option::<i64>::None,
                    rev,
                ))?;
                Ok(String::new())
            },
        )
        .unwrap();

    let star = HistorySubject::artist_key("gapstar".into());
    let listed = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    from_date: Some("2026-07-01".into()),
                    to_date: Some("2026-07-01".into()),
                    subject: Some(star.clone()),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(listed.sessions.len(), 1);
    let sess = &listed.sessions[0];
    assert_eq!(sess.play_count, Some(160));
    assert_eq!(sess.matched_count, Some(5));
    assert_eq!(sess.omitted_before, Some(3));
    assert_eq!(sess.omitted_after, Some(7));
    assert_eq!(sess.started_date.as_deref(), Some("2026-07-01"));
    assert_eq!(sess.started_utc_offset_minutes, Some(0));

    // Extract every middle gap `(left_play_id, right_play_id, left_idx, right_idx, gap_len)`
    // straight from `history.sessions` (zero hand-built cursors!).
    let mut middle_gaps: Vec<(Id, Id, usize, usize, u64)> = Vec::new();
    for pair in sess.plays.windows(2) {
        if let Some(gap_len) = pair[1].omitted_before {
            let left_id = pair[0].play.play.play_id;
            let right_id = pair[1].play.play.play_id;
            let left_idx = pair[0].position.unwrap() as usize;
            let right_idx = pair[1].position.unwrap() as usize;
            assert_eq!((right_idx - left_idx - 1) as u64, gap_len);
            middle_gaps.push((left_id, right_id, left_idx, right_idx, gap_len));
        }
    }
    assert_eq!(middle_gaps.len(), 4);
    assert_eq!(
        middle_gaps.iter().map(|g| g.4).collect::<Vec<_>>(),
        vec![15, 35, 40, 35]
    );

    // Sweep EVERY middle gap from BOTH sides to completion across page sizes 1, 2, 3, 7, 50!
    for &(left_id, right_id, left_idx, right_idx, gap_len) in &middle_gaps {
        let expected_slice = &s1_ids[left_idx + 1..right_idx];
        assert_eq!(expected_slice.len() as u64, gap_len);
        for lim in [1u32, 2, 3, 7, 50] {
            // Left -> right (`afterPlayId` + `untilPlayId`).
            let mut visited_lr = Vec::new();
            let mut anchor = left_id;
            let mut remaining_expected = gap_len;
            loop {
                let page = history
                    .history_session(
                        listener,
                        HistorySessionParams {
                            after_play_id: Some(anchor.into()),
                            until_play_id: Some(right_id.into()),
                            subject: Some(star.clone()),
                            limit: Some(lim),
                            ..HistorySessionParams::default()
                        },
                        TODAY,
                    )
                    .unwrap();
                assert_eq!(page.omitted_before, Some(0));
                assert_eq!(page.older_play_id, None);
                assert_eq!(page.session_start_play_id, Some(s1_ids[0]));
                assert_eq!(page.started_date.as_deref(), Some("2026-07-01"));
                assert_eq!(page.started_utc_offset_minutes, Some(0));
                assert_eq!(page.ended_at_ms, None);
                remaining_expected -= page.plays.len() as u64;
                assert_eq!(page.omitted_after, Some(remaining_expected));
                for row in &page.plays {
                    assert_eq!(row.matched, Some(false));
                    visited_lr.push(row.play.play.play_id);
                }
                if remaining_expected == 0 {
                    assert_eq!(page.newer_play_id, None);
                    break;
                }
                let next_anchor = page.newer_play_id.expect("more plays remain in gap");
                assert_eq!(next_anchor, page.plays.last().unwrap().play.play.play_id);
                anchor = next_anchor;
            }
            assert_eq!(
                visited_lr, expected_slice,
                "L->R gap {left_idx}..{right_idx} lim={lim}"
            );

            // Right -> left (`beforePlayId` + `untilPlayId`).
            let mut visited_rl = Vec::new();
            let mut anchor = right_id;
            let mut remaining_expected = gap_len;
            loop {
                let page = history
                    .history_session(
                        listener,
                        HistorySessionParams {
                            before_play_id: Some(anchor.into()),
                            until_play_id: Some(left_id.into()),
                            subject: Some(star.clone()),
                            limit: Some(lim),
                            ..HistorySessionParams::default()
                        },
                        TODAY,
                    )
                    .unwrap();
                assert_eq!(page.omitted_after, Some(0));
                assert_eq!(page.newer_play_id, None);
                assert_eq!(page.session_start_play_id, Some(s1_ids[0]));
                assert_eq!(page.started_date.as_deref(), Some("2026-07-01"));
                assert_eq!(page.started_utc_offset_minutes, Some(0));
                remaining_expected -= page.plays.len() as u64;
                assert_eq!(page.omitted_before, Some(remaining_expected));
                for row in page.plays.iter().rev() {
                    assert_eq!(row.matched, Some(false));
                    visited_rl.push(row.play.play.play_id);
                }
                if remaining_expected == 0 {
                    assert_eq!(page.older_play_id, None);
                    break;
                }
                let next_anchor = page.older_play_id.expect("more plays remain in gap");
                assert_eq!(next_anchor, page.plays.first().unwrap().play.play.play_id);
                anchor = next_anchor;
            }
            visited_rl.reverse();
            assert_eq!(
                visited_rl, expected_slice,
                "R->L gap {left_idx}..{right_idx} lim={lim}"
            );
        }
    }

    // Leading and trailing gaps expanded in place without `untilPlayId`.
    let lead = history
        .history_session(
            listener,
            HistorySessionParams {
                before_play_id: Some(sess.plays[0].play.play.play_id.into()),
                subject: Some(star.clone()),
                limit: Some(2),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(
        lead.plays
            .iter()
            .map(|p| p.play.play.play_id)
            .collect::<Vec<_>>(),
        vec![s1_ids[1], s1_ids[2]]
    );
    assert_eq!(lead.omitted_before, Some(1));
    assert_eq!(lead.older_play_id, Some(s1_ids[1]));
    let lead2 = history
        .history_session(
            listener,
            HistorySessionParams {
                before_play_id: lead.older_play_id.map(Into::into),
                subject: Some(star.clone()),
                limit: Some(2),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(
        lead2
            .plays
            .iter()
            .map(|p| p.play.play.play_id)
            .collect::<Vec<_>>(),
        vec![s1_ids[0]]
    );
    assert_eq!(lead2.omitted_before, Some(0));
    assert_eq!(lead2.older_play_id, None);

    let trail = history
        .history_session(
            listener,
            HistorySessionParams {
                after_play_id: Some(sess.plays.last().unwrap().play.play.play_id.into()),
                subject: Some(star.clone()),
                limit: Some(4),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(trail.plays.len(), 4);
    assert_eq!(trail.omitted_after, Some(3));
    assert!(trail.ended_at_ms.is_some());
    let trail2 = history
        .history_session(
            listener,
            HistorySessionParams {
                after_play_id: trail.newer_play_id.map(Into::into),
                subject: Some(star.clone()),
                limit: Some(4),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(trail2.plays.len(), 3);
    assert_eq!(trail2.omitted_after, Some(0));
    assert_eq!(trail2.newer_play_id, None);
    assert!(trail2.ended_at_ms.is_some());

    // Adjacent plays (`untilPlayId` is immediately next/prev) -> empty page, omitted=0, no anchors.
    let adj_fwd = history
        .history_session(
            listener,
            HistorySessionParams {
                after_play_id: Some(s1_ids[26].into()),
                until_play_id: Some(s1_ids[27].into()),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(adj_fwd.plays.is_empty());
    assert_eq!(adj_fwd.omitted_before, Some(0));
    assert_eq!(adj_fwd.omitted_after, Some(0));
    assert!(adj_fwd.older_play_id.is_none() && adj_fwd.newer_play_id.is_none());

    // Cross-session `untilPlayId`: stops cleanly at session 1's end, never leaking session 2.
    let cross = history
        .history_session(
            listener,
            HistorySessionParams {
                after_play_id: Some(s1_ids[157].into()),
                until_play_id: Some(s2_ids[2].into()),
                limit: Some(50),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(
        cross
            .plays
            .iter()
            .map(|p| p.play.play.play_id)
            .collect::<Vec<_>>(),
        vec![s1_ids[158], s1_ids[159]]
    );
    assert_eq!(cross.omitted_after, Some(0));
    assert_eq!(cross.newer_play_id, None);
    assert!(cross.ended_at_ms.is_some());

    // Invalid `untilPlayId` cases: wrong side, equal, undated, missing.
    for bad in [
        HistorySessionParams {
            after_play_id: Some(s1_ids[20].into()),
            until_play_id: Some(s1_ids[10].into()),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            after_play_id: Some(s1_ids[20].into()),
            until_play_id: Some(s1_ids[20].into()),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            before_play_id: Some(s1_ids[10].into()),
            until_play_id: Some(s1_ids[20].into()),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            after_play_id: Some(undated_id.into()),
            until_play_id: Some(s1_ids[0].into()),
            ..HistorySessionParams::default()
        },
        HistorySessionParams {
            after_play_id: Some(s1_ids[0].into()),
            until_play_id: Some(undated_id.into()),
            ..HistorySessionParams::default()
        },
    ] {
        assert!(matches!(
            history.history_session(listener, bad, TODAY),
            Err(Error::Invalid(_))
        ));
    }
    assert!(matches!(
        history.history_session(
            listener,
            HistorySessionParams {
                after_play_id: Some(s1_ids[0].into()),
                until_play_id: Some(Id::from_bytes([0xee; 16]).into()),
                ..HistorySessionParams::default()
            },
            TODAY,
        ),
        Err(Error::NotFound(_))
    ));

    // 2. Over-`MAX_SESSION_WALK` middle gap (5,000-play session, gap of 4,979 plays between
    //    index 10 and index 4,990): omits remaining count while > 4,096 away, then reports
    //    exact count as soon as remaining <= 4,096!
    let base_5k = ritornel_domain::history::start_of_day_ms(20260710, "UTC").unwrap();
    let ids_5k: Vec<Id> = (0..5000usize)
        .map(|i| {
            let mut bytes = [0u8; 16];
            bytes[0] = 0x94;
            bytes[14..16].copy_from_slice(&(i as u16).to_be_bytes());
            Id::from_bytes(bytes)
        })
        .collect();
    let ids_5k_seed = ids_5k.clone();
    library
        .write(
            WriteRequest {
                method: "test.seed_5k_gap",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                let rev = write.rev();
                let lkey: i64 = c.query_row("SELECT id FROM listener LIMIT 1", [], |r| r.get(0))?;
                let mut stmt = c.prepare(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, event_at_ms, time_anchor, clock_basis,
                        zone_name, zone_basis, utc_offset_minutes, local_date_ymd,
                        local_hour, local_dow, calendar_basis, evidence_class,
                        played_ms, track_duration_ms, outcome, counts, count_basis,
                        play_rule_version, grouper_version, excluded, is_ours, rev)
                     VALUES (?1, ?2, ?3, 'start', 'source_utc', 'UTC', 'assumed', 0,
                             20260710, 0, 5, 'zone', 'observed',
                             60000, 60000, 'listened', 1, 'source_verdict', 2, 7, 0, 0, ?4)",
                )?;
                for (i, id) in ids_5k_seed.iter().enumerate() {
                    let at = base_5k + (i as i64) * 60_000;
                    stmt.execute((id.as_bytes().as_slice(), lkey, at, rev))?;
                }
                Ok(String::new())
            },
        )
        .unwrap();

    // Forward: 4,979 plays between 10 and 4,990. Page 1 takes 500 -> 4,479 > 4,096 -> None.
    let f1 = history
        .history_session(
            listener,
            HistorySessionParams {
                after_play_id: Some(ids_5k[10].into()),
                until_play_id: Some(ids_5k[4990].into()),
                limit: Some(500),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(f1.plays.len(), 500);
    assert_eq!(f1.omitted_before, Some(0));
    assert_eq!(f1.omitted_after, None);
    assert_eq!(f1.newer_play_id, Some(ids_5k[510]));
    // Page 2 takes 500 -> 3,979 <= 4,096 -> exact Some(3979)!
    let f2 = history
        .history_session(
            listener,
            HistorySessionParams {
                after_play_id: Some(ids_5k[510].into()),
                until_play_id: Some(ids_5k[4990].into()),
                limit: Some(500),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(f2.plays.len(), 500);
    assert_eq!(f2.omitted_after, Some(3979));

    // Backward: Page 1 takes 500 -> 4,479 > 4,096 -> None. Page 2 -> exact Some(3979)!
    let b1 = history
        .history_session(
            listener,
            HistorySessionParams {
                before_play_id: Some(ids_5k[4990].into()),
                until_play_id: Some(ids_5k[10].into()),
                limit: Some(500),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(b1.plays.len(), 500);
    assert_eq!(b1.omitted_after, Some(0));
    assert_eq!(b1.omitted_before, None);
    assert_eq!(b1.older_play_id, Some(ids_5k[4490]));
    let b2 = history
        .history_session(
            listener,
            HistorySessionParams {
                before_play_id: Some(ids_5k[4490].into()),
                until_play_id: Some(ids_5k[10].into()),
                limit: Some(500),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(b2.plays.len(), 500);
    assert_eq!(b2.omitted_before, Some(3979));
}

#[test]
fn session_started_date_and_utc_offset_across_dst_transitions() {
    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "America/New_York");
    let account = rig.account;

    // 1. Fall-back DST (America/New_York: 2025-11-02 02:00 EDT (-240) -> 01:00 EST (-300)):
    //    Session starts at 2025-11-02 00:30 EDT = 2025-11-02T04:30:00Z (-240 min).
    //    Formatting startedAtMs using the later loaded play's -300 offset would give
    //    2025-11-01 23:30 (the WRONG calendar date!).
    //    Put 10 filler plays 15 minutes apart so the matching play lands at 02:00 EST (-300)
    //    and leading plays before the DST change are omitted in `history.sessions`.
    let fb_start_ms = 1_762_057_800_000i64; // 2025-11-02T04:30:00Z
    let mut scrobbles = Vec::new();
    let mut seq = 1u64;
    for i in 0..12i64 {
        let artist = if i == 11 { "Dst Star" } else { "Dst Filler" };
        scrobbles.push(scrobble(
            fb_start_ms + i * 15 * MINUTE,
            artist,
            Some("Dst LP"),
            "Track",
            seq,
        ));
        seq += 1;
    }

    // 2. Spring-forward DST (America/New_York: 2025-03-09 02:00 EST (-300) -> 03:00 EDT (-240)):
    //    Session starts at 2025-03-08 23:30 EST = 2025-03-09T04:30:00Z (-300 min).
    //    Formatting startedAtMs using the later loaded play's -240 offset would give
    //    2025-03-09 00:30 (the WRONG calendar date!).
    //    Put 14 plays 15 minutes apart so the match lands at 03:45 EDT (-240) and
    //    even the first loaded neighbour (i = 11, 07:15Z = 03:15 EDT) is post-DST.
    let sf_start_ms = 1_741_494_600_000i64; // 2025-03-09T04:30:00Z
    for i in 0..14i64 {
        let artist = if i == 13 { "Dst Star" } else { "Dst Filler" };
        scrobbles.push(scrobble(
            sf_start_ms + i * 15 * MINUTE,
            artist,
            Some("Dst LP"),
            "Track",
            seq,
        ));
        seq += 1;
    }

    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(scrobbles, sf_start_ms - DAY, NOW),
            full: false,
        })
        .unwrap();

    let dst_star = HistorySubject::artist_key("dst star".into());
    let listed = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(dst_star.clone()),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(listed.sessions.len(), 2);

    // Session 0: Spring-forward (2025-03-08 23:30 EST -> 2025-03-09 03:45 EDT).
    let sf = &listed.sessions[0];
    assert_eq!(sf.omitted_before, Some(11));
    assert_eq!(sf.plays[0].play.play.offset_minutes, Some(-240));
    assert_eq!(sf.started_at_ms, Some(sf_start_ms));
    assert_eq!(sf.started_date.as_deref(), Some("2025-03-08"));
    assert_eq!(sf.started_utc_offset_minutes, Some(-300));

    // Session 1: Fall-back (2025-11-02 00:30 EDT -> 2025-11-02 02:15 EST).
    let fb = &listed.sessions[1];
    assert_eq!(fb.omitted_before, Some(9));
    assert_eq!(fb.plays[0].play.play.offset_minutes, Some(-300));
    assert_eq!(fb.started_at_ms, Some(fb_start_ms));
    assert_eq!(fb.started_date.as_deref(), Some("2025-11-02"));
    assert_eq!(fb.started_utc_offset_minutes, Some(-240));

    // `history.session` initial open and `beforePlayId`/`afterPlayId` anchor pages
    // carry the exact same `startedDate` and `startedUtcOffsetMinutes`.
    for (sess, exp_date, exp_off) in [(sf, "2025-03-08", -300), (fb, "2025-11-02", -240)] {
        let last_id = sess.plays.last().unwrap().play.play.play_id;
        let open = history
            .history_session(
                listener,
                HistorySessionParams {
                    play_id: Some(last_id.into()),
                    subject: Some(dst_star.clone()),
                    limit: Some(5),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(open.started_date.as_deref(), Some(exp_date));
        assert_eq!(open.started_utc_offset_minutes, Some(exp_off));

        let back = history
            .history_session(
                listener,
                HistorySessionParams {
                    before_play_id: Some(last_id.into()),
                    subject: Some(dst_star.clone()),
                    limit: Some(3),
                    ..HistorySessionParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(back.started_date.as_deref(), Some(exp_date));
        assert_eq!(back.started_utc_offset_minutes, Some(exp_off));
    }

    // Zoneless session start: `startedAtMs` present, `startedDate` and
    // `startedUtcOffsetMinutes` omitted.
    let first_sf_id = sf.session_start_play_id.unwrap();
    library
        .write(
            WriteRequest {
                method: "test.make_sf_start_zoneless",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                w.connection().execute(
                    "UPDATE play_event
                     SET local_date_ymd = NULL, local_hour = NULL, local_dow = NULL,
                         zone_name = NULL, utc_offset_minutes = NULL
                     WHERE public_uuid = ?1",
                    [first_sf_id.as_bytes().as_slice()],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let after_zl = history
        .history_sessions(
            listener,
            HistorySessionsParams {
                scope: Some(HistoryScope {
                    subject: Some(dst_star),
                    ..HistoryScope::default()
                }),
                ..HistorySessionsParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(after_zl.sessions[0].started_at_ms, Some(sf_start_ms));
    assert_eq!(after_zl.sessions[0].started_date, None);
    assert_eq!(after_zl.sessions[0].started_utc_offset_minutes, None);
}

#[test]
fn series_by_day_hour_without_when_matches_span_for_artists_albums_and_songs() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    // Bound library record (`rig()` seeds "Moss Arcade" / "Tin Weather" /
    // "Paper Kites") + unbound scrobbles, including the exact 2025-11-01
    // 01:00 UTC repro and plays across multiple hours and days.
    let nov1_01 = 1_761_958_800_000i64; // 2025-11-01T01:00:00Z
    let nov1_14 = nov1_01 + 13 * HOUR; // 2025-11-01T14:00:00Z
    let nov2_09 = nov1_01 + DAY + 8 * HOUR; // 2025-11-02T09:00:00Z

    let recs = vec![
        record(nov1_01, "Moss Arcade", "Paper Kites", 1),
        record(nov1_01 + 10 * MINUTE, "Moss Arcade", "Paper Kites", 2),
        record(nov1_14, "Moss Arcade", "Paper Kites", 3),
        record(nov2_09, "Moss Arcade", "Paper Kites", 4),
        scrobble(nov1_01, "Free Band", Some("Free LP"), "Free Track", 5),
        scrobble(nov1_14, "Free Band", Some("Free LP"), "Free Track", 6),
        scrobble(
            nov2_09 + 5 * MINUTE,
            "Free Band",
            Some("Free LP"),
            "Free Track",
            7,
        ),
    ];
    rig.ingest(&batch(recs, nov1_01 - DAY, NOW));

    // Confirm the fixture plays actually bound to a library recording (4 bound,
    // 3 unbound) so the bound `seriesBy: day_hour` path is genuinely exercised.
    let (bound_plays, unbound_plays): (i64, i64) = rig
        .library
        .read(|c| {
            let bound: i64 = c.query_row(
                "SELECT count(*) FROM play_event WHERE recording_id IS NOT NULL",
                [],
                |r| r.get(0),
            )?;
            let unbound: i64 = c.query_row(
                "SELECT count(*) FROM play_event WHERE recording_id IS NULL",
                [],
                |r| r.get(0),
            )?;
            Ok((bound, unbound))
        })
        .unwrap();
    assert_eq!((bound_plays, unbound_plays), (4, 3));

    let date_scope = |subject: Option<HistorySubject>| {
        Some(HistoryScope {
            from_date: Some("2025-11-01".to_owned()),
            to_date: Some("2025-11-02".to_owned()),
            time_of_week: None,
            subject,
        })
    };
    let span_series = |subject: HistorySubject| -> Vec<PeriodPlays> {
        history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: date_scope(Some(subject)),
                    by: SpanGranularity::DayHour,
                    top: None,
                    layers: None,
                },
                TODAY,
            )
            .unwrap()
            .buckets
            .into_iter()
            .map(|b| PeriodPlays {
                period: b.period,
                plays: b.plays,
            })
            .collect()
    };

    let artists = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: date_scope(None),
                series_by: Some(SpanGranularity::DayHour),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(artists.artists.len(), 2);
    for row in &artists.artists {
        let series = row.heard.series.as_ref().expect("artist day_hour series");
        assert!(!series.is_empty(), "artist series must not be empty");
        assert_eq!(series, &span_series(row.subject.clone().unwrap()));
    }

    let albums = history
        .heard_albums(
            listener,
            HeardListParams {
                scope: date_scope(None),
                series_by: Some(SpanGranularity::DayHour),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(albums.albums.len(), 2);
    assert!(
        albums.albums.iter().any(|r| matches!(
            r.subject,
            Some(HistorySubject::Album { album: Some(_), .. })
        )),
        "expected a bound library album subject"
    );
    for row in &albums.albums {
        let series = row.heard.series.as_ref().expect("album day_hour series");
        assert!(!series.is_empty(), "album series must not be empty");
        assert_eq!(series, &span_series(row.subject.clone().unwrap()));
    }

    // Dated unscoped `history.songs` (hits `load_song_series` without `timeOfWeek`).
    let songs = history
        .heard_songs(
            listener,
            HeardListParams {
                scope: date_scope(None),
                series_by: Some(SpanGranularity::DayHour),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(songs.songs.len(), 2);
    assert!(
        songs.songs.iter().any(|r| matches!(
            r.subject,
            HistorySubject::Song {
                recording_id: Some(_),
                ..
            }
        )),
        "expected a bound library song subject"
    );
    for row in &songs.songs {
        let series = row.heard.series.as_ref().expect("song day_hour series");
        assert!(
            !series.is_empty(),
            "song day_hour series without when must not be empty: {:?}",
            row.subject
        );
        assert_eq!(series, &span_series(row.subject.clone()));
    }

    // Filtered unscoped `history.songs` (hits `songs_two_pass` without `timeOfWeek`).
    let songs_filtered = history
        .heard_songs(
            listener,
            HeardListParams {
                scope: date_scope(None),
                filter: Some(HeardFilter::New),
                series_by: Some(SpanGranularity::DayHour),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(songs_filtered.songs, songs.songs);
}

#[test]
fn empty_key_unbound_song_artist_and_album_stay_in_totals_and_never_emit_subjects() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    let t0 = 1_762_000_000_000i64; // 2025-11-01
    // Real import path: a play with an empty artist and a non-empty title,
    // immediately following a normal song in the same listening session.
    rig.ingest(&batch(
        vec![
            scrobble(t0, "Real Artist", Some("Real Album"), "Real Opening", 1),
            scrobble(t0 + 4 * MINUTE, "", None, "Untitled Air", 2),
            scrobble(
                t0 + 8 * MINUTE,
                "Real Artist",
                Some("Real Album"),
                "Real Closing",
                3,
            ),
        ],
        t0 - DAY,
        NOW,
    ));

    let assert_no_empty_subject = |s: &HistorySubject| match s {
        HistorySubject::Artist { key: Some(k), .. } => assert!(!k.is_empty()),
        HistorySubject::Album {
            artist_key: Some(ak),
            key: Some(k),
            ..
        } => {
            assert!(!ak.is_empty());
            assert!(!k.is_empty());
        }
        HistorySubject::Song {
            artist_key: Some(ak),
            title_key: Some(tk),
            ..
        } => {
            assert!(!ak.is_empty());
            assert!(!tk.is_empty());
        }
        _ => {}
    };

    // 1. Listening totals keep the artistless play (`3` plays total).
    let stream = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(stream.total.iter().sum::<u64>(), 3);

    for top_kind in [
        None,
        Some(SpanTopKind::Artists),
        Some(SpanTopKind::Albums),
        Some(SpanTopKind::Songs),
    ] {
        let span = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: None,
                    by: SpanGranularity::Year,
                    top: top_kind.map(|kind| SpanTopParams {
                        kind,
                        limit: Some(5),
                    }),
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(span.plays, 3);
        for b in &span.buckets {
            if let Some(top) = &b.top {
                for item in top {
                    assert_no_empty_subject(&item.subject);
                    assert_ne!(item.name, "Untitled Air");
                }
            }
        }
    }

    // 2. Ranked lists (All time & dated) omit the artistless song completely.
    for scope in [
        None,
        Some(HistoryScope {
            from_date: Some("2025-11-01".to_owned()),
            to_date: Some("2025-11-02".to_owned()),
            ..HistoryScope::default()
        }),
    ] {
        let songs = history
            .heard_songs(
                listener,
                HeardListParams {
                    scope: scope.clone(),
                    ..HeardListParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(songs.total, 2);
        assert_eq!(songs.songs.len(), 2);
        for s in &songs.songs {
            assert_no_empty_subject(&s.subject);
            assert_ne!(s.title, "Untitled Air");
        }
        let search = history
            .history_search(
                listener,
                HistorySearchParams {
                    query: "untitled".to_owned(),
                    scope,
                    limit: Some(10),
                },
                TODAY,
            )
            .unwrap();
        assert!(search.songs.is_empty());
        assert_eq!(search.totals.songs, 0);
    }

    // 3. `history.neighbors`: the artistless counted play stops the walk
    //    without emitting an empty-key neighbour or skipping to "Real Closing".
    let opening_subj = HistorySubject::song_keys("real artist".into(), "real opening".into());
    let next_nb = history
        .history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(opening_subj),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: Some(10),
                offset: None,
            },
            TODAY,
        )
        .unwrap();
    assert!(next_nb.songs.is_empty());
    assert_eq!(next_nb.total, 0);

    // 4. Play logs & sessions still show the play with no song/artist subject.
    let plays = history
        .history_plays(listener, HistoryPlaysParams::default(), TODAY)
        .unwrap();
    assert_eq!(plays.plays.len(), 3);
    let mid = &plays.plays[1];
    assert_eq!(mid.play.title.as_deref(), Some("Untitled Air"));
    assert!(mid.play.song_subject.is_none());
    assert!(mid.play.artist_subject.is_none());
    assert!(!mid.first_song_play);
    assert!(!mid.first_artist_play);

    let sessions = history
        .history_sessions(listener, HistorySessionsParams::default(), TODAY)
        .unwrap();
    assert_eq!(sessions.sessions.len(), 1);
    assert_eq!(sessions.sessions[0].play_count, Some(3));
    assert!(
        sessions.sessions[0].plays[1]
            .play
            .play
            .song_subject
            .is_none()
    );

    let opened = history
        .history_session(
            listener,
            HistorySessionParams {
                play_id: Some(mid.play.play_id.into()),
                ..HistorySessionParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(opened.plays.len(), 3);
    assert!(opened.plays[1].play.play.song_subject.is_none());

    // 5. Rows written straight to the database: empty-key unbound `heard_artist` and
    //    empty-key unbound `heard_album` also stay in totals and never emit
    //    empty-key subjects anywhere.
    let mid_play_id = mid.play.play_id;
    rig.library
        .write(
            WriteRequest {
                method: "test.empty_key_heard_rows",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                let rev = w.rev();
                let conn = w.connection();
                conn.execute(
                    "INSERT INTO heard_artist (name_key, name, rev) VALUES ('', '!!!', ?1)",
                    [rev],
                )?;
                let empty_ha: i64 = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO heard_album (heard_artist_id, name_key, name, rev)
                     VALUES (?1, '', '???', ?2)",
                    (empty_ha, rev),
                )?;
                let empty_alb: i64 = conn.last_insert_rowid();
                let mid_pe: i64 = conn.query_row(
                    "SELECT id FROM play_event WHERE public_uuid = ?1",
                    [mid_play_id.as_bytes().as_slice()],
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted,
                        local_date_ymd, event_at_ms, spelling, rev)
                     SELECT ?1, id, listener_id,
                            CASE WHEN counts = 1 AND excluded = 0 THEN 1 ELSE 0 END,
                            local_date_ymd, event_at_ms, '!!!', ?2
                     FROM play_event WHERE id = ?3",
                    (empty_ha, rev, mid_pe),
                )?;
                conn.execute(
                    "UPDATE play_event SET heard_album_id = ?1 WHERE id = ?2",
                    (empty_alb, mid_pe),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let artists = history
        .heard_artists(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert_eq!(artists.total, 1);
    for a in &artists.artists {
        assert!(!a.key.is_empty());
        assert_no_empty_subject(a.subject.as_ref().unwrap());
    }
    let albums = history
        .heard_albums(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert_eq!(albums.total, 1);
    for a in &albums.albums {
        assert!(!a.key.is_empty());
        assert!(!a.artist_key.is_empty());
        assert_no_empty_subject(a.subject.as_ref().unwrap());
    }
    let songs = history
        .heard_songs(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert_eq!(songs.total, 2);
    let span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Year,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Albums,
                    limit: Some(5),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(span.plays, 3);
    for b in &span.buckets {
        for item in b.top.as_deref().unwrap_or(&[]) {
            assert_no_empty_subject(&item.subject);
        }
    }
    let plays_after = history
        .history_plays(listener, HistoryPlaysParams::default(), TODAY)
        .unwrap();
    let mid_after = &plays_after.plays[1];
    assert!(mid_after.play.artist_subject.is_none());
    assert!(mid_after.play.album_subject.is_none());
    assert!(mid_after.play.song_subject.is_none());
    assert!(!mid_after.first_artist_play);
    assert!(!mid_after.first_song_play);
}

#[test]
fn history_stream_runs_through_latest_eligible_play_month_across_month_and_year_rollover() {
    // Case A: UTC 30 Nov 2025 20:00 with Asia/Tokyo plays at 29 Nov 20:00 UTC
    // (30 Nov JST -> 2025-11) and 30 Nov 19:00 UTC (01 Dec JST -> 2025-12).
    {
        let rig = rig();
        let history = rig.library.history();
        let listener = history.default_listener().unwrap().unwrap();
        set_zone(&rig.library, listener, "Asia/Tokyo");

        let nov29_20z = 1_764_446_400_000i64; // 2025-11-29T20:00:00Z
        let nov30_19z = 1_764_529_200_000i64; // 2025-11-30T19:00:00Z
        let nov30_20z = 1_764_532_800_000i64; // 2025-11-30T20:00:00Z
        let today = Today {
            now_ms: nov30_20z,
            year: 2025,
            month: 11,
            date: 20251130,
        };
        rig.ingest(&batch(
            vec![
                scrobble(nov29_20z, "Tokyo Band", Some("Midnight"), "Track One", 1),
                scrobble(nov30_19z, "Tokyo Band", Some("Midnight"), "Track Two", 2),
            ],
            nov29_20z - DAY,
            nov30_20z,
        ));

        let stream = history.history_stream(listener, today).unwrap();
        assert_eq!(stream.from_month.as_deref(), Some("2025-11"));
        assert_eq!(stream.months, 2);
        assert_eq!(stream.total, vec![1, 1]);

        let span = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: None,
                    by: SpanGranularity::Month,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        let span_months: Vec<(&str, u64)> = span
            .buckets
            .iter()
            .map(|b| (b.period.as_str(), b.plays))
            .collect();
        assert_eq!(span_months, vec![("2025-11", 1), ("2025-12", 1)]);
    }

    // Case B: Year rollover — UTC 31 Dec 2025 20:00 with Asia/Tokyo plays at
    // 30 Dec 20:00 UTC (31 Dec JST -> 2025-12) and 31 Dec 19:00 UTC (01 Jan
    // 2026 JST -> 2026-01).
    {
        let rig = rig();
        let history = rig.library.history();
        let listener = history.default_listener().unwrap().unwrap();
        set_zone(&rig.library, listener, "Asia/Tokyo");

        let dec30_20z = 1_767_124_800_000i64; // 2025-12-30T20:00:00Z
        let dec31_19z = 1_767_207_600_000i64; // 2025-12-31T19:00:00Z
        let dec31_20z = 1_767_211_200_000i64; // 2025-12-31T20:00:00Z
        let today = Today {
            now_ms: dec31_20z,
            year: 2025,
            month: 12,
            date: 20251231,
        };
        rig.ingest(&batch(
            vec![
                scrobble(dec30_20z, "New Year Band", Some("Eve"), "Countdown", 1),
                scrobble(dec31_19z, "New Year Band", Some("Eve"), "First Light", 2),
            ],
            dec30_20z - DAY,
            dec31_20z,
        ));

        let stream = history.history_stream(listener, today).unwrap();
        assert_eq!(stream.from_month.as_deref(), Some("2025-12"));
        assert_eq!(stream.months, 2);
        assert_eq!(stream.total, vec![1, 1]);

        let span = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: None,
                    by: SpanGranularity::Month,
                    top: None,
                    layers: None,
                },
                today,
            )
            .unwrap();
        let span_months: Vec<(&str, u64)> = span
            .buckets
            .iter()
            .map(|b| (b.period.as_str(), b.plays))
            .collect();
        assert_eq!(span_months, vec![("2025-12", 1), ("2026-01", 1)]);
    }
}

#[test]
fn span_top_items_lists_and_search_agree_on_accented_tie_order() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    // In raw Unicode order `'B' (U+0042) < 'Á' (U+00C1)`, whereas normalised
    // History key order puts `"arbol" < "birch"`.
    let t0 = 1_762_000_000_000i64; // 2025-11-01
    rig.ingest(&batch(
        vec![
            scrobble(t0, "Birch", Some("Birch LP"), "Birch Song", 1),
            scrobble(t0 + 4 * MINUTE, "Árbol", Some("Árbol LP"), "Árbol Song", 2),
            scrobble(
                t0 + 6 * MINUTE,
                "Birch Tied Artist",
                Some("Solo LP 1"),
                "Solo Cut 1",
                3,
            ),
            scrobble(
                t0 + 7 * MINUTE,
                "Árbol Tied Artist",
                Some("Solo LP 2"),
                "Solo Cut 2",
                4,
            ),
            scrobble(
                t0 + 8 * MINUTE,
                "Shared Band",
                Some("Birch Tied Album"),
                "Birch Tied Track",
                5,
            ),
            scrobble(
                t0 + 12 * MINUTE,
                "Shared Band",
                Some("Árbol Tied Album"),
                "Árbol Tied Track",
                6,
            ),
        ],
        t0 - DAY,
        NOW,
    ));

    let scope_nov = Some(HistoryScope {
        from_date: Some("2025-11-01".to_owned()),
        to_date: Some("2025-11-30".to_owned()),
        ..HistoryScope::default()
    });

    // 1. Artists: "Shared Band" (2 plays) first, then tied 1-play artists
    //    ordered by normalised key ("arbol" < "arbol tied artist" < "birch" < "birch tied artist").
    let list_artists = history
        .heard_artists(
            listener,
            HeardListParams {
                scope: scope_nov.clone(),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let span_artists = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: scope_nov.clone(),
                by: SpanGranularity::Month,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Artists,
                    limit: Some(5),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let search_tied_artists = history
        .history_search(
            listener,
            HistorySearchParams {
                query: "tied artist".to_owned(),
                scope: scope_nov.clone(),
                limit: Some(5),
            },
            TODAY,
        )
        .unwrap();
    let list_artist_subjs: Vec<_> = list_artists
        .artists
        .iter()
        .map(|a| a.subject.clone().unwrap())
        .collect();
    let span_artist_subjs: Vec<_> = span_artists.buckets[0]
        .top
        .as_ref()
        .unwrap()
        .iter()
        .map(|t| t.subject.clone())
        .collect();
    assert_eq!(span_artist_subjs, list_artist_subjs);
    assert_eq!(list_artists.artists[1].name, "Árbol");
    assert_eq!(list_artists.artists[2].name, "Árbol Tied Artist");
    assert_eq!(list_artists.artists[3].name, "Birch");
    assert_eq!(list_artists.artists[4].name, "Birch Tied Artist");
    assert_eq!(
        search_tied_artists
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Árbol Tied Artist", "Birch Tied Artist"]
    );

    // 2. Albums under "Shared Band": "Árbol Tied Album" before "Birch Tied Album".
    let shared_scope = Some(HistoryScope {
        from_date: Some("2025-11-01".to_owned()),
        to_date: Some("2025-11-30".to_owned()),
        subject: Some(HistorySubject::artist_key("shared band".into())),
        ..HistoryScope::default()
    });
    let list_albums = history
        .heard_albums(
            listener,
            HeardListParams {
                scope: shared_scope.clone(),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let span_albums = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: shared_scope.clone(),
                by: SpanGranularity::Month,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Albums,
                    limit: Some(1),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let search_tied_albums = history
        .history_search(
            listener,
            HistorySearchParams {
                query: "tied album".to_owned(),
                scope: scope_nov.clone(),
                limit: Some(5),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(list_albums.albums[0].name, "Árbol Tied Album");
    assert_eq!(
        span_albums.buckets[0].top.as_ref().unwrap()[0].subject,
        list_albums.albums[0].subject.clone().unwrap()
    );
    assert_eq!(
        search_tied_albums
            .albums
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Árbol Tied Album", "Birch Tied Album"]
    );

    // 3. Songs under "Shared Band": "Árbol Tied Track" before "Birch Tied Track".
    let list_songs = history
        .heard_songs(
            listener,
            HeardListParams {
                scope: shared_scope.clone(),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    let span_songs = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: shared_scope,
                by: SpanGranularity::Month,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Songs,
                    limit: Some(1),
                }),
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    let search_tied_songs = history
        .history_search(
            listener,
            HistorySearchParams {
                query: "tied track".to_owned(),
                scope: scope_nov,
                limit: Some(5),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(list_songs.songs[0].title, "Árbol Tied Track");
    assert_eq!(
        span_songs.buckets[0].top.as_ref().unwrap()[0].subject,
        list_songs.songs[0].subject
    );
    assert_eq!(
        search_tied_songs
            .songs
            .iter()
            .map(|s| s.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Árbol Tied Track", "Birch Tied Track"]
    );
}

#[test]
fn limit_zero_refused_on_v20_reads_and_preserved_on_pre_v20_reads() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");
    let t0 = 1_762_000_000_000i64;
    rig.ingest(&batch(
        vec![scrobble(
            t0,
            "Limit Band",
            Some("Limit LP"),
            "Limit Song",
            1,
        )],
        t0 - DAY,
        NOW,
    ));
    let song_subj = HistorySubject::song_keys("limit band".into(), "limit song".into());
    let first_play_id = history
        .history_plays(listener, HistoryPlaysParams::default(), TODAY)
        .unwrap()
        .plays[0]
        .play
        .play_id;

    // Pre-v20 RPCs `history.artists` and `history.albums` keep accepting 0.
    let artists_zero = history
        .heard_artists(
            listener,
            HeardListParams {
                limit: Some(0),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(artists_zero.artists.is_empty());
    assert_eq!(artists_zero.total, 1);

    let albums_zero = history
        .heard_albums(
            listener,
            HeardListParams {
                limit: Some(0),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(albums_zero.albums.is_empty());
    assert_eq!(albums_zero.total, 1);

    // Every contract-20 RPC refuses `limit: Some(0)` (and `top_limit: Some(0)`).
    assert!(matches!(
        history.heard_songs(
            listener,
            HeardListParams {
                limit: Some(0),
                ..HeardListParams::default()
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.history_plays(
            listener,
            HistoryPlaysParams {
                limit: Some(0),
                ..HistoryPlaysParams::default()
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.history_sessions(
            listener,
            HistorySessionsParams {
                limit: Some(0),
                ..HistorySessionsParams::default()
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.history_session(
            listener,
            HistorySessionParams {
                play_id: Some(first_play_id.into()),
                limit: Some(0),
                ..HistorySessionParams::default()
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(song_subj),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: Some(0),
                offset: None,
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.history_search(
            listener,
            HistorySearchParams {
                query: "limit".to_owned(),
                scope: None,
                limit: Some(0),
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        history.history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Month,
                top: Some(SpanTopParams {
                    kind: SpanTopKind::Artists,
                    limit: Some(0)
                }),
                layers: None,
            },
            TODAY,
        ),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn span_bucket_first_and_last_utc_offset_minutes_across_travel_dst_and_all_paths() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();

    // 1. Travel on 2025-07-15: America/New_York (-240 EDT) in the morning,
    //    Europe/London (+60 BST) in the evening.
    // 2. DST spring-forward day 2025-03-09 in America/New_York: 01:30 EST (-300)
    //    and 22:15 EDT (-240).
    // 3. DST fall-back day 2025-11-02 in America/New_York: 01:15 EDT (-240) and
    //    01:45 EST (-300) in the SAME `2025-11-02T01` day_hour bucket, plus
    //    17:20 EST (-300).
    let mar09_00z = 1_741_478_400_000i64; // 2025-03-09T00:00:00Z
    let mar09_first = mar09_00z + 6 * HOUR + 30 * MINUTE; // 01:30 EST (-300)
    // 2025-03-10T02:15Z -> 2025-03-09 22:15 EDT (-240)
    let mar09_last = mar09_00z + 26 * HOUR + 15 * MINUTE;

    let jul15_00z = 1_752_537_600_000i64; // 2025-07-15T00:00:00Z
    let jul15_ny = jul15_00z + 13 * HOUR + 10 * MINUTE; // 09:10 EDT (-240)
    let jul15_switch = jul15_00z + 16 * HOUR; // zone change to Europe/London (+60 BST)
    let jul15_lon = jul15_00z + 20 * HOUR + 40 * MINUTE; // 21:40 BST (+60)
    let jul16_switch = jul15_00z + DAY; // back to America/New_York

    let nov02_00z = 1_762_041_600_000i64; // 2025-11-02T00:00:00Z
    let nov02_edt = nov02_00z + 5 * HOUR + 15 * MINUTE; // 01:15 EDT (-240)
    let nov02_est = nov02_00z + 6 * HOUR + 45 * MINUTE; // 01:45 EST (-300)
    let nov02_eve = nov02_00z + 22 * HOUR + 20 * MINUTE; // 17:20 EST (-300)

    history
        .set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: None,
                client: None,
            },
            listener,
            None,
            vec![
                ZonePeriodRow {
                    zone_name: "America/New_York".to_owned(),
                    from_ms: None,
                    to_ms: Some(jul15_switch),
                },
                ZonePeriodRow {
                    zone_name: "Europe/London".to_owned(),
                    from_ms: Some(jul15_switch),
                    to_ms: Some(jul16_switch),
                },
                ZonePeriodRow {
                    zone_name: "America/New_York".to_owned(),
                    from_ms: Some(jul16_switch),
                    to_ms: None,
                },
            ],
            |changed| changed.to_string(),
        )
        .unwrap();

    rig.ingest(&batch(
        vec![
            scrobble(mar09_first, "Zone Band", Some("DST LP"), "Spring Open", 1),
            scrobble(mar09_last, "Zone Band", Some("DST LP"), "Spring Close", 2),
            scrobble(jul15_ny, "Zone Band", Some("DST LP"), "Departure", 3),
            scrobble(jul15_lon, "Zone Band", Some("DST LP"), "Arrival", 4),
            scrobble(nov02_edt, "Zone Band", Some("DST LP"), "Fall First 1am", 5),
            scrobble(nov02_est, "Zone Band", Some("DST LP"), "Fall Second 1am", 6),
            scrobble(nov02_eve, "Zone Band", Some("DST LP"), "Fall Evening", 7),
        ],
        mar09_first - DAY,
        NOW,
    ));

    let local_hhmm = |at_ms: i64, offset_min: i32| -> (i64, i64) {
        let local_secs = at_ms.div_euclid(1_000) + i64::from(offset_min) * 60;
        let sod = local_secs.rem_euclid(86_400);
        (sod / 3_600, (sod % 3_600) / 60)
    };

    // Exercise every span code path: all-time unfiltered, dated, cohorts,
    // top.kind=artists, top.kind=songs, and artist/album/song subjects.
    let assert_day_buckets = |span: &ritornel_contract::HistorySpan, label: &str| {
        let by_period: std::collections::HashMap<&str, &ritornel_contract::SpanBucket> = span
            .buckets
            .iter()
            .map(|b| (b.period.as_str(), b))
            .collect();

        let mar = by_period["2025-03-09"];
        assert_eq!(mar.first_played_at_ms, Some(mar09_first), "{label}");
        assert_eq!(mar.first_utc_offset_minutes, Some(-300), "{label}");
        assert_eq!(mar.last_played_at_ms, Some(mar09_last), "{label}");
        assert_eq!(mar.last_utc_offset_minutes, Some(-240), "{label}");
        assert_eq!(local_hhmm(mar09_first, -300), (1, 30));
        assert_eq!(local_hhmm(mar09_last, -240), (22, 15));

        let jul = by_period["2025-07-15"];
        assert_eq!(jul.first_played_at_ms, Some(jul15_ny), "{label}");
        assert_eq!(jul.first_utc_offset_minutes, Some(-240), "{label}");
        assert_eq!(jul.last_played_at_ms, Some(jul15_lon), "{label}");
        assert_eq!(jul.last_utc_offset_minutes, Some(60), "{label}");
        assert_eq!(local_hhmm(jul15_ny, -240), (9, 10));
        assert_eq!(local_hhmm(jul15_lon, 60), (21, 40));

        let nov = by_period["2025-11-02"];
        assert_eq!(nov.first_played_at_ms, Some(nov02_edt), "{label}");
        assert_eq!(nov.first_utc_offset_minutes, Some(-240), "{label}");
        assert_eq!(nov.last_played_at_ms, Some(nov02_eve), "{label}");
        assert_eq!(nov.last_utc_offset_minutes, Some(-300), "{label}");
        assert_eq!(local_hhmm(nov02_edt, -240), (1, 15));
        assert_eq!(local_hhmm(nov02_eve, -300), (17, 20));
    };

    let year_2025 = HistoryScope {
        from_date: Some("2025-01-01".to_owned()),
        to_date: Some("2025-12-31".to_owned()),
        ..HistoryScope::default()
    };
    let all_day = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(year_2025.clone()),
                by: SpanGranularity::Day,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_day_buckets(&all_day, "dated day");

    let all_month_cohorts = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Month,
                top: None,
                layers: Some(ritornel_contract::SpanLayers::ArtistFirstPlayedYear),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(all_month_cohorts.buckets.len(), 3);
    assert_eq!(
        all_month_cohorts.buckets[0].first_utc_offset_minutes,
        Some(-300)
    );
    assert_eq!(
        all_month_cohorts.buckets[0].last_utc_offset_minutes,
        Some(-240)
    );

    let dated_day_cohorts = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(year_2025.clone()),
                by: SpanGranularity::Day,
                top: None,
                layers: Some(ritornel_contract::SpanLayers::ArtistFirstPlayedYear),
            },
            TODAY,
        )
        .unwrap();
    assert_day_buckets(&dated_day_cohorts, "dated day cohorts");

    let artist_day = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("zone band".into())),
                    ..year_2025.clone()
                }),
                by: SpanGranularity::Day,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_day_buckets(&artist_day, "artist subject day");

    let album_day = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::album_keys(
                        "zone band".into(),
                        "dst lp".into(),
                    )),
                    ..year_2025.clone()
                }),
                by: SpanGranularity::Day,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_day_buckets(&album_day, "album subject day");

    // DST fall-back `day_hour`: both 01:15 EDT (-240) and 01:45 EST (-300)
    // land in `2025-11-02T01` with distinct first and last offsets!
    for top_kind in [None, Some(SpanTopKind::Songs)] {
        let nov_dh = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: Some(HistoryScope {
                        from_date: Some("2025-11-02".to_owned()),
                        to_date: Some("2025-11-02".to_owned()),
                        ..HistoryScope::default()
                    }),
                    by: SpanGranularity::DayHour,
                    top: top_kind.map(|kind| SpanTopParams {
                        kind,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        assert_eq!(nov_dh.buckets.len(), 2);
        let h01 = &nov_dh.buckets[0];
        assert_eq!(h01.period, "2025-11-02T01");
        assert_eq!(h01.plays, 2);
        assert_eq!(h01.first_played_at_ms, Some(nov02_edt));
        assert_eq!(h01.first_utc_offset_minutes, Some(-240));
        assert_eq!(h01.last_played_at_ms, Some(nov02_est));
        assert_eq!(h01.last_utc_offset_minutes, Some(-300));
        assert_eq!(local_hhmm(nov02_edt, -240), (1, 15));
        assert_eq!(local_hhmm(nov02_est, -300), (1, 45));

        let h17 = &nov_dh.buckets[1];
        assert_eq!(h17.period, "2025-11-02T17");
        assert_eq!(h17.first_utc_offset_minutes, Some(-300));
        assert_eq!(h17.last_utc_offset_minutes, Some(-300));
    }

    // All-time `by: "hour"` with `top: artists` and `top: songs`
    // (`SPAN_ALL_PLAYS_ARTISTS_HOUR_SQL` & `SONGS_UNBOUND_ALL_HOUR`).
    for top_kind in [None, Some(SpanTopKind::Artists), Some(SpanTopKind::Songs)] {
        let by_hour = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: None,
                    by: SpanGranularity::Hour,
                    top: top_kind.map(|kind| SpanTopParams {
                        kind,
                        limit: Some(3),
                    }),
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        let h01 = by_hour
            .buckets
            .iter()
            .find(|b| b.period == "01")
            .expect("hour 01 bucket");
        // Earliest in hour 01 is Mar 9 01:30 EST (-300); latest is Nov 2 01:45 EST (-300).
        assert_eq!(h01.first_played_at_ms, Some(mar09_first));
        assert_eq!(h01.first_utc_offset_minutes, Some(-300));
        assert_eq!(h01.last_played_at_ms, Some(nov02_est));
        assert_eq!(h01.last_utc_offset_minutes, Some(-300));

        let h21 = by_hour
            .buckets
            .iter()
            .find(|b| b.period == "21")
            .expect("hour 21 bucket");
        assert_eq!(h21.first_played_at_ms, Some(jul15_lon));
        assert_eq!(h21.first_utc_offset_minutes, Some(60));
        assert_eq!(h21.last_utc_offset_minutes, Some(60));
    }

    // Song-subject `by: "day"` and `by: "day_hour"` paths (`SpanSongsSink`).
    let song_day = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::song_keys(
                        "zone band".into(),
                        "arrival".into(),
                    )),
                    ..year_2025
                }),
                by: SpanGranularity::Day,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(song_day.buckets.len(), 1);
    assert_eq!(song_day.buckets[0].period, "2025-07-15");
    assert_eq!(song_day.buckets[0].first_played_at_ms, Some(jul15_lon));
    assert_eq!(song_day.buckets[0].first_utc_offset_minutes, Some(60));
    assert_eq!(song_day.buckets[0].last_played_at_ms, Some(jul15_lon));
    assert_eq!(song_day.buckets[0].last_utc_offset_minutes, Some(60));

    let song_dh = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some("2025-07-15".to_owned()),
                    to_date: Some("2025-07-15".to_owned()),
                    subject: Some(HistorySubject::song_keys(
                        "zone band".into(),
                        "arrival".into(),
                    )),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::DayHour,
                top: None,
                layers: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(song_dh.buckets.len(), 1);
    assert_eq!(song_dh.buckets[0].period, "2025-07-15T21");
    assert_eq!(song_dh.buckets[0].first_utc_offset_minutes, Some(60));
    assert_eq!(song_dh.buckets[0].last_utc_offset_minutes, Some(60));
}

#[test]
fn history_span_day_bound_and_all_granularity_guards() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    let span = |scope: Option<HistoryScope>, by: SpanGranularity| {
        history.history_span(
            listener,
            HistorySpanParams {
                scope,
                by,
                top: None,
                layers: None,
            },
            TODAY,
        )
    };

    // `by: "day"` refuses missing scope or either missing date bound.
    for bad in [
        None,
        Some(HistoryScope::default()),
        Some(HistoryScope {
            from_date: Some("2025-01-01".into()),
            ..HistoryScope::default()
        }),
        Some(HistoryScope {
            to_date: Some("2025-12-31".into()),
            ..HistoryScope::default()
        }),
        // 367 inclusive days (leap year + 1 day) -> refused even with zero plays.
        Some(HistoryScope {
            from_date: Some("2024-01-01".into()),
            to_date: Some("2025-01-01".into()),
            ..HistoryScope::default()
        }),
        // 367 inclusive days across non-leap boundary -> refused.
        Some(HistoryScope {
            from_date: Some("2025-04-09".into()),
            to_date: Some("2026-04-10".into()),
            ..HistoryScope::default()
        }),
    ] {
        let err = span(bad.clone(), SpanGranularity::Day).unwrap_err();
        assert!(
            matches!(err, crate::Error::Invalid(_)),
            "expected Invalid for by=day scope={bad:?}, got {err:?}"
        );
    }

    // 366 inclusive days (leap year and cross-year) -> accepted.
    for good in [
        ("2024-01-01", "2024-12-31"),
        ("2025-04-10", "2026-04-10"),
        ("2026-04-10", "2026-04-10"),
    ] {
        span(
            Some(HistoryScope {
                from_date: Some(good.0.into()),
                to_date: Some(good.1.into()),
                ..HistoryScope::default()
            }),
            SpanGranularity::Day,
        )
        .unwrap();
    }

    // `year`, `month`, and `hour` remain unbounded.
    for by in [
        SpanGranularity::Year,
        SpanGranularity::Month,
        SpanGranularity::Hour,
    ] {
        span(None, by).unwrap();
    }

    // `seriesBy: "day"` enforces the same 366-day request-only bound across all
    // three ranked lists (`artists`, `albums`, `songs`).
    let bad_series_scope = Some(HistoryScope {
        from_date: Some("2024-01-01".into()),
        to_date: Some("2025-01-01".into()),
        ..HistoryScope::default()
    });
    let good_series_scope = Some(HistoryScope {
        from_date: Some("2024-01-01".into()),
        to_date: Some("2024-12-31".into()),
        ..HistoryScope::default()
    });
    for scope in [None, bad_series_scope] {
        let p = HeardListParams {
            scope,
            series_by: Some(SpanGranularity::Day),
            limit: Some(10),
            ..HeardListParams::default()
        };
        assert!(matches!(
            history.heard_artists(listener, p.clone(), TODAY),
            Err(crate::Error::Invalid(_))
        ));
        assert!(matches!(
            history.heard_albums(listener, p.clone(), TODAY),
            Err(crate::Error::Invalid(_))
        ));
        assert!(matches!(
            history.heard_songs(listener, p, TODAY),
            Err(crate::Error::Invalid(_))
        ));
    }
    let ok_p = HeardListParams {
        scope: good_series_scope,
        series_by: Some(SpanGranularity::Day),
        limit: Some(10),
        ..HeardListParams::default()
    };
    history
        .heard_artists(listener, ok_p.clone(), TODAY)
        .unwrap();
    history.heard_albums(listener, ok_p.clone(), TODAY).unwrap();
    history.heard_songs(listener, ok_p, TODAY).unwrap();
}

#[test]
fn history_songs_limit_500_and_song_album_cap_with_shared_tie_order_and_album_count() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    history
        .set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: None,
                client: None,
            },
            listener,
            None,
            vec![ZonePeriodRow {
                from_ms: None,
                to_ms: None,
                zone_name: "UTC".into(),
            }],
            |c| c.to_string(),
        )
        .unwrap();
    let account = history
        .ensure_service_account("lastfm", "song-bounds", None)
        .unwrap();

    // `history.songs` and `history.neighbors` accept limit=500 and refuse
    // limit=501 as Invalid even with zero plays.
    let anchor_subj = HistorySubject::song_keys("bound artist".into(), "anchor".into());
    history
        .heard_songs(
            listener,
            HeardListParams {
                limit: Some(500),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    assert!(matches!(
        history.heard_songs(
            listener,
            HeardListParams {
                limit: Some(501),
                ..HeardListParams::default()
            },
            TODAY,
        ),
        Err(crate::Error::Invalid(_))
    ));
    history
        .history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(anchor_subj.clone()),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: Some(500),
                offset: None,
            },
            TODAY,
        )
        .unwrap();
    assert!(matches!(
        history.history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(anchor_subj.clone()),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: Some(501),
                offset: None,
            },
            TODAY,
        ),
        Err(crate::Error::Invalid(_))
    ));

    // Seed two songs played after `Anchor` inside the same session so they also
    // appear identically in `history.neighbors`, `history.songs` (both two-pass
    // and subject-scoped), and `history.search`:
    // - "Ten Albums" heard across exactly 10 albums -> `albumCount` omitted.
    // - "Twelve Albums" heard across 12 albums with tied play counts, including
    //   accented `"Écho"` vs unaccented `"Fable"` (shared album tie order folds
    //   `"Écho"` -> `"echo"` < `"fable"`, whereas raw display order would put
    //   `"Écho"` after `"Zeta"`!).
    let base = TODAY.now_ms - 4 * DAY;
    let mut records = Vec::new();
    let mut idx = 0i64;
    let mut push_pair = |title: &str, album: &str, plays: usize| {
        for _ in 0..plays {
            let t_anchor = base + idx * 10 * MINUTE;
            let t_song = t_anchor + 3 * MINUTE;
            records.push(ImportRecord {
                source_key: format!("anchor-{idx}").into_bytes(),
                played_at_ms: t_anchor,
                track: TrackText {
                    artist: "Bound Artist".into(),
                    album: Some("Anchor LP".into()),
                    title: "Anchor".into(),
                },
                ids: Identifiers::default(),
                payload_json: "{}".into(),
            });
            records.push(ImportRecord {
                source_key: format!("song-{idx}").into_bytes(),
                played_at_ms: t_song,
                track: TrackText {
                    artist: "Bound Artist".into(),
                    album: Some(album.into()),
                    title: title.into(),
                },
                ids: Identifiers::default(),
                payload_json: "{}".into(),
            });
            idx += 1;
        }
    };

    for i in 0..10 {
        push_pair("Ten Albums", &format!("Exact LP {i:02}"), 1);
    }
    // 12 albums for "Twelve Albums":
    // Top 2 by plays: "Top One" (3 plays), "Top Two" (2 plays).
    // Remaining 10 all tied at 1 play; normalised keys sort:
    // "alpha", "bravo", "charlie", "delta", "echo" ("Écho"), "fable", "golf",
    // "hotel" (rank 10 kept), leaving "india" and "zeta" omitted!
    push_pair("Twelve Albums", "Top One", 3);
    push_pair("Twelve Albums", "Top Two", 2);
    for name in [
        "Zeta", "India", "Écho", "Hotel", "Golf", "Fable", "Delta", "Charlie", "Bravo", "Alpha",
    ] {
        push_pair("Twelve Albums", name, 1);
    }
    history
        .ingest(Observations::Imports {
            account,
            batch: &Batch {
                records,
                span: Span {
                    from_ms: base - HOUR,
                    to_ms: base + (idx + 1) * 10 * MINUTE,
                },
                cursor: r#"{"readBefore":1}"#.into(),
            },
            full: false,
        })
        .unwrap();

    let expected_twelve = [
        ("Top One", 3u64),
        ("Top Two", 2),
        ("Alpha", 1),
        ("Bravo", 1),
        ("Charlie", 1),
        ("Delta", 1),
        ("Écho", 1),
        ("Fable", 1),
        ("Golf", 1),
        ("Hotel", 1),
    ];

    let check_pair = |songs: &[ritornel_contract::HeardSong], label: &str| {
        let ten = songs
            .iter()
            .find(|s| s.title == "Ten Albums")
            .unwrap_or_else(|| panic!("{label}: missing Ten Albums"));
        assert_eq!(ten.albums.len(), 10, "{label}: ten.albums.len");
        assert_eq!(ten.album_count, None, "{label}: ten.album_count");

        let twelve = songs
            .iter()
            .find(|s| s.title == "Twelve Albums")
            .unwrap_or_else(|| panic!("{label}: missing Twelve Albums"));
        assert_eq!(twelve.albums.len(), 10, "{label}: twelve.albums.len");
        assert_eq!(twelve.album_count, Some(12), "{label}: twelve.album_count");
        let got: Vec<(&str, u64)> = twelve
            .albums
            .iter()
            .map(|a| (a.name.as_str(), a.plays))
            .collect();
        assert_eq!(got, expected_twelve, "{label}: shared album tie order");
    };

    // 1. `history.songs` two-pass all-time path.
    let songs_all = history
        .heard_songs(listener, HeardListParams::default(), TODAY)
        .unwrap();
    check_pair(&songs_all.songs, "history.songs all-time");

    // 2. `history.songs` subject-scoped path (`hydrate_song_window`).
    let songs_scoped = history
        .heard_songs(
            listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::artist_key("bound artist".into())),
                    ..HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            TODAY,
        )
        .unwrap();
    check_pair(&songs_scoped.songs, "history.songs scoped");

    // 3. `history.neighbors` (same-session next songs return dedicated `NeighborSong`
    //    rows without `albums` or `albumCount`, preserving exact transition totals).
    let neigh = history
        .history_neighbors(
            listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(anchor_subj),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: Some(20),
                offset: None,
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(neigh.total, 2);
    let twelve_nb = neigh
        .songs
        .iter()
        .find(|s| s.title == "Twelve Albums")
        .expect("Twelve Albums neighbour");
    assert_eq!(twelve_nb.transitions, 15);
    assert_eq!(twelve_nb.days, 1);

    // 4. `history.search` (`hydrate_song_winners`).
    let found = history
        .history_search(
            listener,
            HistorySearchParams {
                query: "albums".into(),
                scope: None,
                limit: Some(10),
            },
            TODAY,
        )
        .unwrap();
    check_pair(&found.songs, "history.search");
}

/// Compares monthly `history.span` (`layers: "artist_first_played_year"`)
/// against legacy `history.stream` on what monthly span covers: cohort years,
/// monthly totals, per-month cohort play counts, and the calendar range via
/// `todayDate`. Does not compare leading artists per cohort
/// (`StreamLayer.most`, `HistoryStream.artists`), which only `history.stream`
/// carries.
#[test]
fn history_span_monthly_cohort_counts_match_history_stream_and_carry_today_date() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    // 1. Empty history: both agree on empty months, and span carries hub's todayDate.
    let empty_span = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Month,
                top: None,
                layers: Some(SpanLayers::ArtistFirstPlayedYear),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(empty_span.today_date, "2026-11-15");
    assert!(empty_span.buckets.is_empty());
    assert!(empty_span.series.is_empty());
    let empty_stream = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(empty_stream.from_month, None);
    assert!(empty_stream.total.is_empty());
    assert!(empty_stream.layers.is_empty());

    // 2. Fixture covering merged library artists, multi-artist guest credit,
    //    unlinked plays, and month gaps.
    let t_2023_06 = ritornel_domain::history::start_of_day_ms(20230610, "UTC").unwrap() + 12 * HOUR;
    let t_2024_02 = ritornel_domain::history::start_of_day_ms(20240214, "UTC").unwrap() + 12 * HOUR;
    let t_2025_05 = ritornel_domain::history::start_of_day_ms(20250520, "UTC").unwrap() + 12 * HOUR;
    let t_2026_03 = ritornel_domain::history::start_of_day_ms(20260308, "UTC").unwrap() + 12 * HOUR;

    rig.library
        .write(
            WriteRequest {
                method: "test.stream_span_parity",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::STATS),
            move |write| {
                let c = write.connection();
                let rev = write.rev();
                let lid: i64 = c.query_row("SELECT min(id) FROM listener", [], |r| r.get(0))?;

                // Canonical artist (2023 cohort), absorbed artist merged into it, and guest (2024).
                let canon_uuid = Id::from_bytes([0xC1; 16]);
                let old_uuid = Id::from_bytes([0xC2; 16]);
                let guest_uuid = Id::from_bytes([0xC3; 16]);
                for (u, name) in [
                    (canon_uuid, "Canonical River"),
                    (old_uuid, "Merged Alias"),
                    (guest_uuid, "Guest River"),
                ] {
                    c.execute(
                        "INSERT INTO entity (kind, public_uuid, rev) VALUES ('artist', ?1, ?2)",
                        (u.as_bytes().as_slice(), rev),
                    )?;
                    let row_id = c.last_insert_rowid();
                    c.execute(
                        "INSERT INTO artist (id, public_uuid, display_name, rev)
                         VALUES (?1, ?2, ?3, ?4)",
                        (row_id, u.as_bytes().as_slice(), name, rev),
                    )?;
                }
                let canon_row: i64 = c.query_row(
                    "SELECT id FROM artist WHERE public_uuid = ?1",
                    [canon_uuid.as_bytes().as_slice()],
                    |r| r.get(0),
                )?;
                let old_row: i64 = c.query_row(
                    "SELECT id FROM artist WHERE public_uuid = ?1",
                    [old_uuid.as_bytes().as_slice()],
                    |r| r.get(0),
                )?;
                let guest_row: i64 = c.query_row(
                    "SELECT id FROM artist WHERE public_uuid = ?1",
                    [guest_uuid.as_bytes().as_slice()],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'artist', ?2, ?3)",
                    (old_row, canon_row, rev),
                )?;

                c.execute(
                    "INSERT INTO heard_artist (artist_id, rev) VALUES (?1, ?2)",
                    (canon_row, rev),
                )?;
                let ha_canon = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO heard_artist (artist_id, rev) VALUES (?1, ?2)",
                    (old_row, rev),
                )?;
                let ha_old = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO heard_artist (artist_id, rev) VALUES (?1, ?2)",
                    (guest_row, rev),
                )?;
                let ha_guest = c.last_insert_rowid();

                // Plays:
                // - 2023-06: Merged Alias solo (canonical cohort = 2023)
                // - 2024-02: Guest River primary + Canonical River guest (primary = Guest -> 2024)
                // - 2025-05: Canonical River primary + Guest River guest (primary = Canon -> 2023)
                // - 2026-03: Unattributed play with no play_event_artist rows
                let plays: &[(u8, i64, i64, i64, &[i64])] = &[
                    (0xD1, t_2023_06, 20230610, 610, &[ha_old]),
                    (0xD2, t_2024_02, 20240214, 214, &[ha_guest, ha_canon]),
                    (0xD3, t_2025_05, 20250520, 520, &[ha_canon, ha_guest]),
                    (0xD4, t_2026_03, 20260308, 308, &[]),
                ];
                for &(tag, at_ms, ymd, md, artists) in plays {
                    let pu = [tag; 16];
                    c.execute(
                        "INSERT INTO play_event (
                            public_uuid, listener_id, event_at_ms, clock_basis, time_anchor,
                            zone_basis, calendar_basis, evidence_class, local_date_ymd, month_day,
                            local_hour, local_dow, utc_offset_minutes, outcome, counts,
                            count_basis, play_rule_version, grouper_version, excluded, is_ours, rev
                         ) VALUES (
                            ?1, ?2, ?3, 'source_utc', 'start',
                            'assumed', 'zone', 'observed', ?4, ?5,
                            12, 3, 0, 'listened', 1,
                            'source_verdict', 1, 1, 0, 1, ?6
                         )",
                        (pu.as_slice(), lid, at_ms, ymd, md, rev),
                    )?;
                    let pe_id = c.last_insert_rowid();
                    for &ha in artists {
                        c.execute(
                            "INSERT INTO play_event_artist (
                                heard_artist_id, play_event_id, listener_id,
                                counted, local_date_ymd, event_at_ms, rev
                             ) VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6)",
                            (ha, pe_id, lid, ymd, at_ms, rev),
                        )?;
                    }
                }
                Ok(String::new())
            },
        )
        .unwrap();

    // Also add unbound scrobble imports with a gap to exercise unbound artists.
    let t_2025_09 = ritornel_domain::history::start_of_day_ms(20250912, "UTC").unwrap() + 10 * HOUR;
    rig.ingest(&Batch {
        records: vec![
            scrobble(t_2024_02 + HOUR, "Unbound River", Some("Drift"), "One", 1),
            scrobble(t_2025_09, "Unbound River", Some("Drift"), "Two", 2),
        ],
        span: Span {
            from_ms: t_2024_02,
            to_ms: t_2025_09 + HOUR,
        },
        cursor: r#"{"readBefore":1}"#.into(),
    });

    let assert_span_matches_stream = |today: Today, label: &str| {
        let span = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: None,
                    by: SpanGranularity::Month,
                    top: None,
                    layers: Some(SpanLayers::ArtistFirstPlayedYear),
                },
                today,
            )
            .unwrap();
        let stream = history.history_stream(listener, today).unwrap();
        let expected_today = format!(
            "{:04}-{:02}-{:02}",
            today.date / 10_000,
            (today.date / 100) % 100,
            today.date % 100
        );
        assert_eq!(span.today_date, expected_today, "{label}: todayDate");

        // Client calendar-axis rule: first listening month through
        // max(todayDate[0..7], last bucket period).
        let first_ym = &span.buckets.first().expect("non-empty buckets").period;
        let last_ym = &span.buckets.last().expect("non-empty buckets").period;
        let today_ym = &span.today_date[..7];
        let end_ym = if last_ym.as_str() > today_ym {
            last_ym.as_str()
        } else {
            today_ym
        };
        assert_eq!(stream.from_month.as_deref(), Some(first_ym.as_str()));

        let ym_idx = |ym: &str| -> i32 {
            let y: i32 = ym[..4].parse().unwrap();
            let m: i32 = ym[5..7].parse().unwrap();
            y * 12 + (m - 1)
        };
        let start_idx = ym_idx(first_ym);
        let months = (ym_idx(end_ym) - start_idx + 1) as usize;
        assert_eq!(stream.total.len(), months, "{label}: month count");

        let mut span_total = vec![0u64; months];
        let mut span_cohorts: std::collections::BTreeMap<i32, Vec<u64>> = Default::default();
        for s in &span.series {
            let y = s.cohort_year.expect("cohort_year on cohort series");
            span_cohorts.insert(y, vec![0u64; months]);
        }
        for b in &span.buckets {
            let i = (ym_idx(&b.period) - start_idx) as usize;
            span_total[i] = b.plays;
            let mut sum = 0u64;
            for lp in &b.layers {
                let y = span.series[lp.series as usize]
                    .cohort_year
                    .expect("cohort year");
                span_cohorts.get_mut(&y).unwrap()[i] = lp.plays;
                sum += lp.plays;
            }
            assert_eq!(sum, b.plays, "{label}: layers sum to plays in {}", b.period);
        }
        assert_eq!(span_total, stream.total, "{label}: monthly totals");

        let stream_cohorts: std::collections::BTreeMap<i32, Vec<u64>> = stream
            .layers
            .iter()
            .map(|l| (l.year, l.plays.clone()))
            .collect();
        assert_eq!(span_cohorts, stream_cohorts, "{label}: cohort layers");
    };

    // Case A: hub today (2026-11-15) is later than the last play (2026-03).
    assert_span_matches_stream(TODAY, "hub-today-after-last-play");

    // Case B: east-of-UTC listener (UTC+14) has an eligible play dated in 2026-09
    // while hub today is still 2026-08-31.
    set_zone(&rig.library, listener, "Pacific/Kiritimati");
    let aug31_22z = ritornel_domain::history::start_of_day_ms(20260831, "UTC").unwrap() + 22 * HOUR;
    let hub_aug31 = Today {
        now_ms: aug31_22z + HOUR,
        year: 2026,
        month: 8,
        date: 20260831,
    };
    rig.ingest(&Batch {
        records: vec![scrobble(
            aug31_22z,
            "Unbound River",
            Some("Drift"),
            "East Boundary",
            3,
        )],
        span: Span {
            from_ms: aug31_22z - HOUR,
            to_ms: aug31_22z + HOUR,
        },
        cursor: r#"{"readBefore":2}"#.into(),
    });
    assert_span_matches_stream(hub_aug31, "east-of-utc-next-month");
}

/// The plays least likely to have an artist, or an artist with a first year,
/// are in a layer all the same.
#[test]
fn first_played_year_layers_sum_to_plays_of_every_kind() {
    let rig = rig();
    let library = &rig.library;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");
    let day = |ymd| ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + 12 * HOUR;
    let artists = [
        // No artist, and none that makes a key.
        "",
        "!!!",
        "feat. Someone",
        "Undated First",
        "Zoneless First",
        "Uncounted First",
        "Future Only",
        "Unlinked",
        "Plain",
        "Plain Too",
    ];
    let mut records = Vec::new();
    for (n, artist) in artists.iter().enumerate() {
        for (k, ymd) in [20230310, 20240611, 20250914].into_iter().enumerate() {
            let at = day(ymd) + n as i64 * 40 * MINUTE;
            let title = format!("Song {n} {k}");
            records.push(scrobble(
                at,
                artist,
                Some("Album"),
                &title,
                (n * 10 + k) as u64,
            ));
        }
    }
    rig.ingest(&batch(records, day(20230101), NOW));

    let changes = [
        // What an artist's first play lacks, and its other plays have.
        (
            "Undated First",
            "event_at_ms = NULL, local_date_ymd = NULL, clock_basis = 'none'",
        ),
        ("Zoneless First", "local_date_ymd = NULL"),
        ("Uncounted First", "counts = 0"),
    ];
    let scoped = WriteRequest {
        method: "test.first_plays",
        command: None,
        client: None,
    }
    .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    library
        .write(scoped, move |write| {
            let c = write.connection();
            let plays_of = "SELECT play_event_id FROM play_event_artist
                            JOIN heard_artist h ON h.id = heard_artist_id WHERE h.name = ?1";
            for (artist, set) in changes {
                let first = format!("id = (SELECT min(play_event_id) FROM ({plays_of}))");
                assert_eq!(
                    c.execute(
                        &format!("UPDATE play_event SET {set} WHERE {first}"),
                        [artist]
                    )?,
                    1
                );
                c.execute(
                    &format!(
                        "UPDATE play_event_artist SET
                           counted = (SELECT counts FROM play_event WHERE id = play_event_id),
                           event_at_ms =
                             (SELECT event_at_ms FROM play_event WHERE id = play_event_id),
                           local_date_ymd =
                             (SELECT local_date_ymd FROM play_event WHERE id = play_event_id)
                         WHERE play_event_id IN ({plays_of})"
                    ),
                    [artist],
                )?;
            }
            // Its plays are all after now.
            let future = NOW + 30 * DAY;
            c.execute(
                &format!(
                    "UPDATE play_event SET event_at_ms = {future} + id
                     WHERE id IN ({plays_of})"
                ),
                ["Future Only"],
            )?;
            // Plays from before plays were linked to artists.
            let unlink = format!(
                "DELETE FROM play_event_artist
                 WHERE play_event_id IN ({plays_of})"
            );
            assert_eq!(c.execute(&unlink, ["Unlinked"])?, 3);
            Ok(String::new())
        })
        .unwrap();

    let weekend = TimeOfWeek {
        weekdays: Some(vec![Weekday::Saturday, Weekday::Sunday]),
        from_hour: None,
        to_hour: None,
    };
    let dated = |from: &str, to: &str| HistoryScope {
        from_date: Some(from.into()),
        to_date: Some(to.into()),
        ..HistoryScope::default()
    };
    let within = |scope: HistoryScope| HistoryScope {
        time_of_week: Some(weekend.clone()),
        ..scope
    };
    let mut seen = 0;
    for scope in [
        HistoryScope::default(),
        dated("2023-01-01", "2026-11-15"),
        dated("2025-01-01", "2025-12-31"),
        within(HistoryScope::default()),
        within(dated("2025-01-01", "2025-12-31")),
    ] {
        for by in [
            SpanGranularity::Year,
            SpanGranularity::Month,
            SpanGranularity::Hour,
        ] {
            for kind in [None, Some(SpanTopKind::Songs)] {
                let params = HistorySpanParams {
                    scope: Some(scope.clone()),
                    by,
                    top: kind
                        .filter(|_| by != SpanGranularity::Month)
                        .map(|kind| SpanTopParams { kind, limit: None }),
                    layers: Some(SpanLayers::ArtistFirstPlayedYear),
                };
                let span = history.history_span(listener, params, TODAY).unwrap();
                for bucket in &span.buckets {
                    let layers: u64 = bucket.layers.iter().map(|layer| layer.plays).sum();
                    assert_eq!(layers, bucket.plays, "{by:?} {} {scope:?}", bucket.period);
                    seen += bucket.plays;
                }
            }
        }
    }
    assert!(seen > 0);
    // Ten artists' three plays, less three first ones and the three to come.
    let params = HistorySpanParams {
        scope: None,
        by: SpanGranularity::Year,
        top: None,
        layers: Some(SpanLayers::ArtistFirstPlayedYear),
    };
    let span = history.history_span(listener, params, TODAY).unwrap();
    assert_eq!(
        span.buckets.iter().map(|bucket| bucket.plays).sum::<u64>(),
        24
    );
}

#[test]
fn history_span_explicit_layers_optional_about_subject_and_grouped_top() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    let t1 = ritornel_domain::history::start_of_day_ms(20250401, "UTC").unwrap() + 10 * HOUR;
    let t2 = ritornel_domain::history::start_of_day_ms(20250402, "UTC").unwrap() + 10 * HOUR;
    let t3 = ritornel_domain::history::start_of_day_ms(20250403, "UTC").unwrap() + 10 * HOUR;
    rig.ingest(&Batch {
        records: vec![
            scrobble(t1, "Layer Artist", Some("First Record"), "Song One", 1),
            scrobble(t2, "Layer Artist", Some("Second Record"), "Song Two", 2),
            scrobble(t3, "Other Artist", Some("Other Record"), "Song Three", 3),
        ],
        span: Span {
            from_ms: t1 - HOUR,
            to_ms: t3 + HOUR,
        },
        cursor: r#"{"readBefore":1}"#.into(),
    });

    let artist = HistorySubject::artist_key("layer artist".into());
    let album = HistorySubject::album_keys("layer artist".into(), "first record".into());
    let song = HistorySubject::song_keys("layer artist".into(), "song one".into());
    let unknown_artist = HistorySubject::artist_key("no such artist".into());
    let unknown_album = HistorySubject::album_keys("no such artist".into(), "no album".into());
    let unknown_song = HistorySubject::song_keys("no such artist".into(), "no song".into());

    // 1. Omitting `layers` returns totals only (empty series and empty bucket.layers)
    //    for every selection: all-music, artist, album, and song.
    for (label, subject) in [
        ("all", None),
        ("artist", Some(artist.clone())),
        ("album", Some(album.clone())),
        ("song", Some(song.clone())),
    ] {
        let span = history
            .history_span(
                listener,
                HistorySpanParams {
                    scope: subject.as_ref().map(|s| HistoryScope {
                        subject: Some(s.clone()),
                        ..HistoryScope::default()
                    }),
                    by: SpanGranularity::Month,
                    top: None,
                    layers: None,
                },
                TODAY,
            )
            .unwrap();
        assert!(span.plays > 0, "{label}: plays > 0");
        assert!(
            span.series.is_empty(),
            "{label}: omitted layers => empty series"
        );
        assert!(
            span.buckets.iter().all(|b| b.layers.is_empty()),
            "{label}: omitted layers => empty bucket layers"
        );
        if let Some(s) = &subject {
            let about = span
                .about
                .as_ref()
                .expect("about present for music subject");
            assert_eq!(about.subject.as_ref(), Some(s));
        }
    }

    // 2. Valid explicit `layers` work for their matching selection.
    let all_cohorts = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Month,
                top: None,
                layers: Some(SpanLayers::ArtistFirstPlayedYear),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(all_cohorts.series.len(), 1);
    assert_eq!(all_cohorts.series[0].cohort_year, Some(2025));

    let artist_albums = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(artist.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: None,
                layers: Some(SpanLayers::Albums),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(artist_albums.series.len(), 2);
    assert_eq!(artist_albums.buckets[0].layers.len(), 2);

    let album_songs = history
        .history_span(
            listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    subject: Some(album.clone()),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: None,
                layers: Some(SpanLayers::Songs),
            },
            TODAY,
        )
        .unwrap();
    assert_eq!(album_songs.series.len(), 1);
    assert_eq!(album_songs.buckets[0].layers.len(), 1);

    // 3. Every invalid `(subject, layers)` combination is refused as `Invalid` before
    //    consulting data (including for unknown/empty subjects).
    for (subject, layers) in [
        (Some(artist.clone()), SpanLayers::ArtistFirstPlayedYear),
        (Some(album.clone()), SpanLayers::ArtistFirstPlayedYear),
        (Some(song.clone()), SpanLayers::ArtistFirstPlayedYear),
        (Some(unknown_artist), SpanLayers::ArtistFirstPlayedYear),
        (None, SpanLayers::Albums),
        (Some(album.clone()), SpanLayers::Albums),
        (Some(song.clone()), SpanLayers::Albums),
        (Some(unknown_album), SpanLayers::Albums),
        (None, SpanLayers::Songs),
        (Some(artist), SpanLayers::Songs),
        (Some(song), SpanLayers::Songs),
        (Some(unknown_song), SpanLayers::Songs),
    ] {
        let err = history.history_span(
            listener,
            HistorySpanParams {
                scope: subject.map(|s| HistoryScope {
                    subject: Some(s),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Month,
                top: None,
                layers: Some(layers),
            },
            TODAY,
        );
        assert!(
            matches!(err, Err(Error::Invalid(_))),
            "expected Invalid for layers={layers:?}, got {err:?}"
        );
    }

    // 4. Wire JSON: unknown fields, beside `top` or inside it, are rejected; `top: { kind,
    //    limit? }` and optional `SubjectSummary.subject` round-trip cleanly.
    assert!(serde_json::from_str::<HistorySpanParams>(r#"{"by":"year","extra":1}"#).is_err());
    assert!(
        serde_json::from_str::<HistorySpanParams>(
            r#"{"by":"year","top":{"kind":"artists","extra":1}}"#
        )
        .is_err()
    );
    let parsed_top: HistorySpanParams =
        serde_json::from_str(r#"{"by":"year","top":{"kind":"artists"}}"#).unwrap();
    let top_span = history.history_span(listener, parsed_top, TODAY).unwrap();
    assert_eq!(top_span.buckets[0].top.as_ref().unwrap().len(), 2);

    let non_music_about: ritornel_contract::SubjectSummary =
        serde_json::from_str(r#"{"name":"Late nights"}"#).unwrap();
    assert_eq!(non_music_about.subject, None);
    assert_eq!(non_music_about.name, "Late nights");
    let encoded = serde_json::to_value(&non_music_about).unwrap();
    assert!(encoded.get("subject").is_none());
}

#[test]
fn time_of_week_wire_shape_and_neighbor_songs_transition_types() {
    // 1. Wire JSON: `HistoryScope` accepts `timeOfWeek` and rejects unknown fields.
    let parsed_scope: HistoryScope = serde_json::from_str(concat!(
        r#"{"fromDate":"2025-01-01","#,
        r#""timeOfWeek":{"weekdays":["saturday"],"fromHour":20,"toHour":23}}"#,
    ))
    .unwrap();
    assert!(parsed_scope.time_of_week.is_some());
    assert!(serde_json::from_str::<HistoryScope>(r#"{"extra":1}"#).is_err());

    // 2. Wire JSON: `HistoryNeighborsParams` accepts `NeighborOrder` values and rejects `plays`,
    //    an order of the ranked lists.
    let song_subj_json = r#"{"type":"song","artistKey":"a","titleKey":"t"}"#;
    for ok_order in ["transitions", "days", "first", "last"] {
        let json = format!(
            r#"{{"scope":{{"subject":{song_subj_json}}},"direction":"next","order":"{ok_order}"}}"#
        );
        assert!(
            serde_json::from_str::<HistoryNeighborsParams>(&json).is_ok(),
            "expected order={ok_order} to parse"
        );
    }
    let list_order_json =
        format!(r#"{{"scope":{{"subject":{song_subj_json}}},"direction":"next","order":"plays"}}"#);
    assert!(
        serde_json::from_str::<HistoryNeighborsParams>(&list_order_json).is_err(),
        "`order: \"plays\"` must be rejected on history.neighbors"
    );

    // 3. Dedicated `NeighborSongs` / `NeighborSong` fields and all 4 `NeighborOrder` orderings.
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");

    // Seed four neighbouring songs after "Anchor" so each NeighborOrder ranks differently:
    // - "Alpha Burst": 3 transitions all on 2025-05-03 (most transitions, 1 day, middle dates)
    // - "Beta Spread": 2 transitions across 2025-05-02 and 2025-05-04 (most days: 2)
    // - "Gamma Early": 1 transition on 2025-05-01 (earliest firstTransitionDate)
    // - "Delta Late":  1 transition on 2025-05-05 (latest lastTransitionDate)
    let d = |ymd: i64, hour: i64, min: i64| {
        ritornel_domain::history::start_of_day_ms(ymd, "UTC").unwrap() + hour * HOUR + min * MINUTE
    };
    let records = vec![
        // 2025-05-01: Anchor -> Gamma Early
        scrobble(d(20250501, 10, 0), "NB Band", Some("NB LP"), "Anchor", 1),
        scrobble(
            d(20250501, 10, 4),
            "NB Band",
            Some("NB LP"),
            "Gamma Early",
            2,
        ),
        // 2025-05-02: Anchor -> Beta Spread
        scrobble(d(20250502, 10, 0), "NB Band", Some("NB LP"), "Anchor", 3),
        scrobble(
            d(20250502, 10, 4),
            "NB Band",
            Some("NB LP"),
            "Beta Spread",
            4,
        ),
        // 2025-05-03: 3 sessions of Anchor -> Alpha Burst on one day
        scrobble(d(20250503, 9, 0), "NB Band", Some("NB LP"), "Anchor", 5),
        scrobble(
            d(20250503, 9, 4),
            "NB Band",
            Some("NB LP"),
            "Alpha Burst",
            6,
        ),
        scrobble(d(20250503, 12, 0), "NB Band", Some("NB LP"), "Anchor", 7),
        scrobble(
            d(20250503, 12, 4),
            "NB Band",
            Some("NB LP"),
            "Alpha Burst",
            8,
        ),
        scrobble(d(20250503, 15, 0), "NB Band", Some("NB LP"), "Anchor", 9),
        scrobble(
            d(20250503, 15, 4),
            "NB Band",
            Some("NB LP"),
            "Alpha Burst",
            10,
        ),
        // 2025-05-04: Anchor -> Beta Spread (day 2)
        scrobble(d(20250504, 10, 0), "NB Band", Some("NB LP"), "Anchor", 11),
        scrobble(
            d(20250504, 10, 4),
            "NB Band",
            Some("NB LP"),
            "Beta Spread",
            12,
        ),
        // 2025-05-05: Anchor -> Delta Late
        scrobble(d(20250505, 10, 0), "NB Band", Some("NB LP"), "Anchor", 13),
        scrobble(
            d(20250505, 10, 4),
            "NB Band",
            Some("NB LP"),
            "Delta Late",
            14,
        ),
        // Standalone play of Gamma Early on 2025-05-06 so lifetimePlays (2) != transitions (1).
        scrobble(
            d(20250506, 18, 0),
            "NB Band",
            Some("NB LP"),
            "Gamma Early",
            15,
        ),
    ];
    rig.ingest(&Batch {
        records,
        span: Span {
            from_ms: d(20250501, 0, 0),
            to_ms: d(20250507, 0, 0),
        },
        cursor: r#"{"readBefore":1}"#.into(),
    });

    let anchor = HistorySubject::song_keys("nb band".into(), "anchor".into());
    let query = |order: Option<NeighborOrder>| {
        history
            .history_neighbors(
                listener,
                HistoryNeighborsParams {
                    scope: HistoryScope {
                        subject: Some(anchor.clone()),
                        ..HistoryScope::default()
                    },
                    direction: NeighborDirection::Next,
                    order,
                    limit: Some(10),
                    offset: None,
                },
                TODAY,
            )
            .unwrap()
    };

    let by_default = query(None);
    let by_transitions = query(Some(NeighborOrder::Transitions));
    assert_eq!(by_default, by_transitions);
    fn titles(r: &ritornel_contract::NeighborSongs) -> Vec<&str> {
        r.songs.iter().map(|s| s.title.as_str()).collect()
    }
    assert_eq!(
        titles(&by_transitions),
        vec!["Alpha Burst", "Beta Spread", "Delta Late", "Gamma Early"]
    );
    assert_eq!(
        titles(&query(Some(NeighborOrder::Days))),
        vec!["Beta Spread", "Alpha Burst", "Delta Late", "Gamma Early"]
    );
    assert_eq!(
        titles(&query(Some(NeighborOrder::First))),
        vec!["Gamma Early", "Beta Spread", "Alpha Burst", "Delta Late"]
    );
    assert_eq!(
        titles(&query(Some(NeighborOrder::Last))),
        vec!["Delta Late", "Beta Spread", "Alpha Burst", "Gamma Early"]
    );

    // Verify wire JSON shape: dedicated transition fields, lifetime facts, and no
    // reused `plays`/`albums`/`albumCount`/`lastPlayedBeforeScope`/`series` keys.
    let gamma = by_transitions
        .songs
        .iter()
        .find(|s| s.title == "Gamma Early")
        .unwrap();
    assert_eq!(gamma.transitions, 1);
    assert_eq!(gamma.days, 1);
    assert_eq!(gamma.first_transition_date.as_deref(), Some("2025-05-01"));
    assert_eq!(gamma.last_transition_date.as_deref(), Some("2025-05-01"));
    assert_eq!(gamma.lifetime_plays, Some(2));
    assert_eq!(
        gamma.lifetime_first_played_date.as_deref(),
        Some("2025-05-01")
    );
    assert_eq!(
        gamma.lifetime_last_played_date.as_deref(),
        Some("2025-05-06")
    );
    let wire = serde_json::to_value(gamma).unwrap();
    let obj = wire.as_object().unwrap();
    assert_eq!(obj.get("transitions").and_then(|v| v.as_u64()), Some(1));
    assert_eq!(obj.get("days").and_then(|v| v.as_u64()), Some(1));
    assert_eq!(
        obj.get("firstTransitionDate").and_then(|v| v.as_str()),
        Some("2025-05-01")
    );
    assert_eq!(
        obj.get("lastTransitionDate").and_then(|v| v.as_str()),
        Some("2025-05-01")
    );
    for forbidden in [
        "plays",
        "firstPlayedDate",
        "lastPlayedDate",
        "lastPlayedBeforeScope",
        "albums",
        "albumCount",
        "series",
    ] {
        assert!(
            !obj.contains_key(forbidden),
            "NeighborSong must not carry `{forbidden}`: {wire}"
        );
    }
}
