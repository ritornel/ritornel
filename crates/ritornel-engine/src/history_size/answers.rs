//! Every list of History's fits one message, holds whole rows, and is read on
//! from where it stopped ("Answer size" in
//! docs/internals/contract.md): each read's pages at its largest `limit`,
//! where they stop short, against the same rows read a few at a time.

use std::sync::Arc;

use ritornel_contract::{
    DominantColor, Frame, HeardListParams, HistoryNeighborsParams, HistoryPlay, HistoryPlays,
    HistoryPlaysParams, HistoryScope, HistorySearchParams, HistorySession, HistorySessionPage,
    HistorySessionParams, HistorySessionPlay, HistorySessions, HistorySessionsParams, HistorySpan,
    HistorySpanParams, HistorySubject, MAX_HEARD, MAX_HISTORY_SEARCH, MAX_MESSAGE_BYTES, MAX_PLAYS,
    MAX_SERIES_LIMIT, MAX_SESSION_PLAYS, MAX_SESSIONS, MAX_SONGS, MAX_SPAN_TOP,
    MAX_SPAN_TOP_BUCKETS, NeighborDirection, Play, PlayId, PlayedCapture, PlayedTrack, RequestId,
    Response, SpanBucket, SpanGranularity, SpanLayers, SpanTopKind, SpanTopParams,
};
use ritornel_source::{Batch, Identifiers, ImportRecord, Span, TrackText};
use serde::Serialize;

use crate::invent::testing::NOW;
use crate::{
    Id, LibraryStore, Observations, OsEntropy, PlayCursor, ServerStore, Today, WriteRequest,
};

const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;
const TODAY: Today = Today {
    now_ms: NOW,
    year: 2026,
    month: 11,
    date: 20261115,
};

/// A few rows at a time, which always fit.
const FEW: u32 = 30;
const FEW_SESSIONS: u32 = 7;

struct Heard {
    library: LibraryStore,
    listener: Id,
}

/// A name of `len` characters, told apart by how it begins.
fn name(kind: &str, n: usize, len: usize) -> String {
    format!("{:x<len$}", format!("{kind} {n:04} "))
}

fn play(at_ms: i64, artist: &str, album: &str, title: &str) -> ImportRecord {
    ImportRecord {
        source_key: at_ms.to_be_bytes().to_vec(),
        played_at_ms: at_ms,
        track: TrackText {
            artist: artist.to_owned(),
            album: Some(album.to_owned()),
            title: title.to_owned(),
        },
        ids: Identifiers::default(),
        payload_json: "{}".to_owned(),
    }
}

fn heard(records: Vec<ImportRecord>) -> Heard {
    let request = |method| WriteRequest {
        method,
        command: None,
        client: None,
    };
    let clock = Arc::new(crate::testing::FixedClock::at(NOW));
    let entropy = Arc::new(OsEntropy);
    let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = LibraryStore::create_in_memory(
        &server,
        request("library.create"),
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let history = library.history();
    let account = history
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let listener = history.default_listener().unwrap().unwrap();
    super::zone(&library, listener);
    let batch = Batch {
        records,
        span: Span {
            from_ms: 0,
            to_ms: NOW,
        },
        cursor: r#"{"readBefore":1}"#.to_owned(),
    };
    let observations = Observations::Imports {
        account,
        batch: &batch,
        full: false,
    };
    history.ingest(observations).unwrap();
    Heard { library, listener }
}

/// The longest names here: with every field a row repeats them in, a few
/// hundred rows are far more than fit.
const LONG: usize = 1_200;

fn bytes(answer: &impl Serialize) -> usize {
    serde_json::to_string(answer).unwrap().len()
}

fn wire<W: From<R> + Serialize, R>(rows: Vec<R>) -> Vec<String> {
    let row = |row| serde_json::to_string(&W::from(row)).unwrap();
    rows.into_iter().map(row).collect()
}

/// Whether `rows` fit an answer, beside `rest` bytes.
fn fit_beside(rows: &[String], rest: usize) -> bool {
    rows.iter().map(|row| row.len() + 1).sum::<usize>() + rest <= MAX_MESSAGE_BYTES
}

/// Whether `rows` fit an answer with its frame, which is never this short.
fn fits(rows: &[String]) -> bool {
    fit_beside(rows, 100)
}

/// Reads a list from its start to its `total`, `limit` rows at a time, and
/// says how many rows each page had.
fn by_offset(
    limit: u32,
    read: &dyn Fn(u32, u32) -> (Vec<String>, u64),
) -> (Vec<String>, Vec<usize>) {
    let (mut all, mut pages) = (Vec::new(), Vec::new());
    loop {
        let (rows, total) = read(limit, u32::try_from(all.len()).unwrap());
        assert!(fits(&rows) && !rows.is_empty());
        pages.push(rows.len());
        all.extend(rows);
        if all.len() as u64 == total {
            return (all, pages);
        }
    }
}

/// Follows cursors from `first` until there is none, `limit` rows at a time.
/// Pages come oldest row first: read towards older plays, each goes before
/// the last.
fn by_cursor<C>(
    first: (Vec<String>, Option<C>),
    older: bool,
    read: impl Fn(C) -> (Vec<String>, Option<C>),
) -> (Vec<String>, Vec<usize>) {
    let (mut pages, mut page) = (Vec::new(), first);
    loop {
        assert!(fits(&page.0) && !page.0.is_empty());
        pages.push(page.0);
        let Some(cursor) = page.1 else { break };
        page = read(cursor);
    }
    let sizes = pages.iter().map(Vec::len).collect();
    if older {
        pages.reverse();
    }
    (pages.concat(), sizes)
}

/// Checks that no page but the last, of `pages` rows each of `all`, had room
/// for the next row on its way.
fn assert_full(all: &[String], pages: &[usize], older: bool) {
    let mut rows: Vec<String> = all.to_vec();
    if older {
        rows.reverse();
    }
    let mut at = 0;
    for page in &pages[..pages.len() - 1] {
        // The frame, and the answer's fields beside its rows, take no more.
        assert!(
            !fit_beside(&rows[at..=at + page], 1_000),
            "{pages:?} from {at}"
        );
        at += page;
    }
}

fn json<T: Serialize>(rows: &[T]) -> Vec<String> {
    let row = |row| serde_json::to_string(row).unwrap();
    rows.iter().map(row).collect()
}

/// The size of the message with `answer`, to a request with the longest ID that
/// "Answer size" in docs/internals/contract.md says one leaves room for.
fn message_bytes(answer: &impl Serialize) -> usize {
    const ID_BYTES: usize = 256;
    let message = Frame::Response(Response {
        id: Some(RequestId::Text("x".repeat(ID_BYTES - 2))),
        outcome: Ok(serde_json::to_value(answer).unwrap()),
    });
    message.encode().len()
}

/// Three hundred songs of as many artists and albums, heard twice, with a
/// short one before each the second time.
fn lists() -> Heard {
    let mut records = Vec::new();
    for n in 0..300 {
        let song = [
            name("Artist", n, LONG),
            name("Album", n, LONG),
            name("Song", n, LONG),
        ];
        let at = NOW - 20 * DAY + n as i64 * 60 * MINUTE;
        records.push(play(at - 400 * DAY, &song[0], &song[1], &song[2]));
        records.push(play(at, "Anchor", "Quay", "Mooring"));
        records.push(play(at + 4 * MINUTE, &song[0], &song[1], &song[2]));
    }
    heard(records)
}

/// `sessions` sessions of `plays` plays, all of one artist's, whose titles grow
/// from half of `len` to half as much again.
fn sessions(sessions: usize, plays: usize, len: usize) -> Heard {
    let artist = name("Artist", 0, len);
    let mut records = Vec::new();
    for session in 0..sessions {
        let at = NOW - 40 * DAY + session as i64 * (plays as i64 * 3 + 60) * MINUTE;
        for n in 0..plays {
            let song = session * plays + n;
            let title = name("Song", song, len / 2 + song * len / (sessions * plays));
            let album = name("Album", session, len);
            records.push(play(at + n as i64 * 3 * MINUTE, &artist, &album, &title));
        }
    }
    heard(records)
}

#[test]
fn ranked_lists_stop_short_and_go_on_by_offset() {
    let heard = lists();
    let history = heard.library.history();
    let scope = |subject| HistoryScope {
        from_date: Some("2026-01-01".to_owned()),
        subject,
        ..HistoryScope::default()
    };
    let params = |limit, offset| HeardListParams {
        limit: Some(limit),
        offset: Some(offset),
        scope: Some(scope(None)),
        series_by: (limit <= 100).then_some(SpanGranularity::Year),
        ..HeardListParams::default()
    };
    let plain = |limit, offset| HeardListParams {
        series_by: None,
        ..params(limit, offset)
    };
    let read = |what: &str, limit, offset| {
        let (listener, params) = (heard.listener, plain(limit, offset));
        match what {
            "artists" => {
                let answer = history.heard_artists(listener, params, TODAY).unwrap();
                assert!(bytes(&answer) <= MAX_MESSAGE_BYTES);
                (json(&answer.artists), answer.total)
            }
            "albums" => {
                let answer = history.heard_albums(listener, params, TODAY).unwrap();
                assert!(bytes(&answer) <= MAX_MESSAGE_BYTES);
                (json(&answer.albums), answer.total)
            }
            "songs" => {
                let answer = history.heard_songs(listener, params, TODAY).unwrap();
                assert!(bytes(&answer) <= MAX_MESSAGE_BYTES);
                (json(&answer.songs), answer.total)
            }
            _ => {
                let anchor = HistorySubject::song_keys("anchor".into(), "mooring".into());
                let params = HistoryNeighborsParams {
                    scope: scope(Some(anchor)),
                    direction: NeighborDirection::Next,
                    order: None,
                    limit: Some(limit),
                    offset: Some(offset),
                };
                let answer = history.history_neighbors(listener, params, TODAY).unwrap();
                assert!(bytes(&answer) <= MAX_MESSAGE_BYTES);
                (json(&answer.songs), answer.total)
            }
        }
    };
    for (what, most) in [
        ("artists", 1_000),
        ("albums", 1_000),
        ("songs", 500),
        ("neighbors", 500),
    ] {
        let (all, _) = by_offset(FEW, &|limit, offset| read(what, limit, offset));
        let (same, pages) = by_offset(most, &|limit, offset| read(what, limit, offset));
        assert!(pages.len() > 1, "{what}: {pages:?} rows fit");
        assert!(all.len() >= 300, "{what}: {}", all.len());
        assert_eq!(same, all, "{what}: {pages:?}");
        assert_full(&all, &pages, false);
    }
    // A trend is part of its row.
    let trends = history
        .heard_artists(heard.listener, params(100, 0), TODAY)
        .unwrap();
    assert!(
        trends
            .artists
            .iter()
            .all(|artist| artist.heard.series.is_some())
    );
}

#[test]
fn plays_stop_short_and_go_on_by_cursor() {
    let heard = sessions(1, 160, LONG);
    let history = heard.library.history();
    let artist = HistorySubject::artist_key(ritornel_domain::normalize::artist_key(&name(
        "Artist", 0, LONG,
    )));
    let cursor = |cursor: PlayCursor| ritornel_contract::PlayCursor {
        played_at_ms: cursor.at_ms,
        play_id: cursor.play_id.into(),
    };
    for subject in [None, Some(artist)] {
        let scope = |from_date: Option<&str>| {
            Some(HistoryScope {
                from_date: from_date.map(str::to_owned),
                subject: subject.clone(),
                ..HistoryScope::default()
            })
        };
        let read = |params| {
            history
                .history_plays(heard.listener, params, TODAY)
                .unwrap()
        };
        let older = |limit| {
            let page = |before| {
                let page = read(HistoryPlaysParams {
                    scope: scope(None),
                    before,
                    limit: Some(limit),
                    ..HistoryPlaysParams::default()
                });
                (wire::<HistoryPlay, _>(page.plays), page.older.map(cursor))
            };
            by_cursor(page(None), true, |before| page(Some(before)))
        };
        let newer = |limit| {
            let page = |after: Option<ritornel_contract::PlayCursor>| {
                let from = after.is_none().then_some("2000-01-01");
                let page = read(HistoryPlaysParams {
                    scope: scope(from),
                    after,
                    limit: Some(limit),
                    ..HistoryPlaysParams::default()
                });
                (wire::<HistoryPlay, _>(page.plays), page.newer.map(cursor))
            };
            by_cursor(page(None), false, |after| page(Some(after)))
        };
        let (all, _) = older(FEW);
        assert_eq!(all.len(), 160);
        for (same, pages) in [older(MAX_PLAYS), newer(FEW), newer(MAX_PLAYS)] {
            assert_eq!(same, all, "{pages:?}");
        }
        for (pages, older) in [(older(MAX_PLAYS).1, true), (newer(MAX_PLAYS).1, false)] {
            assert!(pages.len() > 1);
            assert_full(&all, &pages, older);
        }

        // Round a play, near an end or not, a page goes on both ways.
        for at in [0, 3, 80, 159] {
            let id: PlayId = serde_json::from_str::<HistoryPlay>(&all[at])
                .unwrap()
                .play
                .play_id;
            let around = read(HistoryPlaysParams {
                around_play_id: Some(id),
                scope: scope(None),
                limit: Some(MAX_PLAYS),
                ..HistoryPlaysParams::default()
            });
            let go_on = |before, after| {
                let page = read(HistoryPlaysParams {
                    scope: scope(None),
                    before,
                    after,
                    limit: Some(MAX_PLAYS),
                    ..HistoryPlaysParams::default()
                });
                (
                    wire::<HistoryPlay, _>(page.plays),
                    page.older.map(cursor),
                    page.newer.map(cursor),
                )
            };
            let (mut before, mut after) = (around.older.map(cursor), around.newer.map(cursor));
            let mut same = wire::<HistoryPlay, _>(around.plays);
            assert!(fits(&same) && same.len() < 160 && same.contains(&all[at]));
            while let Some(from) = before.take() {
                let (rows, older, _) = go_on(Some(from), None);
                same.splice(..0, rows);
                before = older;
            }
            while let Some(from) = after.take() {
                let (rows, _, newer) = go_on(None, Some(from));
                same.extend(rows);
                after = newer;
            }
            assert_eq!(same, all, "round play {at}");
        }
    }

    // As `history.recent` answers: newest first, on from its last play.
    let mut recent = Vec::new();
    let mut after = None;
    loop {
        let rows = history
            .recent_plays(heard.listener, MAX_PLAYS, after)
            .unwrap();
        let page = crate::recent_answer(rows, MAX_PLAYS as usize, 0).unwrap();
        assert!(fits(&json(&page.plays)));
        recent.extend(page.plays.into_iter().map(|play| play.play_id));
        let Some(next) = page.next else { break };
        after = Some(PlayCursor {
            at_ms: next.played_at_ms,
            play_id: next.play_id.into(),
        });
    }
    recent.reverse();
    let every = history.history_plays(
        heard.listener,
        HistoryPlaysParams {
            limit: Some(1),
            ..HistoryPlaysParams::default()
        },
        TODAY,
    );
    assert_eq!(
        recent.last(),
        every
            .unwrap()
            .plays
            .last()
            .map(|e| e.play.play_id.into())
            .as_ref()
    );
    assert_eq!(recent.len(), 160);
}

#[test]
fn sessions_stop_short_and_go_on_by_cursor() {
    let heard = sessions(24, 8, LONG);
    let history = heard.library.history();
    let artist = HistorySubject::artist_key(ritornel_domain::normalize::artist_key(&name(
        "Artist", 0, LONG,
    )));
    let cursor = |cursor: PlayCursor| ritornel_contract::PlayCursor {
        played_at_ms: cursor.at_ms,
        play_id: cursor.play_id.into(),
    };
    for subject in [None, Some(artist)] {
        let read = |around: Option<PlayId>, before, after: Option<_>, dated: bool, limit| {
            let page = history
                .history_sessions(
                    heard.listener,
                    HistorySessionsParams {
                        scope: Some(HistoryScope {
                            from_date: dated.then(|| "2000-01-01".to_owned()),
                            subject: subject.clone(),
                            ..HistoryScope::default()
                        }),
                        around_play_id: around,
                        before,
                        after,
                        limit: Some(limit),
                    },
                    TODAY,
                )
                .unwrap();
            let (older, newer) = (page.older.map(cursor), page.newer.map(cursor));
            (wire::<HistorySession, _>(page.sessions), older, newer)
        };
        let older = |limit| {
            let page = |before| {
                let (rows, older, _) = read(None, before, None, false, limit);
                (rows, older)
            };
            by_cursor(page(None), true, |before| page(Some(before)))
        };
        let newer = |limit| {
            let page = |after: Option<ritornel_contract::PlayCursor>| {
                let (rows, _, newer) = read(None, None, after, after.is_none(), limit);
                (rows, newer)
            };
            by_cursor(page(None), false, |after| page(Some(after)))
        };
        let (all, _) = older(FEW_SESSIONS);
        assert_eq!(all.len(), 24);
        for (same, pages) in [
            older(MAX_SESSIONS),
            newer(FEW_SESSIONS),
            newer(MAX_SESSIONS),
        ] {
            assert_eq!(same, all, "{pages:?}");
        }
        // Their plays are under the cap of 500, so only the size stops a page.
        for (pages, older) in [
            (older(MAX_SESSIONS).1, true),
            (newer(MAX_SESSIONS).1, false),
        ] {
            assert!(pages.len() > 1);
            assert_full(&all, &pages, older);
        }

        for at in [0, 12, 23] {
            let session: HistorySession = serde_json::from_str(&all[at]).unwrap();
            let id = session.plays[5].play.play.play_id;
            let (mut same, mut before, mut after) = read(Some(id), None, None, false, MAX_SESSIONS);
            assert!(fits(&same) && same.len() < 24 && same.contains(&all[at]));
            while let Some(from) = before.take() {
                let (rows, older, _) = read(None, Some(from), None, false, MAX_SESSIONS);
                same.splice(..0, rows);
                before = older;
            }
            while let Some(from) = after.take() {
                let (rows, _, newer) = read(None, None, Some(from), false, MAX_SESSIONS);
                same.extend(rows);
                after = newer;
            }
            assert_eq!(same, all, "round session {at}");
        }
    }
}

#[test]
fn opened_session_stops_short_and_goes_on_by_play() {
    let heard = sessions(1, 160, LONG);
    let history = heard.library.history();
    let read = |params: HistorySessionParams| {
        history
            .history_session(heard.listener, params, TODAY)
            .unwrap()
    };
    let open = |id: PlayId, limit| {
        read(HistorySessionParams {
            play_id: Some(id),
            limit: Some(limit),
            ..HistorySessionParams::default()
        })
    };
    let newest = history.recent_plays(heard.listener, 1, None).unwrap()[0].play_id;
    // Opened from any play in it, a session is read from its start.
    let whole = |limit| {
        let first = open(newest.into(), limit);
        assert_eq!(
            (first.play_count, first.omitted_before),
            (Some(160), Some(0))
        );
        assert_eq!(first.omitted_after, Some(160 - first.plays.len() as u64));
        let next = first.newer_play_id;
        by_cursor(
            (wire::<HistorySessionPlay, _>(first.plays), next),
            false,
            |after| {
                let page = read(HistorySessionParams {
                    after_play_id: Some(after.into()),
                    limit: Some(limit),
                    ..HistorySessionParams::default()
                });
                (
                    wire::<HistorySessionPlay, _>(page.plays),
                    page.newer_play_id,
                )
            },
        )
    };
    let (all, _) = whole(FEW);
    assert_eq!(all.len(), 160);
    let (same, pages) = whole(MAX_PLAYS);
    assert_eq!(same, all, "{pages:?}");
    assert!(pages.len() > 1);
    assert_full(&all, &pages, false);
    let id = |at: usize| -> PlayId {
        serde_json::from_str::<HistorySessionPlay>(&all[at])
            .unwrap()
            .play
            .play
            .play_id
    };

    // The plays between two, from either, with what is left of them.
    let between = |forward: bool, limit| {
        let page = |anchor: PlayId| {
            let params = if forward {
                HistorySessionParams {
                    after_play_id: Some(anchor),
                    until_play_id: Some(id(155)),
                    ..HistorySessionParams::default()
                }
            } else {
                HistorySessionParams {
                    before_play_id: Some(anchor),
                    until_play_id: Some(id(10)),
                    ..HistorySessionParams::default()
                }
            };
            let page = read(HistorySessionParams {
                limit: Some(limit),
                ..params
            });
            let (left, next) = if forward {
                (page.omitted_after, page.newer_play_id)
            } else {
                (page.omitted_before, page.older_play_id)
            };
            assert_eq!(next.is_some(), left != Some(0));
            (
                wire::<HistorySessionPlay, _>(page.plays),
                next.map(PlayId::from),
            )
        };
        by_cursor(page(id(if forward { 10 } else { 155 })), !forward, page)
    };
    for forward in [true, false] {
        for limit in [FEW, MAX_PLAYS] {
            let (same, pages) = between(forward, limit);
            assert_eq!(same, all[11..155], "forward {forward}: {pages:?}");
            assert!(pages.len() > 1);
            if limit == MAX_PLAYS {
                assert_full(&same, &pages, !forward);
            }
        }
    }
}

#[test]
fn session_opened_too_far_from_its_start_stops_short_round_the_play() {
    // Its start is more than `MAX_SESSION_WALK` plays before the one opened.
    let heard = sessions(1, 4_400, 250);
    let history = heard.library.history();
    let recent = history.recent_plays(heard.listener, 200, None).unwrap();
    let opened = recent[150].play_id;
    let open = |params: HistorySessionParams| {
        history
            .history_session(heard.listener, params, TODAY)
            .unwrap()
    };
    let first = open(HistorySessionParams {
        play_id: Some(opened.into()),
        limit: Some(MAX_PLAYS),
        ..HistorySessionParams::default()
    });
    assert_eq!(first.play_count, None);
    let ids = |page: &ritornel_history::HistorySessionResult| -> Vec<Id> {
        page.plays
            .iter()
            .map(|entry| entry.play.play.play_id)
            .collect()
    };
    let mut same = ids(&first);
    assert!(same.contains(&opened) && same.len() < MAX_PLAYS as usize);
    let (mut before, mut after) = (first.older_play_id, first.newer_play_id);
    assert!(fits(&wire::<HistorySessionPlay, _>(first.plays)));
    while let Some(from) = after.take() {
        let page = open(HistorySessionParams {
            after_play_id: Some(from.into()),
            ..HistorySessionParams::default()
        });
        same.extend(ids(&page));
        after = page.newer_play_id;
    }
    while let Some(from) = before.take() {
        let page = open(HistorySessionParams {
            before_play_id: Some(from.into()),
            ..HistorySessionParams::default()
        });
        same.splice(..0, ids(&page));
        before = page.older_play_id;
    }
    let mut every = Vec::new();
    let mut cursor = None;
    loop {
        let rows = history.recent_plays(heard.listener, 500, cursor).unwrap();
        let Some(last) = rows.last() else { break };
        cursor = Some(last.cursor());
        every.extend(rows.iter().map(|row| row.play_id));
    }
    every.reverse();
    assert_eq!(every.len(), 4_400);
    assert_eq!(same, every);
}

#[test]
fn search_gives_each_kind_its_share() {
    // Twenty names of twenty thousand characters are too many of any kind.
    let heard = heard(
        (0..20)
            .map(|n| {
                let at = NOW - DAY + n as i64 * MINUTE;
                let named = |kind| name(kind, n, 20_000);
                play(at, &named("Vale"), &named("Vale"), &named("Vale"))
            })
            .collect(),
    );
    let found = heard
        .library
        .history()
        .history_search(
            heard.listener,
            HistorySearchParams {
                query: "vale".to_owned(),
                scope: None,
                limit: Some(20),
            },
            TODAY,
        )
        .unwrap();
    assert!(bytes(&found) <= MAX_MESSAGE_BYTES);
    for (kind, rows, total) in [
        ("artists", found.artists.len(), found.totals.artists),
        ("albums", found.albums.len(), found.totals.albums),
        ("songs", found.songs.len(), found.totals.songs),
    ] {
        assert!((1..20).contains(&rows), "{kind}: {rows}");
        assert_eq!(total, 20, "{kind}");
    }
}

#[test]
fn daily_trends_of_a_hundred_artists_fit() {
    // A hundred artists heard each day of a year.
    let mut records = Vec::new();
    for artist in 0..100 {
        for day in 0..366 {
            let at = NOW - day * DAY - (artist + 1) * MINUTE;
            let artist = format!("Trend Artist {artist:03}");
            records.push(play(at, &artist, "Every Day", "Again"));
        }
    }
    let trends = heard(records);
    let read = |limit, offset| {
        let answer = trends
            .library
            .history()
            .heard_artists(
                trends.listener,
                HeardListParams {
                    limit: Some(limit),
                    offset: Some(offset),
                    scope: Some(HistoryScope {
                        from_date: Some("2025-11-15".to_owned()),
                        to_date: Some("2026-11-15".to_owned()),
                        ..HistoryScope::default()
                    }),
                    series_by: Some(SpanGranularity::Day),
                    ..HeardListParams::default()
                },
                TODAY,
            )
            .unwrap();
        assert!(bytes(&answer) <= MAX_MESSAGE_BYTES);
        (json(&answer.artists), answer.total)
    };
    let (all, _) = by_offset(FEW, &read);
    let (same, pages) = by_offset(100, &read);
    assert_eq!(same, all);
    assert_eq!((all.len(), pages.len()), (100, 2), "{pages:?}");
}

#[test]
fn songs_on_ten_albums_each_fit() {
    let mut records = Vec::new();
    for song in 0..500 {
        for album in 0..10 {
            records.push(play(
                NOW - DAY - (song * 10 + album) * MINUTE,
                &format!("Compilation Artist {song:03}"),
                &format!("Greatest Hits Volume {album:02}"),
                &format!("Common Song {song:03}"),
            ));
        }
    }
    let songs = heard(records);
    let read = |limit, offset| {
        let params = HeardListParams {
            limit: Some(limit),
            offset: Some(offset),
            ..HeardListParams::default()
        };
        let answer = songs
            .library
            .history()
            .heard_songs(songs.listener, params, TODAY)
            .unwrap();
        assert!(bytes(&answer) <= MAX_MESSAGE_BYTES);
        assert!(answer.songs.iter().all(|song| song.albums.len() == 10));
        (json(&answer.songs), answer.total)
    };
    let (all, _) = by_offset(FEW, &read);
    let (same, pages) = by_offset(500, &read);
    assert_eq!(same, all);
    assert_eq!((all.len(), pages.len()), (500, 2), "{pages:?}");
}

/// `play` with every field one can have, and `listens` listens.
fn with_every_field(play: Play, listens: usize) -> Play {
    let id = Id::from_bytes([7; 16]);
    let listen = PlayedCapture {
        observation_id: id.into(),
        started_at_ms: NOW,
        ended_at_ms: NOW,
        start_reason: "auto_advance".to_owned(),
        end_reason: "finished".to_owned(),
        start_position_ms: 0,
        end_position_ms: 200_000,
        played_ms: 200_000,
        continues_observation_id: None,
        zone_name: Some("Europe/Berlin".to_owned()),
    };
    Play {
        played_ms: Some(200_000),
        duration_ms: Some(200_000),
        track: PlayedTrack {
            track_id: Some(id.into()),
            recording_id: Some(id.into()),
            image_id: Some(id.into()),
            dominant_color: Some(DominantColor {
                hue: 210,
                saturation: 45,
            }),
            ..play.track
        },
        captures: vec![listen; listens],
        ..play
    }
}

/// `history.onThisDay` is the one list that is given whole, whatever its size:
/// it has nothing to say with that plays were left out. What one takes says how
/// many there can be before a message is past `MAX_MESSAGE_BYTES`, so a change
/// here is one to `docs/internals/contract.md` too.
#[test]
fn play_on_this_day_takes_what_the_docs_say() {
    let heard = heard(vec![play(
        NOW - DAY,
        &name("Artist", 1, 30),
        &name("Album", 1, 30),
        &name("Song", 1, 30),
    )]);
    let history = heard.library.history();
    let rows = history
        .plays_on_this_day(heard.listener, 1114, NOW)
        .unwrap();
    let mut plays: Vec<Play> = rows.into_iter().map(Into::into).collect();
    let imported = plays.pop().unwrap();
    // One of the library's, listened to here, with everything a play can say.
    let id = Id::from_bytes([7; 16]);
    let mut listened = with_every_field(imported.clone(), 1);
    listened.track.song_subject = Some(HistorySubject::song_recording(id.into()));
    listened.track.artist_subject = Some(HistorySubject::artist_id(id.into()));
    listened.track.album_subject = Some(HistorySubject::album_group(id.into()));
    assert_eq!((bytes(&imported), bytes(&listened)), (704, 1_189));
}

/// `history.artists` is older than the rule, so an answer that fits a message is
/// never cut, however little of the message is left.
#[test]
fn list_that_fits_a_message_is_whole() {
    let artist = |n| {
        let artist = name("Artist", n, 1_318);
        play(NOW - DAY + n as i64 * MINUTE, &artist, "Album", "Song")
    };
    let heard = heard((0..250).map(artist).collect());
    let params = HeardListParams {
        limit: Some(MAX_HEARD),
        ..HeardListParams::default()
    };
    let history = heard.library.history();
    let found = history
        .heard_artists(heard.listener, params, TODAY)
        .unwrap();
    assert_eq!((found.artists.len(), found.total), (250, 250));
    // Less is left than one more of them takes.
    let row = bytes(&found.artists[0]);
    let left = MAX_MESSAGE_BYTES - message_bytes(&found);
    assert!(left < row / 2, "{left} bytes are left of rows of {row}");
}

/// Sixty-four days of five songs each, and one of one song, by `artist` or each
/// by an artist of its own, on as many albums, whose names are `len` bytes.
fn busy_days(artist: Option<&str>, len: usize) -> Heard {
    let mut records = Vec::new();
    for n in 0..316 {
        let at = NOW - (n / 5 + 1) as i64 * DAY + (n % 5) as i64 * 5 * MINUTE;
        let named = |kind| name(kind, n, len);
        let artist = artist.map_or_else(|| named("Artist"), str::to_owned);
        records.push(play(at, &artist, &named("Album"), &named("Song")));
    }
    heard(records)
}

/// Those days, with the most played of `kind` in each.
fn top_of(
    heard: &Heard,
    subject: Option<HistorySubject>,
    (kind, limit): (SpanTopKind, u32),
    layers: Option<SpanLayers>,
) -> HistorySpan {
    let params = HistorySpanParams {
        scope: Some(HistoryScope {
            from_date: Some("2026-09-12".to_owned()),
            to_date: Some("2026-11-14".to_owned()),
            subject,
            ..HistoryScope::default()
        }),
        by: SpanGranularity::Day,
        top: Some(SpanTopParams {
            kind,
            limit: Some(limit),
        }),
        layers,
    };
    let history = heard.library.history();
    history.history_span(heard.listener, params, TODAY).unwrap()
}

fn top_lengths(span: &HistorySpan) -> Vec<usize> {
    let length = |bucket: &SpanBucket| bucket.top.as_ref().unwrap().len();
    span.buckets.iter().map(length).collect()
}

#[test]
fn top_lists_are_shortened_alike_to_the_most_that_fit() {
    let lengths = |most| [vec![1], vec![most; 63]].concat();
    for kind in [SpanTopKind::Albums, SpanTopKind::Songs] {
        // Three entries of these names in each bucket fit, and four do not.
        let heard = busy_days(None, 1_000);
        let three = top_of(&heard, None, (kind, 3), None);
        assert_eq!(top_lengths(&three), lengths(3));
        assert!(bytes(&three) <= MAX_MESSAGE_BYTES && bytes(&three) * 4 / 3 > MAX_MESSAGE_BYTES);
        for limit in [4, 5] {
            assert_eq!(top_of(&heard, None, (kind, limit), None), three);
        }
    }
    // Names of ordinary length are never shortened, and one entry is always
    // there.
    for (len, most) in [(30, 5), (6_000, 1)] {
        let span = top_of(&busy_days(None, len), None, (SpanTopKind::Songs, 5), None);
        assert_eq!(top_lengths(&span), lengths(most), "{len}");
        assert_eq!(span.plays, 316);
    }
}

#[test]
fn layers_fill_what_the_top_lists_leave() {
    let heard = busy_days(Some("Vale"), 900);
    let artist = || Some(HistorySubject::artist_key("vale".to_owned()));
    let top = (SpanTopKind::Songs, 5);
    let plain = top_of(&heard, artist(), top, None);
    let mut layered = top_of(&heard, artist(), top, Some(SpanLayers::Albums));
    assert!(bytes(&layered) <= MAX_MESSAGE_BYTES);
    assert!((1..316).contains(&layered.series.len()));
    layered.series.clear();
    for bucket in &mut layered.buckets {
        bucket.layers.clear();
    }
    assert_eq!(layered, plain);
}

/// The top lists are shortened before the layers are fitted: five entries leave
/// no room for any layer, and four leave some.
#[test]
fn shortened_top_lists_leave_room_for_layers() {
    let heard = busy_days(Some("Vale"), 1_600);
    let artist = Some(HistorySubject::artist_key("vale".to_owned()));
    let top = (SpanTopKind::Songs, 5);
    let span = top_of(&heard, artist, top, Some(SpanLayers::Albums));
    assert!(message_bytes(&span) <= MAX_MESSAGE_BYTES);
    assert_eq!(top_lengths(&span), [vec![1], vec![4; 63]].concat());
    assert!((1..316).contains(&span.series.len()));
    // A series kept is there with its plays.
    let layered = span.buckets.iter().flat_map(|bucket| &bucket.layers);
    assert_eq!(layered.count(), span.series.len());
}

/// How long "Answer size" in docs/internals/contract.md says a name can be with
/// every answer still in one message.
const NAMED: usize = 400;

/// Five hundred plays in one session, of as many songs, artists and albums with
/// names of that length, or with every second one of one song.
fn longest_names(anchored: bool) -> Heard {
    let song = |n: usize| {
        let named = |kind| name(kind, n, NAMED);
        let at = NOW - 2 * DAY + n as i64 * 3 * MINUTE;
        if anchored && n.is_multiple_of(2) {
            play(at, "Anchor", "Quay", "Mooring")
        } else {
            play(at, &named("Vale"), &named("Vale"), &named("Vale"))
        }
    };
    heard((0..500).map(song).collect())
}

fn assert_one_message(answer: &impl Serialize) {
    let bytes = message_bytes(answer);
    assert!(bytes <= MAX_MESSAGE_BYTES, "{bytes} bytes");
}

#[test]
fn longest_names_in_sessions() {
    let heard = longest_names(false);
    let params = HistorySessionsParams {
        limit: Some(MAX_SESSIONS),
        ..HistorySessionsParams::default()
    };
    let history = heard.library.history();
    let page = history.history_sessions(heard.listener, params, TODAY);
    let mut page = HistorySessions::from(page.unwrap());
    // A session is whole however large, so its plays must fit with every field.
    assert_eq!(page.sessions[0].plays.len(), MAX_SESSION_PLAYS as usize);
    for entry in &mut page.sessions[0].plays {
        entry.play.play = with_every_field(entry.play.play.clone(), 3);
        entry.play.session_start_play_id = Some(entry.play.play.play_id);
        entry.matched = Some(false);
        entry.omitted_before = Some(1_000);
    }
    assert_one_message(&page);
}

#[test]
fn longest_names_in_an_opened_session() {
    let heard = longest_names(false);
    let history = heard.library.history();
    let newest = history.recent_plays(heard.listener, 1, None).unwrap()[0].play_id;
    let params = HistorySessionParams {
        play_id: Some(newest.into()),
        limit: Some(MAX_PLAYS),
        ..HistorySessionParams::default()
    };
    let page = history.history_session(heard.listener, params, TODAY);
    assert_one_message(&HistorySessionPage::from(page.unwrap()));
}

#[test]
fn longest_names_in_plays() {
    let heard = longest_names(false);
    let params = HistoryPlaysParams {
        limit: Some(MAX_PLAYS),
        ..HistoryPlaysParams::default()
    };
    let history = heard.library.history();
    let page = history.history_plays(heard.listener, params, TODAY);
    assert_one_message(&HistoryPlays::from(page.unwrap()));
}

#[test]
fn longest_names_in_recent_plays() {
    let heard = longest_names(false);
    let history = heard.library.history();
    let plays = history.recent_plays(heard.listener, MAX_PLAYS, None);
    let answer = crate::recent_answer(plays.unwrap(), MAX_PLAYS as usize, u64::MAX);
    assert_one_message(&answer.unwrap());
}

/// The ranked lists at their largest: every row they can give, and a hundred
/// with a trend.
fn longest_lists(limit: u32) -> [HeardListParams; 2] {
    let trend = HeardListParams {
        scope: Some(HistoryScope {
            from_date: Some("2025-11-15".to_owned()),
            to_date: Some("2026-11-15".to_owned()),
            ..HistoryScope::default()
        }),
        series_by: Some(SpanGranularity::Day),
        limit: Some(MAX_SERIES_LIMIT),
        ..HeardListParams::default()
    };
    let rows = HeardListParams {
        limit: Some(limit),
        ..HeardListParams::default()
    };
    [rows, trend]
}

#[test]
fn longest_names_in_artists() {
    let heard = longest_names(false);
    let history = heard.library.history();
    for params in longest_lists(MAX_HEARD) {
        assert_one_message(
            &history
                .heard_artists(heard.listener, params, TODAY)
                .unwrap(),
        );
    }
}

#[test]
fn longest_names_in_albums() {
    let heard = longest_names(false);
    let history = heard.library.history();
    for params in longest_lists(MAX_HEARD) {
        assert_one_message(&history.heard_albums(heard.listener, params, TODAY).unwrap());
    }
}

#[test]
fn longest_names_in_songs() {
    let heard = longest_names(false);
    let history = heard.library.history();
    for params in longest_lists(MAX_SONGS) {
        assert_one_message(&history.heard_songs(heard.listener, params, TODAY).unwrap());
    }
}

#[test]
fn longest_names_in_neighbors() {
    let heard = longest_names(true);
    let anchor = HistorySubject::song_keys("anchor".to_owned(), "mooring".to_owned());
    let params = HistoryNeighborsParams {
        scope: HistoryScope {
            subject: Some(anchor),
            ..HistoryScope::default()
        },
        direction: NeighborDirection::Next,
        order: None,
        limit: Some(MAX_SONGS),
        offset: None,
    };
    let history = heard.library.history();
    let found = history.history_neighbors(heard.listener, params, TODAY);
    let found = found.unwrap();
    assert_eq!(found.songs.len(), 250);
    assert_one_message(&found);
}

#[test]
fn longest_names_in_search() {
    let heard = longest_names(false);
    let params = HistorySearchParams {
        query: "vale".to_owned(),
        scope: None,
        limit: Some(MAX_HISTORY_SEARCH),
    };
    let history = heard.library.history();
    let found = history.history_search(heard.listener, params, TODAY);
    let found = found.unwrap();
    let rows = (found.artists.len(), found.albums.len(), found.songs.len());
    assert_eq!(rows, (20, 20, 20));
    assert_one_message(&found);
}

/// Checks that what is always there of `span` fits a message with every field:
/// `about`, the buckets, and the first entry of each one's top.
fn assert_least_span_fits(mut span: HistorySpan) {
    let id = Id::from_bytes([7; 16]);
    span.series.clear();
    for bucket in &mut span.buckets {
        bucket.layers.clear();
        (bucket.plays, bucket.days) = (99_999, 366);
        let Some(top) = &mut bucket.top else { continue };
        top.truncate(1);
        top[0].image_id = Some(id.into());
        top[0].portrait = Some(true);
        top[0].dominant_color = Some(DominantColor {
            hue: 210,
            saturation: 45,
        });
    }
    assert_one_message(&span);
}

#[test]
fn longest_names_in_span() {
    let artist = name("Artist", 0, NAMED);
    let heard = busy_days(Some(&artist), NAMED);
    let subject = HistorySubject::artist_key(ritornel_domain::normalize::artist_key(&artist));
    let layers = Some(SpanLayers::Albums);
    let top = (SpanTopKind::Songs, MAX_SPAN_TOP);
    let span = top_of(&heard, Some(subject), top, layers);
    assert_one_message(&span);
    assert_eq!(span.buckets.len(), MAX_SPAN_TOP_BUCKETS as usize);
    assert_least_span_fits(span);
}

/// Only `year`, and `month` with no `top`, have as many buckets as the history
/// is long, which "Answer size" in docs/internals/contract.md takes to be two
/// centuries at most.
#[test]
fn longest_names_in_a_span_of_two_centuries() {
    const YEARS: usize = 200;
    // A play in the middle of each month, by the mean length of one.
    let song = |n| {
        let named = |kind| name(kind, n, NAMED);
        let at = NOW - DAY - n as i64 * 2_629_746_000;
        play(at, &named("Artist"), &named("Album"), &named("Song"))
    };
    let heard = heard((0..12 * YEARS).map(song).collect());
    let history = heard.library.history();
    let top = SpanTopParams {
        kind: SpanTopKind::Songs,
        limit: Some(MAX_SPAN_TOP),
    };
    for (by, top, buckets) in [
        (SpanGranularity::Year, Some(top), YEARS),
        (SpanGranularity::Month, None, 12 * YEARS),
    ] {
        let params = HistorySpanParams {
            scope: None,
            by,
            top,
            layers: Some(SpanLayers::ArtistFirstPlayedYear),
        };
        let span = history.history_span(heard.listener, params, TODAY).unwrap();
        assert_one_message(&span);
        // The first and last calendar years are part of two.
        assert!((buckets..=buckets + 1).contains(&span.buckets.len()));
        assert_least_span_fits(span);
    }
}
