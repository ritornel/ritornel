mod page_sweep;

use std::collections::VecDeque;
use std::sync::Mutex;

use gpui::{VisualContext as _, size};
use ritornel_contract::{
    CONTRACT_VERSION, ClientKind, Descriptor, ErrorCode, Frame, Heard, HeardAlbums, HeardArtists,
    HelloParams, HistorySessionPlay, HistorySubject, Id, LibraryEvent, Limits,
    MIN_CONTRACT_VERSION, Permission, PublicDescriptor, Response, RpcError, ServerRole,
};
use serde_json::Value;
use tokio::sync::oneshot;

use super::*;

fn shown_page(link: &Entity<Link>, cx: &mut Context<HistoryPage>) -> HistoryPage {
    let mut page = HistoryPage::new_dormant(link, cx);
    page.seen(true, cx);
    page
}

fn wait_for(
    cx: &mut gpui::TestAppContext,
    what: &str,
    mut done: impl FnMut(&mut gpui::TestAppContext) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::yield_now();
    }
}

/// The music the finder offers, in order.
fn found(page: &Entity<HistoryPage>, cx: &gpui::TestAppContext) -> Vec<ChosenMusic> {
    page.read_with(cx, |p, _| {
        (0..).map_while(|at| p.finder.chosen_at(at)).collect()
    })
}

/// Types `text` into the finder and lets the wait before it searches pass.
fn search_for(page: &Entity<HistoryPage>, text: &str, cx: &mut gpui::VisualTestContext) {
    page.update_in(cx, |p, window, cx| {
        p.finder.open(window, cx);
        p.finder_typed(text.to_owned(), window, cx);
    });
    cx.background_executor.advance_clock(crate::search::SETTLE);
    cx.run_until_parked();
}

pub(crate) fn is_idle(page: &Entity<HistoryPage>, cx: &gpui::TestAppContext) -> bool {
    page.read_with(cx, |p, _| {
        !p.is_reading()
            && !p.all_river.is_reading()
            && !p.subject_river.is_reading()
            && !p.year_river.is_reading()
            && !p.latest_reads.is_reading()
    })
}

/// The library revision the page last read the all-music span at.
fn read_at(page: &Entity<HistoryPage>, cx: &gpui::TestAppContext) -> u64 {
    page.read_with(cx, |p, _| {
        p.all_span.as_ref().map_or(0, |s| s.span.library_revision)
    })
}

fn two_year_gap_span_json(rev: u64) -> Value {
    // 2016 active, 2017 silent (0 plays), 2018 active.
    serde_json::json!({
        "plays": 35,
        "days": 12,
        "undated": 0,
        "todayDate": "2018-12-01",
        "series": [
            {"name": "2016", "cohortYear": 2016, "plays": 35}
        ],
        "buckets": [
            {
                "period": "2016-03", "plays": 10, "days": 4,
                "layers": [{"series": 0, "plays": 10}],
            },
            {
                "period": "2018-03", "plays": 25, "days": 8,
                "layers": [{"series": 0, "plays": 25}],
            },
        ],
        "libraryRevision": rev,
    })
}

fn empty_span_json() -> Value {
    serde_json::json!({
        "plays": 0, "days": 0, "undated": 0, "todayDate": "2026-12-20",
        "buckets": [], "series": [], "libraryRevision": 1,
    })
}

fn span_json(plays: u64, days: u64, rev: u64, buckets: Value) -> Value {
    serde_json::json!({
        "plays": plays, "days": days, "undated": 0, "todayDate": "2026-12-20",
        "buckets": buckets, "series": [], "libraryRevision": rev,
    })
}

fn empty_lists() -> Vec<(String, Result<Value, RpcError>)> {
    vec![
        (
            "history.artists".to_owned(),
            Ok(serde_json::json!({ "artists": [], "total": 0, "libraryRevision": 1 })),
        ),
        (
            "history.albums".to_owned(),
            Ok(serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 })),
        ),
        (
            "history.songs".to_owned(),
            Ok(serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 })),
        ),
    ]
}

fn rich_artists_json(count: usize, total: u64, rev: u64) -> Value {
    let artists = (0..count)
        .map(|i| HeardArtist {
            key: format!("artist-{i}"),
            name: format!("Artist {i}"),
            artist_id: None,
            subject: Some(HistorySubject::Artist {
                artist_id: None,
                key: Some(format!("artist-{i}")),
            }),
            image_id: None,
            portrait: None,
            dominant_color: None,
            heard: Heard {
                plays: (100 - i) as u64,
                days: Some(10),
                ..Default::default()
            },
        })
        .collect();
    serde_json::to_value(HeardArtists {
        artists,
        total,
        library_revision: rev,
    })
    .unwrap()
}

fn rich_albums_json(count: usize, total: u64, rev: u64) -> Value {
    let albums = (0..count)
        .map(|i| HeardAlbum {
            artist_key: format!("artist-{i}"),
            key: format!("album-{i}"),
            name: format!("Album {i}"),
            artist_name: format!("Artist {i}"),
            release_group_id: None,
            subject: Some(HistorySubject::Album {
                album: None,
                artist_key: Some(format!("artist-{i}")),
                key: Some(format!("album-{i}")),
            }),
            artist_subject: None,
            image_id: None,
            dominant_color: None,
            heard: Heard {
                plays: (80 - i) as u64,
                days: Some(8),
                ..Default::default()
            },
        })
        .collect();
    serde_json::to_value(HeardAlbums {
        albums,
        total,
        library_revision: rev,
    })
    .unwrap()
}

fn tall_span_json(rev: u64) -> Value {
    let buckets: Vec<Value> = (2005..2025)
        .map(|y| {
            serde_json::json!({
                "period": format!("{y}-03"),
                "plays": 100,
                "days": 30,
                "layers": [{"series": 0, "plays": 100}]
            })
        })
        .collect();
    serde_json::json!({
        "plays": 2000,
        "days": 600,
        "undated": 0,
        "todayDate": "2024-12-01",
        "series": [
            {"name": "2005", "cohortYear": 2005, "plays": 2000}
        ],
        "buckets": buckets,
        "libraryRevision": rev,
    })
}

fn reply_matches(planned: &str, method: &str, params: &Value) -> bool {
    if planned == method {
        return true;
    }
    if method == "history.sessions"
        && let Some(tag) = planned.strip_prefix("history.sessions:")
    {
        let shape = if params.get("before").is_some() {
            "before"
        } else if params.get("after").is_some() {
            "after"
        } else if params.get("aroundPlayId").is_some() {
            "around"
        } else if params
            .get("scope")
            .and_then(|s| s.get("fromDate"))
            .is_some()
        {
            "date"
        } else if params.get("limit").and_then(Value::as_u64) == Some(u64::from(LATEST_SESSIONS)) {
            "latest"
        } else {
            "refresh"
        };
        return tag == shape;
    }
    if method == "history.session"
        && let Some(tag) = planned.strip_prefix("history.session:")
    {
        let shape = if params.get("beforePlayId").is_some() {
            "before"
        } else if params.get("afterPlayId").is_some() {
            "after"
        } else {
            "open"
        };
        return tag == shape;
    }
    if method == "history.neighbors"
        && let Some(tag) = planned.strip_prefix("history.neighbors:")
    {
        return params.get("direction").and_then(Value::as_str) == Some(tag);
    }
    if method == "history.span"
        && let Some(tag) = planned.strip_prefix("history.span:")
    {
        let by = params.get("by").and_then(Value::as_str);
        let has_subject = params
            .get("scope")
            .and_then(|s| s.get("subject"))
            .is_some_and(|s| !s.is_null());
        let from = params
            .get("scope")
            .and_then(|s| s.get("fromDate"))
            .and_then(Value::as_str);
        let to = params
            .get("scope")
            .and_then(|s| s.get("toDate"))
            .and_then(Value::as_str);
        let span_year = from.zip(to).and_then(|(f, t)| {
            f.strip_suffix("-01-01")
                .filter(|y| t.strip_suffix("-12-31") == Some(*y))
        });
        let span_shape = match (span_year, from, to) {
            (Some(_), _, _) => Some("year"),
            (None, Some(_), Some(_)) => Some("month"),
            _ => None,
        };
        return match tag {
            "all-month" => by == Some("month") && !has_subject,
            "sub-month" => by == Some("month") && has_subject,
            other => by.is_some_and(|b| {
                other == b
                    || other
                        .strip_prefix(b)
                        .and_then(|s| s.strip_prefix(':'))
                        .is_some_and(|rest| {
                            span_shape == Some(rest)
                                || span_year.is_some_and(|y| rest.strip_prefix("year:") == Some(y))
                        })
            }),
        };
    }
    false
}

/// Programmable in-memory hub whose individual replies can be gated behind
/// a `oneshot::Receiver<()>` to test slow/out-of-order responses deterministically.
pub(crate) struct GatedReply {
    method: &'static str,
    outcome: Result<Value, RpcError>,
    gate: Option<oneshot::Receiver<()>>,
}

pub(crate) type AskedCalls = Arc<Mutex<Vec<(String, Value)>>>;

pub(crate) fn gated_hub(
    replies: Vec<GatedReply>,
    descriptor: Option<Descriptor>,
) -> (Net, AskedCalls) {
    let (send, mut calls) = tokio::sync::mpsc::channel::<String>(64);
    let (answer, receive) = tokio::sync::mpsc::channel::<String>(64);
    let _guard = crate::net::rt().enter();
    let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
    let asked: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let asked_bg = Arc::clone(&asked);
    let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
    let hello_desc = descriptor.clone();
    crate::net::rt().spawn(async move {
        while let Some(text) = calls.recv().await {
            let Ok(Frame::Request(req)) = Frame::decode(&text) else {
                continue;
            };
            if req.method == "server.hello"
                && let Some(desc) = &hello_desc
            {
                let res = serde_json::to_value(desc).unwrap();
                let frame = Frame::Response(Response {
                    id: Some(req.id),
                    outcome: Ok(res),
                })
                .encode();
                let _ = answer.send(frame).await;
                continue;
            }
            let params = req.params.clone().unwrap_or(Value::Null);
            asked_bg
                .lock()
                .unwrap()
                .push((req.method.clone(), params.clone()));
            let planned = {
                let mut q = queue.lock().unwrap();
                q.iter()
                    .position(|r| reply_matches(r.method, &req.method, &params))
                    .and_then(|idx| q.remove(idx))
            };
            let is_latest = reply_matches("history.sessions:latest", &req.method, &params);
            let answer_tx = answer.clone();
            let id = req.id;
            let method = req.method;
            tokio::spawn(async move {
                let outcome = match planned {
                    Some(GatedReply { outcome, gate, .. }) => {
                        if let Some(rx) = gate {
                            let _ = rx.await;
                        }
                        outcome
                    }
                    None if is_latest => Ok(serde_json::json!({
                        "sessions": [],
                        "older": null,
                        "newer": null,
                        "libraryRevision": 0
                    })),
                    None if method == "history.neighbors" => Ok(serde_json::json!({
                        "songs": [],
                        "total": 0,
                        "libraryRevision": 0
                    })),
                    None => Err(RpcError::new(
                        ErrorCode::Internal,
                        format!("unexpected {method}"),
                    )),
                };
                let resp = Response {
                    id: Some(id),
                    outcome,
                };
                let _ = answer_tx.send(Frame::Response(resp).encode()).await;
            });
        }
    });
    let role = descriptor
        .as_ref()
        .map_or(ServerRole::Hub, |d| d.server.role);
    if descriptor.is_some() {
        let hello = crate::net::rt().block_on(client.hello(&HelloParams {
            presence: None,
            name: "ritornel-desktop-gpui".to_owned(),
            kind: ClientKind::Desktop,
            version: "0.2.0".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: MIN_CONTRACT_VERSION,
        }));
        assert!(hello.is_ok(), "test hello failed: {hello:?}");
    }
    let net = match role {
        ServerRole::Satellite => Net::satellite(client, true),
        _ => Net::test_session(client, role),
    };
    (net, asked)
}

pub(crate) fn reply(method: &'static str, val: Value) -> GatedReply {
    GatedReply {
        method,
        outcome: Ok(val),
        gate: None,
    }
}

pub(crate) fn err_reply(method: &'static str, code: ErrorCode, msg: &str) -> GatedReply {
    GatedReply {
        method,
        outcome: Err(RpcError::new(code, msg)),
        gate: None,
    }
}

fn empty_list_replies() -> Vec<GatedReply> {
    vec![
        reply(
            "history.artists",
            serde_json::json!({ "artists": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply(
            "history.albums",
            serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ]
}

pub(crate) fn descriptor_with_contract(
    role: ServerRole,
    server_version: u32,
    hub_version: Option<u32>,
) -> Descriptor {
    Descriptor {
        server: PublicDescriptor {
            server_id: Id::from_bytes([0x41; 16]).into(),
            name: "Test Hub".to_owned(),
            role,
            revision: 1,
            contract_version: server_version,
            min_contract_version: MIN_CONTRACT_VERSION,
            capabilities: Vec::new(),
            limits: Limits {
                max_message_bytes: 1_048_576,
                max_page_rows: 200,
            },
            lists: Vec::new(),
            image_sizes: Vec::new(),
            public_key: None,
            proof: None,
        },
        permissions: vec![Permission::LibraryRead],
        token_role: None,
        hub_permissions: (role == ServerRole::Satellite).then(|| vec![Permission::LibraryRead]),
        hub_contract_version: hub_version,
        hub_min_contract_version: hub_version.map(|_| MIN_CONTRACT_VERSION),
        hub_capabilities: (role == ServerRole::Satellite).then(Vec::new),
    }
}

#[test]
fn expanded_lists_toggles_and_limits_independently() {
    let mut expanded = ExpandedLists::default();
    assert_eq!(expanded.limit(ListKind::Artists), COLLAPSED_LIMIT);
    assert_eq!(expanded.limit(ListKind::Albums), COLLAPSED_LIMIT);
    assert_eq!(expanded.limit(ListKind::Songs), COLLAPSED_LIMIT);

    assert!(expanded.toggle(ListKind::Albums));
    assert_eq!(expanded.limit(ListKind::Artists), COLLAPSED_LIMIT);
    assert_eq!(expanded.limit(ListKind::Albums), EXPANDED_LIMIT);
    assert_eq!(expanded.limit(ListKind::Songs), COLLAPSED_LIMIT);

    assert!(!expanded.toggle(ListKind::Albums));
    assert_eq!(expanded.limit(ListKind::Albums), COLLAPSED_LIMIT);
}

#[gpui::test]
fn a_new_session_hears_plays_counted_from_below_the_revision_last_read(
    cx: &mut gpui::TestAppContext,
) {
    use crate::places::tests::{Answers, hub};

    cx.executor().allow_parking();
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    page.update(cx, |page, _| page.announced = 50);
    let (net, _) = hub(Vec::new(), Answers::default());
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    let plays = LibraryEvent {
        library_revision: 3,
        catalog_revision: 1,
        changed: vec![LibraryChange::Stats],
    };
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(plays)));
    });
    page.read_with(cx, |page, _| {
        assert!(
            page.quiet.is_some(),
            "the plays are heard, to be read once they settle"
        );
    });
}

#[gpui::test]
fn album_titles_changed_are_read_again(cx: &mut gpui::TestAppContext) {
    use crate::places::tests::{Answers, hub};

    cx.executor().allow_parking();
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    let (net, _) = hub(Vec::new(), Answers::default());
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    let titles = LibraryEvent {
        library_revision: 3,
        catalog_revision: 3,
        changed: vec![LibraryChange::Metadata],
    };
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(titles)));
    });
    page.read_with(cx, |page, _| {
        assert!(page.quiet.is_some(), "the titles are read once they settle");
    });
}

#[gpui::test]
fn a_history_that_could_not_be_read_says_so_and_tries_again(cx: &mut gpui::TestAppContext) {
    use crate::places::tests::{Answers, hub};

    cx.executor().allow_parking();
    let refused_span = || {
        (
            "history.span".to_owned(),
            Err(RpcError::new(ErrorCode::Internal, "the store is busy")),
        )
    };
    let answers = Answers::default();
    if let Ok(mut answers) = answers.lock() {
        answers.push_back(refused_span());
        answers.extend(empty_lists());
        answers.push_back(refused_span());
        answers.push_back(("history.span".to_owned(), Ok(empty_span_json())));
    }
    let (net, asked) = hub(Vec::new(), answers);
    let net = Arc::new(net);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(net)));
    wait_for(cx, "first failure settled", |cx| is_idle(&page, cx));
    let first = page.read_with(cx, |page, _| page.all_river.problem_for(&()).cloned());
    assert!(first.is_some());
    assert!(page.read_with(cx, |page, _| page.ready()));

    for refusals in [2, 3] {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let button = cx.debug_bounds("try-again");
        assert!(button.is_some(), "Try again is drawn");
        cx.simulate_click(button.unwrap_or_default().center(), gpui::Modifiers::none());
        wait_for(cx, "retry settled", |cx| {
            asked.of("history.span").len() == refusals && is_idle(&page, cx)
        });
        if refusals == 2 {
            assert_eq!(
                page.read_with(cx, |page, _| page.all_river.problem_for(&()).cloned()),
                first
            );
        }
    }
    page.read_with(cx, |page, _| {
        assert!(
            !page.all_river.has_problem()
                && page.span_problem().is_none()
                && page.all_span.is_some()
                && page.view.is_some()
        );
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(cx.debug_bounds("notice").is_none());
}

#[gpui::test]
fn disconnect_clears_inflight_reads_and_reconnect_loads_again(cx: &mut gpui::TestAppContext) {
    use crate::places::tests::{Answers, hub};

    cx.executor().allow_parking();
    let answers = Answers::default();
    if let Ok(mut answers) = answers.lock() {
        answers.push_back(("history.span".to_owned(), Ok(empty_span_json())));
        answers.extend(empty_lists());
    }
    let (first, _) = hub(Vec::new(), answers);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(first))));
    wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.all_span.is_some() && p.view.is_some()));

    link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
    page.read_with(cx, |page, _| {
        assert!(page.net.is_none());
        assert!(!page.all_river.is_reading());
        assert!(!page.reading_any_view());
        assert!(page.quiet.is_none());
        assert!(
            page.all_span.is_some(),
            "keeps loaded data on screen while away"
        );
        assert!(page.ready());
    });

    let answers = Answers::default();
    if let Ok(mut answers) = answers.lock() {
        answers.push_back(("history.span".to_owned(), Ok(empty_span_json())));
        answers.extend(empty_lists());
    }
    let (second, asked) = hub(Vec::new(), answers);
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(second))));
    wait_for(cx, "reconnect load settled", |cx| is_idle(&page, cx));
    assert_eq!(asked.of("history.span").len(), 1);
}

#[gpui::test]
fn year_stepping_lens_and_expansion_query_with_expected_params(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let mut y2016_span = span_json(
        10,
        4,
        1,
        serde_json::json!([{"period": "2016-03-01", "plays": 10, "days": 1, "layers": []}]),
    );
    y2016_span["nextDate"] = serde_json::json!("2018-03-10");
    let mut y2018_span = span_json(
        25,
        8,
        1,
        serde_json::json!([{"period": "2018-03-10", "plays": 25, "days": 1, "layers": []}]),
    );
    y2018_span["previousDate"] = serde_json::json!("2016-03-01");

    let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
    replies.extend(empty_list_replies());
    // Open 2016:
    replies.push(reply("history.span:day", y2016_span));
    replies.extend(empty_list_replies());
    // Step later -> 2018 (skips silent 2017):
    replies.push(reply("history.span:day", y2018_span));
    replies.extend(empty_list_replies());
    // Switch lens to MostDays (reuses visible 2018 span):
    replies.extend(empty_list_replies());
    // Expand Artists on 2018 (MostDays):
    replies.push(reply("history.artists", rich_artists_json(12, 80, 1)));

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time settled", |cx| is_idle(&page, cx));
    {
        let calls = asked.lock().unwrap();
        let spans: Vec<&Value> = calls
            .iter()
            .filter(|(m, _)| m == "history.span")
            .map(|(_, p)| p)
            .collect();
        assert_eq!(spans.len(), 1, "All time must make one history.span call");
        assert_eq!(spans[0]["by"], "month");
        assert_eq!(spans[0]["layers"], "artist_first_played_year");
    }

    // Open 2016 and verify full-year scope (2016-01-01..=2016-12-31).
    page.update(cx, |page, cx| page.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "2016 settled", |cx| is_idle(&page, cx));
    {
        let calls = asked.lock().unwrap();
        let span_2016 = calls
            .iter()
            .rev()
            .find(|(m, _)| m == "history.span")
            .unwrap();
        assert_eq!(span_2016.1["scope"]["fromDate"], "2016-01-01");
        assert_eq!(span_2016.1["scope"]["toDate"], "2016-12-31");
    }

    // Stepping earlier at the first active year must do nothing.
    page.update(cx, |page, cx| page.step_when(-1, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2016));

    // Stepping later skips silent 2017 and lands on 2018.
    page.update(cx, |page, cx| page.step_when(1, cx));
    wait_for(cx, "2018 settled", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2018));
    assert_eq!(
        page.read_with(cx, |p, _| p.view.as_ref().map(|v| v.when)),
        Some(HistoryWhen::Year(2018))
    );

    // Stepping later at the last active year must do nothing.
    page.update(cx, |page, cx| page.step_when(1, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2018));

    // Switching lens queries with order = days.
    page.update(cx, |page, cx| page.set_lens(HistoryLens::MostDays, cx));
    wait_for(cx, "MostDays settled", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p.view.as_ref().map(|v| v.lens)),
        Some(HistoryLens::MostDays)
    );

    // Expanding Artists sends exact limit = 60 and loads the expanded items.
    page.update(cx, |page, cx| page.toggle_expand(ListKind::Artists, cx));
    wait_for(cx, "Artists expand settled", |cx| is_idle(&page, cx));
    {
        let calls = asked.lock().unwrap();
        let expand_call = calls
            .iter()
            .rev()
            .find(|(m, _)| m == "history.artists")
            .unwrap();
        assert_eq!(expand_call.1["order"], "days");
        assert_eq!(expand_call.1["limit"], 60);
        assert_eq!(expand_call.1["scope"]["fromDate"], "2018-01-01");
        assert_eq!(expand_call.1["scope"]["toDate"], "2018-12-31");
    }
    page.read_with(cx, |p, _| {
        let v = p.view.as_ref().unwrap();
        let artists = v.artists.ready().unwrap();
        assert_eq!(artists.loaded_limit, 60);
        assert_eq!(artists.items.len(), 12);
    });
}

#[gpui::test]
fn slow_answer_for_earlier_time_cannot_overwrite_cached_back_target(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (release_2018, gate_2018) = oneshot::channel();
    let y2016_span = span_json(10, 4, 1, serde_json::json!([]));
    let y2018_span = span_json(99, 30, 1, serde_json::json!([]));

    let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
    replies.extend(empty_list_replies());
    // Open 2016 (cached):
    replies.push(reply("history.span:day", y2016_span));
    replies.extend(empty_list_replies());
    // Open 2018 (held behind gate):
    replies.push(GatedReply {
        method: "history.span:day",
        outcome: Ok(y2018_span),
        gate: Some(gate_2018),
    });
    replies.extend(empty_list_replies());

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

    // Open 2016 so it is in cache.
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));
    let visit_2016 = page.read_with(cx, |p, cx| p.visit(cx));

    // Open 2018 (slow; stays in flight).
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018 request reached hub", |_| {
        asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "history.span")
            .count()
            >= 3
    });
    assert!(page.read_with(cx, |p, _| p.reading_any_view()));

    // Press Back to 2016 (cached) BEFORE 2018 answers.
    page.update(cx, |p, cx| p.restore(&visit_2016, cx));
    assert!(page.read_with(cx, |p, _| !p.reading_any_view()));

    // Now 2018's slow answer arrives; it must be ignored.
    let _ = release_2018.send(());
    wait_for(cx, "settled after stale release", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.when, HistoryWhen::Year(2016));
        let v = p.view.as_ref().unwrap();
        assert_eq!(v.when, HistoryWhen::Year(2016));
        assert_eq!(v.span_ready().unwrap().plays, 10);
    });
}

#[gpui::test]
fn reload_after_library_change_clears_cached_views(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let mut replies = vec![
        // Initial load (rev 1):
        reply("history.span:month", two_year_gap_span_json(1)),
    ];
    replies.extend(empty_list_replies());
    // Open 2016 at rev 1 (10 plays):
    replies.push(reply(
        "history.span:day",
        span_json(10, 4, 1, serde_json::json!([])),
    ));
    replies.extend(empty_list_replies());
    // Settled reload at rev 2:
    replies.push(reply("history.span:month", two_year_gap_span_json(2)));
    replies.extend(empty_list_replies());
    // Opening 2016 again after reload must re-read and get updated 22 plays:
    replies.push(reply(
        "history.span:day",
        span_json(22, 9, 2, serde_json::json!([])),
    ));
    replies.extend(empty_list_replies());

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "rev 1 all time loaded", |cx| is_idle(&page, cx));

    // Open 2016 (cached with 10 plays) then return to All time.
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "rev 1 2016 loaded", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        10
    );
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));

    // Library changes to rev 2 and settles.
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "rev 2 reload settled", |cx| {
        is_idle(&page, cx) && read_at(&page, cx) == 2
    });

    // Opening 2016 again must NOT serve the stale 10-play cache entry.
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "rev 2 2016 loaded", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        22
    );
}

#[gpui::test]
fn older_contract_hub_and_satellite_show_quiet_notice_with_no_history_calls(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    for (role, server_ver, hub_ver) in [
        (ServerRole::Hub, 19, None),
        (ServerRole::Satellite, 20, Some(19)),
    ] {
        let desc = descriptor_with_contract(role, server_ver, hub_ver);
        let (net, asked) = gated_hub(Vec::new(), Some(desc));
        let link = cx.update(crate::link::unlinked);
        let followed = link.clone();
        let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "older hub settled", |cx| is_idle(&page, cx));

        page.read_with(cx, |p, _| {
            assert!(p.hub_too_old());
            assert!(p.ready());
            assert!(p.all_span.is_none());
            assert!(p.active_problem().is_none(), "must not show failure notice");
            assert!(p.view.is_none());
        });
        assert!(
            asked.lock().unwrap().is_empty(),
            "older hub must receive zero History RPCs"
        );

        cx.simulate_window_resize(cx.window_handle(), size(px(1000.), px(700.)));
        assert!(cx.refresh().is_ok());
        assert!(cx.debug_bounds("history-hub-too-old").is_some());
        assert!(cx.debug_bounds("try-again").is_none());
        assert!(cx.debug_bounds("notice").is_none());
    }
}

#[cfg(feature = "dev-tools")]
#[gpui::test]
fn scripted_search_opens_no_field_on_an_older_hub(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let desc = descriptor_with_contract(ServerRole::Hub, 19, None);
    let (net, asked) = gated_hub(Vec::new(), Some(desc));
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    page.update_in(cx, |p, window, cx| {
        p.scripted("search alder", window, cx);
        assert!(!p.typing(window, cx));
    });
    cx.run_until_parked();
    assert!(asked.lock().unwrap().is_empty());
}

#[gpui::test]
fn expanding_list_while_new_time_is_loading_honours_expansion(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (release_first, gate_first) = oneshot::channel();
    let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
    replies.extend(empty_list_replies());
    // First (collapsed) 2016 load: span & artists held behind gate:
    let (release_artists_first, gate_artists_first) = oneshot::channel();
    replies.push(GatedReply {
        method: "history.span:day",
        outcome: Ok(span_json(10, 4, 1, serde_json::json!([]))),
        gate: Some(gate_first),
    });
    replies.push(GatedReply {
        method: "history.artists",
        outcome: Ok(rich_artists_json(6, 40, 1)),
        gate: Some(gate_artists_first),
    });
    replies.push(reply(
        "history.albums",
        serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 }),
    ));
    replies.push(reply(
        "history.songs",
        serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
    ));
    // Restarted (expanded) Artists read for 2016:
    replies.push(reply("history.artists", rich_artists_json(15, 40, 1)));

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

    // Start loading 2016, wait until its collapsed calls reach the hub while span/artists are
    // gated, then expand Artists before 2016 answers.
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "first 2016 batch reached hub", |_| {
        let log = asked.lock().unwrap();
        [
            "history.span",
            "history.artists",
            "history.albums",
            "history.songs",
        ]
        .iter()
        .all(|method| log.iter().filter(|(m, _)| m == method).count() >= 2)
    });
    page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
    let _ = release_first.send(());
    let _ = release_artists_first.send(());
    wait_for(cx, "expanded 2016 loaded", |cx| is_idle(&page, cx));

    page.read_with(cx, |p, _| {
        let v = p.view.as_ref().unwrap();
        assert_eq!(v.when, HistoryWhen::Year(2016));
        let artists = v.artists.ready().unwrap();
        assert_eq!(artists.loaded_limit, 60);
        assert_eq!(artists.items.len(), 15);
    });
    let last_artists = asked
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(m, _)| m == "history.artists")
        .unwrap()
        .1
        .clone();
    assert_eq!(last_artists["limit"], 60);
}

#[gpui::test]
fn partial_list_failure_shows_problem_and_caches_nothing(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
    replies.extend(empty_list_replies());
    // Opening 2016: span/artists/albums succeed, songs fails, then songs retry succeeds!
    replies.push(reply(
        "history.span:day",
        span_json(10, 4, 1, serde_json::json!([])),
    ));
    replies.push(reply("history.artists", rich_artists_json(3, 3, 1)));
    replies.push(reply("history.albums", rich_albums_json(3, 3, 1)));
    replies.push(err_reply(
        "history.songs",
        ErrorCode::Internal,
        "songs failed",
    ));
    replies.push(reply(
        "history.songs",
        serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
    ));

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "partial failure settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        let v = p.view.as_ref().unwrap();
        assert!(v.artists.is_ready(), "sibling Artists must stay visible");
        assert!(v.albums.is_ready(), "sibling Albums must stay visible");
        assert!(v.songs.is_failed(), "failed Songs slot must record error");
        assert!(
            p.find_cached(
                &HistoryWhat::All,
                HistoryWhen::Year(2016),
                HistoryLens::MostPlayed
            )
            .is_none(),
            "incomplete view with failed list must not be cached"
        );
    });
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-list-error-songs").is_some());

    // Retrying just Songs completes and caches the view.
    page.update(cx, |p, cx| p.retry_list(ListKind::Songs, cx));
    wait_for(cx, "songs retry settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert!(p.view.as_ref().unwrap().songs.is_ready());
        assert!(
            p.find_cached(
                &HistoryWhat::All,
                HistoryWhen::Year(2016),
                HistoryLens::MostPlayed
            )
            .is_some(),
            "completed view after list retry should cache"
        );
    });
}

#[gpui::test]
fn expand_failure_keeps_other_lists_and_survives_sibling_success(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (release_albums, gate_albums) = oneshot::channel();
    let mut replies = vec![
        reply("history.span:month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(6, 40, 1)),
        reply("history.albums", rich_albums_json(6, 30, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Open 2016 so we can restore the cached All time visit with expansions:
        reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ),
    ];
    replies.extend(empty_list_replies());
    // Restored All time expands Artists (fails) and Albums (succeeds AFTER Artists fails):
    replies.push(err_reply(
        "history.artists",
        ErrorCode::Internal,
        "artists expand failed",
    ));
    replies.push(GatedReply {
        method: "history.albums",
        outcome: Ok(rich_albums_json(15, 30, 1)),
        gate: Some(gate_albums),
    });

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));

    // Restore cached All time with both Artists and Albums expanded.
    let visit = HistoryVisit {
        what: HistoryWhat::All,
        when: HistoryWhen::AllTime,
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists {
            artists: true,
            albums: true,
            songs: false,
            ..ExpandedLists::default()
        },
        top: 0.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&visit, cx));
    wait_for(cx, "artists expand failure landed", |cx| {
        page.read_with(cx, |p, _| p.reading_lists.slot(ListKind::Artists).is_none())
    });

    // Now Albums succeeds AFTER Artists failed; Artists' failure must stay visible.
    let _ = release_albums.send(());
    wait_for(cx, "albums expand settled", |cx| is_idle(&page, cx));

    page.read_with(cx, |p, _| {
        assert!(
            p.active_problem().is_none(),
            "single-list expand failure must not replace whole body with full notice"
        );
        assert!(
            p.expand_failed(ListKind::Artists),
            "Artists inline failure must survive Albums succeeding"
        );
        assert!(!p.expand_failed(ListKind::Albums));
        assert!(
            !p.expanded.artists,
            "failed Artists expansion must not remain marked expanded with 6 rows"
        );
        assert!(p.expanded.albums);
        let v = p.view.as_ref().unwrap();
        assert_eq!(v.artists.ready().unwrap().items.len(), 6);
        assert_eq!(v.albums.ready().unwrap().items.len(), 15);
    });

    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-expand-error-artists").is_some());
    assert!(cx.debug_bounds("history-expand-error-albums").is_none());
}

#[gpui::test]
fn header_facts_stay_pending_until_new_time_view_matches(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (release_2016, gate_2016) = oneshot::channel();
    let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
    replies.extend(empty_list_replies());
    replies.push(GatedReply {
        method: "history.span:day",
        outcome: Ok(span_json(10, 4, 1, serde_json::json!([]))),
        gate: Some(gate_2016),
    });
    replies.extend(empty_list_replies());

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-facts-pending").is_none());

    // Switch to 2016 while its view is still loading: facts must show pending, not All time.
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    cx.run_until_parked();
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-facts-pending").is_some());

    // Once 2016 answers, pending clears and matching facts render.
    let _ = release_2016.send(());
    wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-facts-pending").is_none());
    assert!(cx.debug_bounds("header-facts").is_some());
}

#[gpui::test]
fn uncached_back_visit_waits_for_view_and_layout_before_restoring_scroll(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (release_restore, gate_restore) = oneshot::channel();
    let mut replies = vec![reply("history.span:month", tall_span_json(1))];
    replies.extend(empty_list_replies());
    // Restored uncached AllTime MostDays visit (reuses AllTime's span; artists gated):
    replies.push(GatedReply {
        method: "history.artists",
        outcome: Ok(rich_artists_json(6, 6, 1)),
        gate: Some(gate_restore),
    });
    replies.push(reply(
        "history.albums",
        serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 }),
    ));
    replies.push(reply(
        "history.songs",
        serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
    ));

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(900.), px(500.)));
    assert!(cx.refresh().is_ok());

    // Restore an uncached visit with scroll = 240.
    let target_visit = HistoryVisit {
        what: HistoryWhat::All,
        when: HistoryWhen::AllTime,
        lens: HistoryLens::MostDays,
        expanded: ExpandedLists::default(),
        top: 240.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&target_visit, cx));

    // Render 8 frames while the uncached response is still in flight; scroll must stay pending!
    for _ in 0..8 {
        assert!(cx.refresh().is_ok());
    }
    assert_eq!(
        page.read_with(cx, |p, _| p.pending_scroll),
        Some(PendingScroll::WaitingForView {
            target: 240.,
            anchor: 0.,
        })
    );

    // Release the response; frame 1 measures layout height and frame 2 applies scroll.
    let _ = release_restore.send(());
    wait_for(cx, "restored view loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert!(cx.refresh().is_ok());

    page.read_with(cx, |p, cx| {
        assert_eq!(p.pending_scroll, None);
        assert!(
            (p.scroll.read(cx).top() - 240.).abs() < 1.,
            "expected scroll ~240 after layout, got {}",
            p.scroll.read(cx).top()
        );
    });
}

#[gpui::test]
fn scrollbar_fade_timer_keeps_pending_scroll_and_user_scroll_cancels_it(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    // Part (i): jump to 120, restore uncached visit with top 240, advance 2s (past 900ms
    // scrollbar fade timer) with no input -> restore stays pending and applies when view lands.
    let (release_restore, gate_restore) = oneshot::channel();
    let (release_cancel, gate_cancel) = oneshot::channel();
    let replies = vec![
        reply("history.span:month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(6, 6, 1)),
        reply("history.albums", rich_albums_json(6, 6, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // First uncached restore (MostDays reuses AllTime's span):
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(6, 6, 1)),
            gate: Some(gate_restore),
        },
        reply("history.albums", rich_albums_json(6, 6, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Second uncached restore (Year 2016) to test real user scroll cancellation:
        GatedReply {
            method: "history.span:day",
            outcome: Ok(tall_span_json(1)),
            gate: Some(gate_cancel),
        },
        reply("history.artists", rich_artists_json(6, 6, 1)),
        reply("history.albums", rich_albums_json(6, 6, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial tall view loaded", |cx| is_idle(&page, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(900.), px(500.)));
    assert!(cx.refresh().is_ok());

    // Jump to 120 (arms ScrollState's 900ms fade timer).
    let scroll = page.read_with(cx, |p, _| p.scroll.clone());
    scroll.update(cx, |s, cx| s.jump(120., 500., cx));
    assert!((scroll.read_with(cx, |s, _| s.top()) - 120.).abs() < 1.);

    // Restore uncached visit with top 240, then advance 2s with no input.
    let visit_days = HistoryVisit {
        what: HistoryWhat::All,
        when: HistoryWhen::AllTime,
        lens: HistoryLens::MostDays,
        expanded: ExpandedLists::default(),
        top: 240.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&visit_days, cx));
    cx.background_executor.advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(
        page.read_with(cx, |p, _| p.pending_scroll),
        Some(PendingScroll::WaitingForView {
            target: 240.,
            anchor: 120.,
        }),
        "scrollbar fade timer must not cancel pending Back scroll restore"
    );

    let _ = release_restore.send(());
    wait_for(cx, "restored MostDays loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert!(cx.refresh().is_ok());
    assert!(
        (scroll.read_with(cx, |s, _| s.top()) - 240.).abs() < 1.,
        "restore must still apply 240 after fade timer fired"
    );

    // Part (ii): a real user scroll while waiting DOES cancel the pending restore.
    let visit_year = HistoryVisit {
        what: HistoryWhat::All,
        when: HistoryWhen::Year(2016),
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists::default(),
        top: 360.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&visit_year, cx));
    assert!(page.read_with(cx, |p, _| p.pending_scroll.is_some()));

    // User scrolls down by 40pt (240 -> 280) while the response is still in flight.
    scroll.update(cx, |s, cx| s.jump(40., 500., cx));
    cx.run_until_parked();
    assert_eq!(
        page.read_with(cx, |p, _| p.pending_scroll),
        None,
        "real user scroll must cancel pending restore"
    );

    let _ = release_cancel.send(());
    wait_for(cx, "2016 loaded after cancel", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert!(cx.refresh().is_ok());
    assert!(
        (scroll.read_with(cx, |s, _| s.top()) - 280.).abs() < 1.,
        "scroll must stay at user position 280 instead of jumping to cancelled 360"
    );
}

#[gpui::test]
fn history_emptied_while_in_year_settles_on_all_time(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
    replies.extend(empty_list_replies());
    // Open 2016:
    replies.push(reply(
        "history.span:day",
        span_json(10, 4, 1, serde_json::json!([])),
    ));
    replies.extend(empty_list_replies());
    // Settled reload at rev 2: all-music span is now empty!
    let (release_old_year, gate_old_year) = oneshot::channel();
    replies.push(reply(
        "history.span:month",
        span_json(0, 0, 2, serde_json::json!([])),
    ));
    // The reload's initial 2016 read (held until river resets to AllTime):
    replies.push(GatedReply {
        method: "history.span:day",
        outcome: Ok(span_json(0, 0, 2, serde_json::json!([]))),
        gate: Some(gate_old_year),
    });
    replies.extend(empty_list_replies());
    // The replacement AllTime lists started by sync_view (reuses the empty all-music span):
    replies.extend(empty_list_replies());

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));

    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    let _ = release_old_year.send(());
    wait_for(cx, "emptied history settled on all time", |cx| {
        is_idle(&page, cx) && page.read_with(cx, |p, _| p.when == HistoryWhen::AllTime)
    });
    page.read_with(cx, |p, _| {
        assert_eq!(p.when, HistoryWhen::AllTime);
        assert!(!p.reading_any_view());
        let v = p.view.as_ref().unwrap();
        assert_eq!(v.when, HistoryWhen::AllTime);
        assert_eq!(v.span_ready().unwrap().plays, 0);
    });
}

#[gpui::test]
fn older_hub_drops_year_back_to_all_time_and_emits_sync(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let mut v20_replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
    v20_replies.extend(empty_list_replies());
    v20_replies.push(reply(
        "history.span:day",
        span_json(10, 4, 1, serde_json::json!([])),
    ));
    v20_replies.extend(empty_list_replies());
    let (v20_net, _) = gated_hub(v20_replies, None);

    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    let synced: Arc<Mutex<Vec<HistoryWhen>>> = Arc::new(Mutex::new(Vec::new()));
    let synced_log = Arc::clone(&synced);
    let _sub = cx.update(|cx| {
        cx.subscribe(&page, move |_, event: &HistoryEvent, _| {
            if let HistoryEvent::Sync(visit) = event {
                synced_log.lock().unwrap().push(visit.when);
            }
        })
    });

    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(v20_net))));
    wait_for(cx, "v20 all time loaded", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "v20 2016 loaded", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2016));

    // Reconnect to a contract-19 hub: Year(2016) must drop to AllTime AND emit Sync,
    // clearing the prior hub's river and sending zero History RPCs.
    let v19_desc = descriptor_with_contract(ServerRole::Hub, 19, None);
    let (v19_net, v19_asked) = gated_hub(Vec::new(), Some(v19_desc));
    synced.lock().unwrap().clear();
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(v19_net))));
    wait_for(cx, "v19 settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert!(p.hub_too_old());
        assert_eq!(p.when, HistoryWhen::AllTime);
        assert!(p.all_span.is_none());
        assert!(p.view.is_none());
    });
    assert!(v19_asked.lock().unwrap().is_empty());
    assert!(
        synced.lock().unwrap().contains(&HistoryWhen::AllTime),
        "dropping Year to AllTime on older hub must emit HistoryEvent::Sync"
    );
}

#[gpui::test]
fn older_hub_recovers_when_hub_upgrades_while_open(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let v19_desc = descriptor_with_contract(ServerRole::Hub, 19, None);
    let (v19_net, _) = gated_hub(Vec::new(), Some(v19_desc));
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(v19_net))));
    wait_for(cx, "v19 settled", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.hub_too_old()));

    // Hub is updated to contract 20 while the app stays open: hub_too_old must clear.
    let mut upgraded_replies = vec![reply("history.span:month", two_year_gap_span_json(2))];
    upgraded_replies.extend(empty_list_replies());
    upgraded_replies.push(reply(
        "history.span:day",
        span_json(12, 5, 2, serde_json::json!([])),
    ));
    upgraded_replies.extend(empty_list_replies());
    let (upgraded_net, _) = gated_hub(upgraded_replies, None);
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Connected(Arc::new(upgraded_net)))
    });
    wait_for(cx, "upgraded v20 loaded", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert!(!p.hub_too_old(), "hub_too_old must clear after hub upgrade");
        assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 35);
    });
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "post-upgrade 2016 loaded", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        12
    );
}

#[gpui::test]
fn reload_waits_for_view_read_in_flight_then_replaces_it(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (release_old, gate_old) = oneshot::channel();
    let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
    replies.extend(empty_list_replies());
    // First 2016 read (10 plays) held behind gate:
    replies.push(GatedReply {
        method: "history.span:day",
        outcome: Ok(span_json(10, 4, 1, serde_json::json!([]))),
        gate: Some(gate_old),
    });
    replies.extend(empty_list_replies());
    // Reload at rev 2 for the same Year(2016) (22 plays):
    replies.push(reply("history.span:month", two_year_gap_span_json(2)));
    replies.push(reply(
        "history.span:day",
        span_json(22, 9, 2, serde_json::json!([])),
    ));
    replies.extend(empty_list_replies());

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

    // Open 2016 (old read is held at hub).
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    let old_span_epoch = page.read_with(cx, |p, _| p.span_epoch);
    wait_for(cx, "old 2016 read reached hub", |_| {
        let log = asked.lock().unwrap();
        [
            "history.span",
            "history.artists",
            "history.albums",
            "history.songs",
        ]
        .iter()
        .all(|method| log.iter().filter(|(m, _)| m == method).count() >= 2)
    });

    // A change settles while that read is out: it is not asked over again, though
    // the lists beside it are.
    let year_reads = || {
        let log = asked.lock().unwrap();
        log.iter().filter(|(_, p)| p["by"] == "day").count()
    };
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "the lists read again", |cx| {
        page.read_with(cx, |p, _| !p.reload_due && !p.reading_lists.any_running())
    });
    assert_eq!(year_reads(), 1);
    let _ = release_old.send(());
    wait_for(cx, "reload 2016 answer landed", |cx| {
        is_idle(&page, cx) && read_at(&page, cx) == 2
    });
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        22
    );

    // An answer from before the reload that arrives after it is dropped.
    let stale_span: HistorySpan =
        serde_json::from_value(span_json(10, 4, 1, serde_json::json!([]))).unwrap();
    page.update(cx, |p, cx| {
        p.finish_span_read(
            old_span_epoch,
            HistoryWhat::All,
            HistoryWhen::Year(2016),
            Ok(stale_span),
            cx,
        );
    });
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        22,
        "late old-epoch answer for same view must not overwrite newer reload"
    );
}

#[gpui::test]
fn cache_hit_restore_loads_missing_expansions(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let mut replies = vec![
        reply("history.span:month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(6, 40, 1)),
        reply("history.albums", rich_albums_json(6, 6, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // 2016:
        reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ),
    ];
    replies.extend(empty_list_replies());
    // Missing Artists expansion fetched on cache-hit restore of All time:
    replies.push(reply("history.artists", rich_artists_json(15, 40, 1)));

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time loaded collapsed", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));

    let visit = HistoryVisit {
        what: HistoryWhat::All,
        when: HistoryWhen::AllTime,
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists {
            artists: true,
            albums: false,
            songs: false,
            ..ExpandedLists::default()
        },
        top: 0.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&visit, cx));
    wait_for(cx, "missing expansion loaded", |cx| is_idle(&page, cx));

    page.read_with(cx, |p, _| {
        let v = p.view.as_ref().unwrap();
        assert_eq!(v.when, HistoryWhen::AllTime);
        let artists = v.artists.ready().unwrap();
        assert_eq!(artists.loaded_limit, 60);
        assert_eq!(artists.items.len(), 15);
    });
    let last_artists = asked
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(m, _)| m == "history.artists")
        .unwrap()
        .1
        .clone();
    assert_eq!(last_artists["limit"], 60);
}

#[gpui::test]
fn each_read_renders_as_it_arrives_with_placeholders_for_pending_lists(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (rel_span, gate_span) = oneshot::channel();
    let (rel_artists, gate_artists) = oneshot::channel();
    let (rel_albums, gate_albums) = oneshot::channel();
    let (rel_songs, gate_songs) = oneshot::channel();
    let replies = vec![
        GatedReply {
            method: "history.span:month",
            outcome: Ok(tall_span_json(1)),
            gate: Some(gate_span),
        },
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(6, 40, 1)),
            gate: Some(gate_artists),
        },
        GatedReply {
            method: "history.albums",
            outcome: Ok(rich_albums_json(6, 30, 1)),
            gate: Some(gate_albums),
        },
        GatedReply {
            method: "history.songs",
            outcome: Ok(serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 })),
            gate: Some(gate_songs),
        },
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(900.)));

    // Step 1: Artists arrives while all-music span, Albums, and Songs are still in flight ->
    // Artists draws, facts pending, Albums/Songs/Years hold quiet placeholders.
    let _ = rel_artists.send(());
    wait_for(cx, "artists landed", |cx| {
        page.read_with(cx, |p, _| {
            p.view.as_ref().is_some_and(|v| v.artists.is_ready())
        })
    });
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-facts-pending").is_some());
    assert!(cx.debug_bounds("history-placeholder-artists").is_none());
    assert!(cx.debug_bounds("history-placeholder-albums").is_some());
    assert!(cx.debug_bounds("history-placeholder-songs").is_some());
    assert!(cx.debug_bounds("history-placeholder-times").is_some());

    // Step 2: all-music span arrives -> river, header facts & Years draw immediately.
    let _ = rel_span.send(());
    wait_for(cx, "span landed", |cx| {
        page.read_with(cx, |p, _| {
            p.all_span.is_some()
                && p.view
                    .as_deref()
                    .and_then(ViewSnapshot::span_ready)
                    .is_some()
        })
    });
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("header-facts").is_some());
    assert!(cx.debug_bounds("history-facts-pending").is_none());
    assert!(cx.debug_bounds("history-placeholder-times").is_none());
    assert!(cx.debug_bounds("history-placeholder-albums").is_some());
    assert!(cx.debug_bounds("history-placeholder-songs").is_some());

    // Step 3: albums arrives -> Albums renders while Songs keeps placeholder.
    let _ = rel_albums.send(());
    wait_for(cx, "albums landed", |cx| {
        page.read_with(cx, |p, _| p.view.as_ref().unwrap().albums.is_ready())
    });
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-placeholder-albums").is_none());
    assert!(cx.debug_bounds("history-placeholder-songs").is_some());

    // Step 4: songs arrives -> all placeholders gone and full view cached.
    let _ = rel_songs.send(());
    wait_for(cx, "songs landed", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-placeholder-songs").is_none());
    assert!(page.read_with(cx, |p, _| {
        p.find_cached(
            &HistoryWhat::All,
            HistoryWhen::AllTime,
            HistoryLens::MostPlayed,
        )
        .is_some()
    }));
}

#[gpui::test]
fn dormant_history_warms_all_time_after_delay_and_opening_reuses_it(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let mut replies = vec![reply("history.span:month", two_year_gap_span_json(1))];
    replies.extend(empty_list_replies());

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    cx.run_until_parked();
    assert_eq!(
        asked.lock().unwrap().len(),
        0,
        "must not read before WARM_DELAY"
    );

    cx.background_executor.advance_clock(WARM_DELAY);
    wait_for(cx, "background warm completed", |cx| {
        is_idle(&page, cx) && page.read_with(cx, |p, _| p.all_span.is_some())
    });
    let warm_calls = asked.lock().unwrap().len();
    assert_eq!(warm_calls, 5);

    // Opening History after warm finished reuses the loaded data with zero extra RPCs:
    // page must stay idle immediately after seen(true), not start a second load.
    page.update(cx, |p, cx| p.seen(true, cx));
    assert!(
        is_idle(&page, cx),
        "opening History after dormant load must stay idle immediately"
    );
    cx.run_until_parked();
    assert_eq!(asked.lock().unwrap().len(), warm_calls);
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        35
    );
}

#[gpui::test]
fn silent_layout_clamp_before_scrollbar_fade_does_not_cancel_back_restore(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (release_back, gate_back) = oneshot::channel();
    let replies = vec![
        reply("history.span:month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(6, 60, 1)),
        reply("history.albums", rich_albums_json(6, 6, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Expanding Artists to 60 makes the page very tall:
        reply("history.artists", rich_artists_json(60, 60, 1)),
        // Back to uncached collapsed MostDays visit (shorter than 60-row Artists;
        // reuses AllTime's span):
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(6, 60, 1)),
            gate: Some(gate_back),
        },
        reply("history.albums", rich_albums_json(6, 6, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(500.)));
    assert!(cx.refresh().is_ok());

    // Expand Artists to 60 and scroll to the bottom (arms 900ms scrollbar fade timer).
    page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
    wait_for(cx, "60 artists loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let scroll = page.read_with(cx, |p, _| p.scroll.clone());
    let tall_max = scroll.read_with(cx, |s, _| s.max());
    assert!(
        tall_max > 1500.,
        "expanded 60-row page must be tall, got {tall_max}"
    );
    scroll.update(cx, |s, cx| s.jump(tall_max, 500., cx));
    let bottom = scroll.read_with(cx, |s, _| s.top());
    assert!(bottom > 1500.);

    // Press Back within 0.9s to an uncached collapsed visit saved at 240.
    let back_visit = HistoryVisit {
        what: HistoryWhat::All,
        when: HistoryWhen::AllTime,
        lens: HistoryLens::MostDays,
        expanded: ExpandedLists::default(),
        top: 240.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&back_visit, cx));
    // Frame 1 lays out the shorter loading placeholders (updating ScrollState's extent);
    // Frame 2 runs scroll.frame(), silently clamping scroll.top() to the shorter max.
    assert!(cx.refresh().is_ok());
    page.update(cx, |_, cx| cx.notify());
    assert!(cx.refresh().is_ok());
    let clamped = scroll.read_with(cx, |s, _| s.top());
    assert!(clamped < bottom, "shorter content must clamp scroll.top()");

    // Advance past the 900ms scrollbar fade timer: silent clamp must NOT cancel pending_scroll!
    cx.background_executor.advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert!(
        matches!(
            page.read_with(cx, |p, _| p.pending_scroll),
            Some(PendingScroll::WaitingForView { target, .. }) if (target - 240.).abs() < 0.5
        ),
        "scrollbar fade after silent layout clamp must not cancel pending Back restore"
    );

    let _ = release_back.send(());
    wait_for(cx, "restored collapsed visit loaded", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());
    assert!(cx.refresh().is_ok());
    assert!(
        (scroll.read_with(cx, |s, _| s.top()) - 240.).abs() < 1.,
        "scroll must restore to 240 after layout"
    );
}

#[gpui::test]
fn empty_history_span_retry_clears_notice_even_when_view_lands_first(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (rel_retry_river, gate_retry_river) = oneshot::channel();
    let mut replies = vec![
        // First load: all-music span fails, empty lists succeed.
        err_reply("history.span:month", ErrorCode::Internal, "river failed"),
    ];
    replies.extend(empty_list_replies());
    // Retry: empty lists land first, THEN empty all-music span succeeds.
    replies.push(GatedReply {
        method: "history.span:month",
        outcome: Ok(empty_span_json()),
        gate: Some(gate_retry_river),
    });
    replies.extend(empty_list_replies());

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial river failure settled", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.all_river.has_problem()));

    // Trigger full retry (`load_all`), let lists land while all-music span is still gated.
    page.update(cx, |p, cx| p.load_all(cx));
    wait_for(cx, "retry lists landed first", |cx| {
        page.read_with(cx, |p, _| !p.reading_lists.any_running())
    });
    // River hasn't answered yet -> river problem must still be present (retrying).
    assert!(page.read_with(cx, |p, _| p.all_river.has_problem()));

    let _ = rel_retry_river.send(());
    wait_for(cx, "retry river succeeded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert!(page.read_with(cx, |p, _| p.active_problem().is_none()));
    assert!(cx.debug_bounds("notice").is_none());
}

#[gpui::test]
fn all_music_span_failure_with_view_success_yields_same_state_in_either_order(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    for river_fails_first in [true, false] {
        let (rel_river, gate_river) = oneshot::channel();
        let (rel_span, gate_span) = oneshot::channel();
        let mut replies = vec![
            // Initial load at AllTime succeeds so we can open Year(2016) and test reload.
            reply("history.span:month", two_year_gap_span_json(1)),
        ];
        replies.extend(empty_list_replies());
        replies.push(reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ));
        replies.extend(empty_list_replies());
        // Reload at Year(2016): monthly all-music span fails while 2016's daily span succeeds.
        replies.push(GatedReply {
            method: "history.span:month",
            outcome: Err(RpcError::new(ErrorCode::Internal, "river failed")),
            gate: Some(gate_river),
        });
        replies.push(GatedReply {
            method: "history.span:day",
            outcome: Ok(span_json(35, 12, 2, serde_json::json!([]))),
            gate: Some(gate_span),
        });
        replies.extend(empty_list_replies());
        let (net, _) = gated_hub(replies, None);
        let link = cx.update(crate::link::unlinked);
        let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
        link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
        wait_for(cx, "initial settled", |cx| is_idle(&page, cx));
        page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
        wait_for(cx, "2016 settled", |cx| is_idle(&page, cx));

        page.update(cx, |p, cx| p.load_all(cx));
        if river_fails_first {
            let _ = rel_river.send(());
            wait_for(cx, "river failed first", |cx| {
                page.read_with(cx, |p, _| !p.all_river.is_reading())
            });
            let _ = rel_span.send(());
        } else {
            let _ = rel_span.send(());
            wait_for(cx, "view succeeded first", |cx| {
                page.read_with(cx, |p, _| !p.reading_any_view())
            });
            let _ = rel_river.send(());
        }
        wait_for(cx, "both reads settled", |cx| is_idle(&page, cx));
        page.read_with(cx, |p, _| {
            assert!(
                p.all_river.has_problem(),
                "river error must persist (first={river_fails_first})"
            );
            assert!(p.span_problem().is_none());
            assert_eq!(
                p.view.as_ref().unwrap().span_ready().unwrap().plays,
                35,
                "view data must persist (first={river_fails_first})"
            );
        });
    }
}

#[gpui::test]
fn reload_partial_arrival_is_never_cached_mixed_with_stale_lists(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_reload_artists, gate_reload_artists) = oneshot::channel();
    let replies = vec![
        // Initial All time load (rev 1, artists total = 40):
        reply("history.span:month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(6, 40, 1)),
        reply("history.albums", rich_albums_json(6, 10, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Reload after library change (rev 2): span arrives before artists!
        reply(
            "history.span:month",
            serde_json::json!({
                "plays": 36,
                "days": 13,
                "undated": 0,
                "todayDate": "2018-12-01",
                "series": [{"name": "2016", "cohortYear": 2016, "plays": 36}],
                "buckets": [
                    {
                        "period": "2016-03", "plays": 11, "days": 5,
                        "layers": [{"series": 0, "plays": 11}],
                    },
                    {
                        "period": "2018-03", "plays": 25, "days": 8,
                        "layers": [{"series": 0, "plays": 25}],
                    },
                ],
                "libraryRevision": 2,
            }),
        ),
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(6, 41, 2)),
            gate: Some(gate_reload_artists),
        },
        reply("history.albums", rich_albums_json(6, 10, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
        // Year 2016:
        reply(
            "history.span:day",
            span_json(10, 4, 2, serde_json::json!([])),
        ),
        reply("history.artists", rich_artists_json(2, 2, 2)),
        reply("history.albums", rich_albums_json(2, 2, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
        // Back to All time reuses rev 2 span and fetches fresh rev 2 lists (total 41):
        reply("history.artists", rich_artists_json(6, 41, 2)),
        reply("history.albums", rich_albums_json(6, 10, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));

    // Trigger reload (rev 2):
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "reloaded span landed while artists still gated", |cx| {
        page.read_with(cx, |p, _| {
            p.view
                .as_deref()
                .and_then(ViewSnapshot::span_ready)
                .is_some_and(|s| s.plays == 36)
                && p.reading_lists.slot(ListKind::Artists).is_some()
        })
    });
    assert!(
        page.read_with(cx, |p, _| p
            .find_cached(
                &HistoryWhat::All,
                HistoryWhen::AllTime,
                HistoryLens::MostPlayed
            )
            .is_none()),
        "partial reload snapshot must never be cached"
    );

    // Navigate away to Year 2016 while artists reload is still in flight, then Back.
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    let _ = rel_reload_artists.send(());
    wait_for(cx, "year 2016 loaded", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
    wait_for(cx, "All time reloaded cleanly on Back", |cx| {
        is_idle(&page, cx)
    });
    let total = page.read_with(cx, |p, _| {
        p.view.as_ref().unwrap().artists.ready().unwrap().total
    });
    assert_eq!(
        total, 41,
        "Back must show reloaded artists total 41, not 40"
    );
}

#[gpui::test]
fn collapsing_list_during_reload_still_refreshes_it(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_reload_artists, gate_reload_artists) = oneshot::channel();
    let replies = vec![
        // Initial load (total 40) + expand Artists to 60:
        reply("history.span:month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(6, 40, 1)),
        reply("history.albums", rich_albums_json(6, 10, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply("history.artists", rich_artists_json(60, 40, 1)),
        // Reload (rev 2, total 41):
        reply("history.span:month", two_year_gap_span_json(2)),
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(60, 41, 2)),
            gate: Some(gate_reload_artists),
        },
        reply("history.albums", rich_albums_json(6, 10, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
    wait_for(cx, "artists expanded", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .artists
            .ready()
            .unwrap()
            .total),
        40
    );

    // Library change starts reload; collapse Artists while the refresh is in flight.
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "artists refresh in flight", |cx| {
        page.read_with(cx, |p, _| p.reading_lists.is_refresh(ListKind::Artists))
    });

    page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
    assert!(
        page.read_with(cx, |p, _| !p.expanded.artists
            && p.reading_lists.is_refresh(ListKind::Artists)),
        "collapsing must not cancel an in-flight refresh"
    );

    let _ = rel_reload_artists.send(());
    wait_for(cx, "reload settled", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .artists
            .ready()
            .unwrap()
            .total),
        41,
        "collapsed list must still receive its refreshed total 41"
    );
}

#[gpui::test]
fn all_music_span_failure_while_hidden_retries_and_shows_notice_on_return(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (rel_first_river, gate_first_river) = oneshot::channel();
    let replies = vec![
        GatedReply {
            method: "history.span:month",
            outcome: Err(RpcError::new(ErrorCode::Internal, "span down")),
            gate: Some(gate_first_river),
        },
        reply("history.artists", rich_artists_json(3, 3, 1)),
        reply("history.albums", rich_albums_json(3, 3, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Auto-retry when returning to History also fails -> notice must show:
        err_reply("history.span:month", ErrorCode::Internal, "still down"),
        // Clicking Try again succeeds -> river draws and notice clears:
        reply("history.span:month", two_year_gap_span_json(1)),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "lists loaded while river gated", |cx| {
        page.read_with(cx, |p, _| {
            !p.reading_lists.any_running() && p.all_river.is_reading()
        })
    });

    // Switch away to Library before river answers, then let river fail while hidden.
    page.update(cx, |p, cx| p.seen(false, cx));
    let _ = rel_first_river.send(());
    wait_for(cx, "hidden river failure recorded", |cx| {
        page.read_with(cx, |p, _| !p.all_river.is_reading())
    });
    assert!(
        page.read_with(cx, |p, _| p.all_river.has_problem()),
        "failure while hidden must be recorded in its real slot"
    );

    // Return to History -> auto-retries river once; when that also fails, notice is shown.
    page.update(cx, |p, cx| p.seen(true, cx));
    assert!(
        page.read_with(cx, |p, _| p.all_river.is_reading()),
        "returning to History must auto-retry failed river once"
    );
    wait_for(cx, "auto-retry failed", |cx| is_idle(&page, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-river-notice").is_some());
    let retry = cx.debug_bounds("try-again").unwrap();

    cx.simulate_click(retry.center(), gpui::Modifiers::none());
    wait_for(cx, "manual retry succeeded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert!(page.read_with(cx, |p, _| p.all_span.is_some()
        && !p.all_river.has_problem()));
    assert!(cx.debug_bounds("history-river-notice").is_none());
}

#[gpui::test]
fn opening_history_while_dormant_load_in_flight_adopts_reads(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_river, gate_river) = oneshot::channel();
    let (rel_artists, gate_artists) = oneshot::channel();
    let (rel_albums, gate_albums) = oneshot::channel();
    let (rel_songs, gate_songs) = oneshot::channel();
    let replies = vec![
        GatedReply {
            method: "history.span:month",
            outcome: Ok(two_year_gap_span_json(1)),
            gate: Some(gate_river),
        },
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(3, 3, 1)),
            gate: Some(gate_artists),
        },
        GatedReply {
            method: "history.albums",
            outcome: Ok(rich_albums_json(3, 3, 1)),
            gate: Some(gate_albums),
        },
        GatedReply {
            method: "history.songs",
            outcome: Ok(serde_json::json!({
                "songs": [], "total": 0, "libraryRevision": 1
            })),
            gate: Some(gate_songs),
        },
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    cx.background_executor.advance_clock(WARM_DELAY);
    wait_for(cx, "dormant load started", |cx| {
        page.read_with(cx, |p, _| p.all_river.is_reading() && p.reading_any_view())
    });

    // Open History in Shell's real order (restore before seen) while all 4 reads
    // are in flight: must adopt them, never cancel and restart!
    page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
    page.update(cx, |p, cx| p.seen(true, cx));
    let _ = rel_river.send(());
    let _ = rel_artists.send(());
    let _ = rel_albums.send(());
    let _ = rel_songs.send(());
    wait_for(cx, "adopted reads settled", |cx| is_idle(&page, cx));

    let calls = asked.lock().unwrap();
    let count = |m: &str| calls.iter().filter(|(method, _)| method == m).count();
    assert_eq!(count("history.span"), 1);
    assert_eq!(count("history.artists"), 1);
    assert_eq!(count("history.albums"), 1);
    assert_eq!(count("history.songs"), 1);
}

#[gpui::test]
fn span_failure_during_reload_keeps_loaded_lists_on_screen(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let replies = vec![
        reply("history.span:month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(3, 3, 1)),
        reply("history.albums", rich_albums_json(3, 3, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Open Year(2016):
        reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ),
        reply("history.artists", rich_artists_json(3, 3, 1)),
        reply("history.albums", rich_albums_json(3, 3, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Background reload at Year(2016): all-music span & lists succeed, daily span fails!
        reply("history.span:month", two_year_gap_span_json(2)),
        err_reply("history.span:day", ErrorCode::Internal, "span busy"),
        reply("history.artists", rich_artists_json(4, 4, 2)),
        reply("history.albums", rich_albums_json(3, 3, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));

    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "reload with span failure settled", |cx| {
        is_idle(&page, cx) && page.read_with(cx, |p, _| p.span_problem().is_some())
    });

    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-span-notice").is_some());
    assert!(cx.debug_bounds("history-river-notice").is_none());
    assert!(cx.debug_bounds("header-facts").is_none());
    // Loaded lists stay on screen (Artists/Albums rendered, not replaced by full-page notice):
    assert!(cx.debug_bounds("history-placeholder-artists").is_none());
    page.read_with(cx, |p, _| {
        let v = p.view.as_ref().unwrap();
        assert!(v.span.is_failed());
        assert_eq!(v.artists.ready().unwrap().total, 4);
        assert_eq!(v.albums.ready().unwrap().total, 3);
    });
}

#[gpui::test]
fn all_music_and_view_spans_both_failing_with_data_shows_single_notice(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let replies = vec![
        reply("history.span:month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(3, 3, 1)),
        reply("history.albums", rich_albums_json(3, 3, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Open Year(2016) so river (month span) and year (day span) are distinct reads:
        reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ),
        reply("history.artists", rich_artists_json(3, 3, 1)),
        reply("history.albums", rich_albums_json(3, 3, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Reload at Year(2016): monthly river and daily year spans fail while lists succeed.
        err_reply("history.span:month", ErrorCode::Internal, "river busy"),
        err_reply("history.span:day", ErrorCode::Internal, "span busy"),
        reply("history.artists", rich_artists_json(3, 3, 2)),
        reply("history.albums", rich_albums_json(3, 3, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
        // Single notice retry recovers both spans without reloading lists:
        reply("history.span:month", two_year_gap_span_json(2)),
        reply(
            "history.span:day",
            span_json(12, 5, 2, serde_json::json!([])),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "2016 settled", |cx| is_idle(&page, cx));

    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "both river and span failed", |cx| {
        is_idle(&page, cx)
            && page.read_with(cx, |p, _| {
                p.all_river.has_problem() && p.span_problem().is_some()
            })
    });

    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-river-notice").is_some());
    assert!(
        cx.debug_bounds("history-span-notice").is_none(),
        "must show one notice when both river and span fail with data on screen"
    );

    let before_retry = asked.lock().unwrap().len();
    let retry = cx.debug_bounds("try-again").unwrap();
    cx.simulate_click(retry.center(), gpui::Modifiers::none());
    wait_for(cx, "retry recovered river and span", |cx| {
        is_idle(&page, cx)
    });
    assert!(page.read_with(cx, |p, _| p.active_problem().is_none()));
    let after: Vec<(String, Value)> = asked.lock().unwrap()[before_retry..].to_vec();
    assert_eq!(after.len(), 2);
    assert!(
        after
            .iter()
            .any(|(m, p)| m == "history.span" && p["by"] == "month")
    );
    assert!(
        after
            .iter()
            .any(|(m, p)| m == "history.span" && p["by"] == "day")
    );
}

#[gpui::test]
fn dormant_library_change_reloads_when_opened_and_pre_warm_event_keeps_warm(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let mut replies = vec![
        // Warm after pre-warm library event still runs at rev 2:
        reply(
            "history.span:month",
            serde_json::json!({
                "plays": 40,
                "days": 14,
                "undated": 0,
                "todayDate": "2018-12-01",
                "series": [{"name": "2016", "cohortYear": 2016, "plays": 40}],
                "buckets": [{
                    "period": "2016-03", "plays": 40, "days": 14,
                    "layers": [{"series": 0, "plays": 40}],
                }],
                "libraryRevision": 2,
            }),
        ),
    ];
    replies.extend(empty_list_replies());
    // Post-warm library event (rev 3) triggers reload when opened:
    replies.push(reply(
        "history.span:month",
        serde_json::json!({
            "plays": 45,
            "days": 15,
            "undated": 0,
            "todayDate": "2018-12-01",
            "series": [{"name": "2016", "cohortYear": 2016, "plays": 45}],
            "buckets": [{
                "period": "2016-03", "plays": 45, "days": 15,
                "layers": [{"series": 0, "plays": 45}],
            }],
            "libraryRevision": 3,
        }),
    ));
    replies.extend(empty_list_replies());

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));

    // Library event during first 2 s must NOT cancel the warm timer:
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    cx.background_executor.advance_clock(WARM_DELAY);
    wait_for(cx, "warm still fired after early library event", |cx| {
        is_idle(&page, cx) && page.read_with(cx, |p, _| p.all_span.is_some())
    });
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        40
    );

    // Library event after warm finished marks page stale while hidden:
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 3,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    page.update(cx, |p, cx| p.seen(true, cx));
    assert!(
        !is_idle(&page, cx),
        "opening History after dormant library change must start a reload"
    );
    wait_for(cx, "reloaded rev 3", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        45
    );
}

#[gpui::test]
fn dormant_warm_never_runs_while_visible(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let mut replies = vec![err_reply("history.span:month", ErrorCode::Internal, "down")];
    replies.extend(empty_list_replies());

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));

    // Show page BEFORE WARM_DELAY: initial load runs (all-music span fails -> river is None).
    page.update(cx, |p, cx| p.seen(true, cx));
    wait_for(cx, "initial load settled", |cx| is_idle(&page, cx));
    let calls_after_open = asked.lock().unwrap().len();
    assert_eq!(calls_after_open, 5);
    assert!(page.read_with(cx, |p, _| p.all_span.is_none()));

    // Advance past WARM_DELAY while visible: dormant timer must NOT fire!
    cx.background_executor
        .advance_clock(WARM_DELAY + Duration::from_secs(1));
    cx.run_until_parked();
    assert!(is_idle(&page, cx));
    assert_eq!(asked.lock().unwrap().len(), calls_after_open);
}

#[gpui::test]
fn list_success_does_not_clear_span_failure_and_span_retry_skips_healthy_lists(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (rel_artists, gate_artists) = oneshot::channel();
    let replies = vec![
        reply("history.span:month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(3, 3, 1)),
        reply("history.albums", rich_albums_json(3, 3, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Year(2016): daily span fails while artists is gated.
        err_reply("history.span:day", ErrorCode::Internal, "span failed"),
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(3, 3, 1)),
            gate: Some(gate_artists),
        },
        reply("history.albums", rich_albums_json(3, 3, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Retry of span alone:
        reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time settled", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "span failed while artists gated", |cx| {
        page.read_with(cx, |p, _| {
            p.span_problem().is_some() && p.reading_lists.slot(ListKind::Artists).is_some()
        })
    });

    // Artists succeeds AFTER span failed -> span error must remain!
    let _ = rel_artists.send(());
    wait_for(cx, "artists succeeded", |cx| is_idle(&page, cx));
    assert!(
        page.read_with(cx, |p, _| p.span_problem().is_some()),
        "a list succeeding must not clear the span error"
    );

    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(1200.)));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-span-notice").is_some());

    // Clicking Try again on span notice must call ONLY history.span, not any healthy list!
    let before_retry = asked.lock().unwrap().len();
    let retry = cx.debug_bounds("try-again").unwrap();
    cx.simulate_click(retry.center(), gpui::Modifiers::none());
    wait_for(cx, "span retry settled", |cx| is_idle(&page, cx));
    let retry_calls: Vec<String> = asked.lock().unwrap()[before_retry..]
        .iter()
        .map(|(m, _)| m.clone())
        .collect();
    assert_eq!(retry_calls, vec!["history.span".to_owned()]);
    assert!(page.read_with(cx, |p, _| p.span_problem().is_none()));
}

#[gpui::test]
fn lens_change_reloads_lists_without_all_music_span_and_never_draws_another_lens(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let replies = vec![
        // Initial load: all-music span fails, Most played lists succeed.
        err_reply("history.span:month", ErrorCode::Internal, "span down"),
        reply("history.artists", rich_artists_json(3, 40, 1)),
        reply("history.albums", rich_albums_json(3, 10, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Switching to Most days must reload lists even with all-music span failed:
        reply("history.artists", rich_artists_json(3, 42, 1)),
        reply("history.albums", rich_albums_json(3, 11, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| HistoryPage::new_dormant(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    // Shell's real open order: restore before seen(true).
    page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
    page.update(cx, |p, cx| p.seen(true, cx));
    wait_for(cx, "initial lists loaded under a failed span", |cx| {
        is_idle(&page, cx)
    });
    assert!(page.read_with(cx, |p, _| p.all_span.is_none() && p.all_river.has_problem()));

    // Verify render_body never renders lists for a view whose lens is not the page's.
    page.update(cx, |p, _| p.lens = HistoryLens::MostDays);
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-placeholder-artists").is_some());
    assert!(cx.debug_bounds("history-placeholder-albums").is_some());
    assert!(cx.debug_bounds("history-placeholder-songs").is_some());

    // Back to Most played, then choose Most days: must reload lists.
    page.update(cx, |p, _| p.lens = HistoryLens::MostPlayed);
    let before = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.set_lens(HistoryLens::MostDays, cx));
    wait_for(cx, "Most days loaded under a failed span", |cx| {
        is_idle(&page, cx)
    });

    let calls = asked.lock().unwrap();
    assert_eq!(
        calls[before..]
            .iter()
            .filter(|(m, p)| m == "history.artists" && p["order"] == "days")
            .count(),
        1,
        "Most days is read even when the all-music span failed"
    );
    page.read_with(cx, |p, _| {
        let v = p.view.as_ref().unwrap();
        assert_eq!(v.lens, HistoryLens::MostDays);
        assert_eq!(v.artists.ready().unwrap().total, 42);
        assert_eq!(v.albums.ready().unwrap().total, 11);
    });
}

#[gpui::test]
fn returning_after_all_music_span_failure_while_view_loading_finishes_span_and_lists(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (rel_artists, gate_artists) = oneshot::channel();
    let (rel_albums, gate_albums) = oneshot::channel();
    let (rel_songs, gate_songs) = oneshot::channel();
    let replies = vec![
        err_reply("history.span:month", ErrorCode::Internal, "span down"),
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(3, 40, 1)),
            gate: Some(gate_artists),
        },
        GatedReply {
            method: "history.albums",
            outcome: Ok(rich_albums_json(3, 10, 1)),
            gate: Some(gate_albums),
        },
        GatedReply {
            method: "history.songs",
            outcome: Ok(serde_json::json!({
                "songs": [], "total": 0, "libraryRevision": 1
            })),
            gate: Some(gate_songs),
        },
        // Auto-retry of failed all-music span when returning to History:
        reply("history.span:month", two_year_gap_span_json(1)),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "river failed while lists are in flight", |cx| {
        page.read_with(cx, |p, _| {
            p.all_river.has_problem() && !p.all_river.is_reading() && p.reading_lists.any_running()
        })
    });

    // Switch away to another tab, then return in Shell's real order (restore then seen).
    page.update(cx, |p, cx| p.seen(false, cx));
    page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
    page.update(cx, |p, cx| p.seen(true, cx));

    let _ = rel_artists.send(());
    let _ = rel_albums.send(());
    let _ = rel_songs.send(());
    wait_for(cx, "lists and retried span settled", |cx| {
        is_idle(&page, cx)
    });

    page.read_with(cx, |p, _| {
        let v = p.view.as_ref().unwrap();
        assert_eq!(v.span_ready().unwrap().plays, 35);
        assert_eq!(v.artists.ready().unwrap().total, 40);
        assert_eq!(v.albums.ready().unwrap().total, 10);
        assert!(p.all_span.is_some() && !p.all_river.has_problem());
    });
    let calls = asked.lock().unwrap();
    let count = |m: &str| calls.iter().filter(|(method, _)| method == m).count();
    assert_eq!(count("history.span"), 2);
    assert_eq!(count("history.artists"), 1);
    assert_eq!(count("history.albums"), 1);
    assert_eq!(count("history.songs"), 1);
}

#[gpui::test]
fn cache_hit_restore_then_partial_reload_is_never_cached(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_reload_artists, gate_reload_artists) = oneshot::channel();
    let replies = vec![
        // Initial All time (rev 1, total 40):
        reply("history.span:month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(6, 40, 1)),
        reply("history.albums", rich_albums_json(6, 10, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Year 2016:
        reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ),
        reply("history.artists", rich_artists_json(2, 2, 1)),
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Reload after Back cache-hit (rev 2): span arrives while artists is still gated!
        reply(
            "history.span:month",
            serde_json::json!({
                "plays": 36,
                "days": 13,
                "undated": 0,
                "todayDate": "2018-12-01",
                "series": [{"name": "2016", "cohortYear": 2016, "plays": 36}],
                "buckets": [
                    {
                        "period": "2016-03", "plays": 11, "days": 5,
                        "layers": [{"series": 0, "plays": 11}],
                    },
                    {
                        "period": "2018-03", "plays": 25, "days": 8,
                        "layers": [{"series": 0, "plays": 25}],
                    },
                ],
                "libraryRevision": 2,
            }),
        ),
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(6, 41, 2)),
            gate: Some(gate_reload_artists),
        },
        reply("history.albums", rich_albums_json(6, 10, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
        // Year 2016 after navigating away during partial reload:
        reply(
            "history.span:day",
            span_json(10, 4, 2, serde_json::json!([])),
        ),
        reply("history.artists", rich_artists_json(2, 2, 2)),
        reply("history.albums", rich_albums_json(2, 2, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
        // Back to All time reuses rev 2 all-music span and reloads rev 2 lists (total 41):
        reply("history.artists", rich_artists_json(6, 41, 2)),
        reply("history.albums", rich_albums_json(6, 10, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial All time cached", |cx| is_idle(&page, cx));

    // Visit 2016, then restore All time via cache hit:
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
    assert!(is_idle(&page, cx), "All time restore must hit cache");

    // Trigger reload (rev 2) from the cache-hit view:
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "reloaded span landed while artists still gated", |cx| {
        page.read_with(cx, |p, _| {
            p.view
                .as_deref()
                .and_then(ViewSnapshot::span_ready)
                .is_some_and(|s| s.plays == 36)
                && p.reading_lists.slot(ListKind::Artists).is_some()
        })
    });
    assert!(
        page.read_with(cx, |p, _| p
            .find_cached(
                &HistoryWhat::All,
                HistoryWhen::AllTime,
                HistoryLens::MostPlayed
            )
            .is_none()),
        "partial reload over a cache-hit view must never be cached"
    );

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    let _ = rel_reload_artists.send(());
    wait_for(cx, "2016 reloaded", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.restore(&HistoryVisit::default(), cx));
    wait_for(cx, "All time reloaded cleanly on Back", |cx| {
        is_idle(&page, cx)
    });
    let total = page.read_with(cx, |p, _| {
        p.view.as_ref().unwrap().artists.ready().unwrap().total
    });
    assert_eq!(total, 41);
}

#[gpui::test]
fn failed_expanded_list_is_read_again_whole_on_return(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_span, gate_span) = oneshot::channel();
    let replies = vec![
        GatedReply {
            method: "history.span:month",
            outcome: Ok(two_year_gap_span_json(1)),
            gate: Some(gate_span),
        },
        err_reply("history.artists", ErrorCode::Internal, "artists down"),
        reply("history.artists", rich_artists_json(60, 80, 1)),
        reply("history.albums", rich_albums_json(6, 10, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    // Start with Artists expanded before the load begins.
    page.update(cx, |p, _| p.expanded.artists = true);
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "artists failed while span still in flight", |cx| {
        page.read_with(cx, |p, _| {
            p.all_river.is_reading()
                && p.reading_lists.slot(ListKind::Artists).is_none()
                && p.view.as_ref().is_some_and(|v| v.artists.is_failed())
        })
    });

    let visit = page.read_with(cx, |p, cx| p.visit(cx));
    assert!(visit.expanded.artists);

    // Switch away and return while the span is still in flight: Artists is read
    // again, once, as the expanded list it is.
    page.update(cx, |p, cx| p.seen(false, cx));
    page.update(cx, |p, cx| p.restore(&visit, cx));
    page.update(cx, |p, cx| p.seen(true, cx));

    let _ = rel_span.send(());
    wait_for(cx, "span settled", |cx| is_idle(&page, cx));

    let limits: Vec<Value> = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "history.artists")
        .map(|(_, params)| params["limit"].clone())
        .collect();
    assert_eq!(limits, [EXPANDED_LIMIT, EXPANDED_LIMIT]);
    page.read_with(cx, |p, _| {
        assert!(p.expanded.artists, "list must stay expanded");
        assert!(p.view.as_ref().unwrap().artists.is_ready());
    });
}

#[gpui::test]
fn lens_change_while_reads_in_flight_reads_new_lens(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_old_artists, gate_old_artists) = oneshot::channel();
    let replies = vec![
        reply("history.span:month", two_year_gap_span_json(1)),
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(3, 40, 1)),
            gate: Some(gate_old_artists),
        },
        reply("history.albums", rich_albums_json(3, 10, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Most days reload issued while Most played artists read is still in flight:
        reply("history.artists", rich_artists_json(3, 42, 1)),
        reply("history.albums", rich_albums_json(3, 11, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "Most played artists parked on server", |cx| {
        page.read_with(cx, |p, _| p.reading_lists.slot(ListKind::Artists).is_some())
            && asked
                .lock()
                .unwrap()
                .iter()
                .any(|(m, p)| m == "history.artists" && p["order"] == "plays")
    });

    page.update(cx, |p, cx| p.set_lens(HistoryLens::MostDays, cx));
    let _ = rel_old_artists.send(());
    wait_for(cx, "Most days loaded", |cx| is_idle(&page, cx));

    let days_calls = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| m == "history.artists" && p["order"] == "days")
        .count();
    assert_eq!(days_calls, 1, "changing lens mid-load must read Most days");
    page.read_with(cx, |p, _| {
        let v = p.view.as_ref().unwrap();
        assert_eq!(v.lens, HistoryLens::MostDays);
        assert_eq!(v.artists.ready().unwrap().total, 42);
    });
}

#[gpui::test]
fn empty_library_loads_lists_after_first_plays_arrive(cx: &mut gpui::TestAppContext) {
    use ritornel_contract::ErrorReason;

    cx.executor().allow_parking();
    let no_lib = |method: &'static str| GatedReply {
        method,
        outcome: Err(
            RpcError::new(ErrorCode::Unavailable, "no library").with_reason(ErrorReason::NoLibrary)
        ),
        gate: None,
    };
    let replies = vec![
        no_lib("history.span:month"),
        no_lib("history.artists"),
        no_lib("history.albums"),
        no_lib("history.songs"),
        // First plays arrive on rev 1:
        reply(
            "history.span:month",
            serde_json::json!({
                "plays": 12,
                "days": 4,
                "undated": 0,
                "todayDate": "2018-12-01",
                "series": [{"name": "2018", "cohortYear": 2018, "plays": 12}],
                "buckets": [{
                    "period": "2018-03", "plays": 12, "days": 4,
                    "layers": [{"series": 0, "plays": 12}],
                }],
                "libraryRevision": 1,
            }),
        ),
        reply("history.artists", rich_artists_json(3, 8, 1)),
        reply("history.albums", rich_albums_json(3, 5, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "unheld state recorded", |cx| {
        is_idle(&page, cx) && page.read_with(cx, |p, _| p.unheld)
    });
    // One refusal cancels the other reads, which still reach the hub, and must
    // not take what it answers next.
    wait_for(cx, "every first read at the hub", |_| {
        let asked = asked.lock().unwrap();
        let methods = ["span", "artists", "albums", "songs"].map(|m| format!("history.{m}"));
        methods.iter().all(|m| asked.iter().any(|(a, _)| a == m))
    });

    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 1,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "lists loaded after first plays", |cx| {
        is_idle(&page, cx)
    });

    page.read_with(cx, |p, _| {
        assert!(!p.unheld);
        let v = p.view.as_ref().unwrap();
        assert_eq!(v.span_ready().unwrap().plays, 12);
        assert_eq!(v.artists.ready().unwrap().total, 8);
        assert_eq!(v.albums.ready().unwrap().total, 5);
    });
}

#[gpui::test]
fn adoption_upgrades_collapsed_refresh_and_expands_ready_list(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_span, gate_span) = oneshot::channel();
    let (rel_artists_collapsed, gate_artists_collapsed) = oneshot::channel();
    let replies = vec![
        // Dormant warm (collapsed): span & artists gated, albums & songs finish immediately.
        GatedReply {
            method: "history.span:month",
            outcome: Ok(two_year_gap_span_json(1)),
            gate: Some(gate_span),
        },
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(6, 40, 1)),
            gate: Some(gate_artists_collapsed),
        },
        reply("history.albums", rich_albums_json(6, 20, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Adoption upgrades in-flight collapsed Artists refresh to 60 and expands ready Albums:
        reply("history.artists", rich_artists_json(40, 40, 1)),
        reply("history.albums", rich_albums_json(20, 20, 1)),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| HistoryPage::new_dormant(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    cx.background_executor.advance_clock(WARM_DELAY);
    wait_for(
        cx,
        "albums ready while span and artists still gated",
        |cx| {
            page.read_with(cx, |p, _| {
                p.all_river.is_reading()
                    && p.reading_lists.is_refresh(ListKind::Artists)
                    && p.reading_lists.slot(ListKind::Albums).is_none()
                    && p.view.as_ref().is_some_and(|v| v.albums.is_ready())
            })
        },
    );

    let expanded_visit = HistoryVisit {
        expanded: ExpandedLists {
            artists: true,
            albums: true,
            songs: false,
            ..ExpandedLists::default()
        },
        ..HistoryVisit::default()
    };
    page.update(cx, |p, cx| p.restore(&expanded_visit, cx));
    page.update(cx, |p, cx| p.seen(true, cx));
    let _ = rel_artists_collapsed.send(());
    let _ = rel_span.send(());
    wait_for(cx, "adopted and expanded lists settled", |cx| {
        is_idle(&page, cx)
    });

    page.read_with(cx, |p, _| {
        let v = p.view.as_ref().unwrap();
        assert_eq!(v.artists.ready().unwrap().loaded_limit, EXPANDED_LIMIT);
        assert_eq!(v.albums.ready().unwrap().loaded_limit, EXPANDED_LIMIT);
    });
    let calls = asked.lock().unwrap();
    assert_eq!(
        calls.iter().filter(|(m, _)| m == "history.span").count(),
        1,
        "span must be adopted without restarting"
    );
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "history.artists" && p["limit"] == EXPANDED_LIMIT)
    );
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "history.albums" && p["limit"] == EXPANDED_LIMIT)
    );
}

#[gpui::test]
fn incomplete_view_is_not_cached_and_placeholder_reads_total_from_cache(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (rel_days_artists, gate_days_artists) = oneshot::channel();
    let replies = vec![
        // Initial Most played (8 artists) -> complete and cached:
        reply("history.span:month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(6, 8, 1)),
        reply("history.albums", rich_albums_json(6, 10, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Most days (reuses AllTime's span): albums fails while other lists succeed:
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(6, 8, 1)),
            gate: Some(gate_days_artists),
        },
        err_reply("history.albums", ErrorCode::Internal, "albums down"),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "Most played cached", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.set_lens(HistoryLens::MostDays, cx));
    wait_for(cx, "Most days artists loading", |cx| {
        page.read_with(cx, |p, _| p.reading_lists.slot(ListKind::Artists).is_some())
    });
    // While MostDays is loading, placeholder total comes from the cached MostPlayed snapshot:
    assert_eq!(
        page.read_with(cx, |p, _| {
            views::music_placeholder_rows(true, p.known_list_total(ListKind::Artists))
        }),
        8
    );

    let _ = rel_days_artists.send(());
    wait_for(cx, "Most days settled with failed songs", |cx| {
        is_idle(&page, cx)
    });
    assert!(
        page.read_with(cx, |p, _| p
            .find_cached(
                &HistoryWhat::All,
                HistoryWhen::AllTime,
                HistoryLens::MostDays
            )
            .is_none()),
        "incomplete view with failed list must never be cached"
    );
}

fn test_jpeg(rgb: [u8; 3]) -> Vec<u8> {
    let mut body = Vec::new();
    let img = image::RgbImage::from_pixel(32, 32, image::Rgb(rgb));
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut body, 90)
        .encode_image(&img)
        .unwrap();
    body
}

enum ArtReply {
    Ok(Vec<u8>),
    NotFound,
    Error,
}

/// Loopback HTTP art server responding per image id and recording requested ids.
fn art_server(
    routes: std::collections::HashMap<Id, ArtReply>,
) -> (std::net::SocketAddr, Arc<Mutex<Vec<String>>>) {
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen);
    let routes: Arc<HashMap<String, ArtReply>> = Arc::new(
        routes
            .into_iter()
            .map(|(id, reply)| (ritornel_contract::ImageId::from(id).to_string(), reply))
            .collect(),
    );
    let prefix = format!("{}/", ritornel_contract::route::IMAGES);
    let addr = crate::net::rt().block_on(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen_req = Arc::clone(&seen_bg);
                let routes = Arc::clone(&routes);
                let prefix = prefix.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let id = path
                        .split('?')
                        .next()
                        .unwrap_or(path)
                        .trim_start_matches(prefix.as_str())
                        .split('/')
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    seen_req.lock().unwrap().push(id.clone());
                    match routes.get(&id) {
                        Some(ArtReply::Ok(bytes)) => {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\
                                 Connection: close\r\n\r\n",
                                bytes.len()
                            );
                            let _ = stream.write_all(head.as_bytes()).await;
                            let _ = stream.write_all(bytes).await;
                        }
                        Some(ArtReply::Error) => {
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 500 Internal Server Error\r\n\
                                      Content-Length: 0\r\nConnection: close\r\n\r\n",
                                )
                                .await;
                        }
                        Some(ArtReply::NotFound) | None => {
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\
                                      Connection: close\r\n\r\n",
                                )
                                .await;
                        }
                    }
                });
            }
        });
        addr
    });
    (addr, seen)
}

fn custom_artist(
    idx: usize,
    artist_id: Option<ritornel_contract::ArtistId>,
    image_id: Option<Id>,
    portrait: Option<bool>,
    dominant_color: Option<ritornel_contract::DominantColor>,
) -> HeardArtist {
    HeardArtist {
        key: format!("artist-{idx}"),
        name: format!("Artist {idx}"),
        artist_id,
        subject: Some(HistorySubject::Artist {
            artist_id,
            key: artist_id.is_none().then(|| format!("artist-{idx}")),
        }),
        image_id: image_id.map(Into::into),
        portrait,
        dominant_color,
        heard: Heard {
            plays: (100 - idx) as u64,
            days: Some(10),
            ..Default::default()
        },
    }
}

fn custom_album(
    idx: usize,
    release_group_id: Option<ritornel_contract::ReleaseGroupId>,
    image_id: Option<Id>,
    dominant_color: Option<ritornel_contract::DominantColor>,
) -> HeardAlbum {
    HeardAlbum {
        artist_key: format!("artist-{idx}"),
        key: format!("album-{idx}"),
        name: format!("Album {idx}"),
        artist_name: format!("Artist {idx}"),
        release_group_id,
        subject: Some(HistorySubject::Album {
            album: release_group_id.map(|id| ritornel_contract::AlbumRef::ReleaseGroup { id }),
            artist_key: release_group_id.is_none().then(|| format!("artist-{idx}")),
            key: release_group_id.is_none().then(|| format!("album-{idx}")),
        }),
        artist_subject: None,
        image_id: image_id.map(Into::into),
        dominant_color,
        heard: Heard {
            plays: (80 - idx) as u64,
            days: Some(8),
            ..Default::default()
        },
    }
}

fn artists_payload(artists: Vec<HeardArtist>, rev: u64) -> Value {
    let total = artists.len() as u64;
    serde_json::to_value(HeardArtists {
        artists,
        total,
        library_revision: rev,
    })
    .unwrap()
}

fn albums_payload(albums: Vec<HeardAlbum>, rev: u64) -> Value {
    let total = albums.len() as u64;
    serde_json::to_value(HeardAlbums {
        albums,
        total,
        library_revision: rev,
    })
    .unwrap()
}

#[gpui::test]
fn picture_says_nothing_about_library_and_does_not_change_row_size(cx: &mut gpui::TestAppContext) {
    use std::collections::HashMap;

    cx.executor().allow_parking();
    let img_artist = Id::from_bytes([0x61; 16]);
    let img_album = Id::from_bytes([0x62; 16]);
    let lib_artist = Id::from_bytes([0x63; 16]);
    let lib_album = Id::from_bytes([0x64; 16]);
    let color = ritornel_contract::DominantColor {
        hue: 24,
        saturation: 72,
    };
    let (art_addr, _) = art_server(HashMap::from([
        (img_artist, ArtReply::Ok(test_jpeg([200, 80, 40]))),
        (img_album, ArtReply::Ok(test_jpeg([40, 120, 200]))),
    ]));
    let artists = vec![
        custom_artist(0, None, Some(img_artist), Some(true), Some(color)),
        custom_artist(1, Some(lib_artist.into()), None, None, None),
    ];
    let albums = vec![
        custom_album(0, None, Some(img_album), Some(color)),
        custom_album(1, Some(lib_album.into()), None, None),
    ];
    let replies = vec![
        reply("history.span:month", two_year_gap_span_json(1)),
        reply("history.artists", artists_payload(artists, 1)),
        reply("history.albums", albums_payload(albums, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];
    let (net, _) = gated_hub(replies, None);
    let net = net.with_art(art_addr, vec![THUMB_PX]);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "lists settled", |cx| is_idle(&page, cx));
    cx.refresh().unwrap();
    wait_for(cx, "both row pictures decoded", |cx| {
        page.read_with(cx, |p, _| {
            p.thumbs.contains(img_artist, THUMB_PX) && p.thumbs.contains(img_album, THUMB_PX)
        })
    });
    cx.refresh().unwrap();

    let artist_pic_bounds = cx.debug_bounds("hist-artist-0").unwrap();
    let artist_none_bounds = cx.debug_bounds("hist-artist-1").unwrap();
    let album_pic_bounds = cx.debug_bounds("hist-album-0").unwrap();
    let album_none_bounds = cx.debug_bounds("hist-album-1").unwrap();
    assert_eq!(artist_pic_bounds.size, artist_none_bounds.size);
    assert_eq!(album_pic_bounds.size, album_none_bounds.size);

    // Clicking a history-only artist carrying picture/portrait/colour narrows to its
    // key-based HistorySubject (never a library id) and keeps chip height unchanged.
    cx.simulate_click(artist_pic_bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert_eq!(
            p.what.subject(),
            Some(&HistorySubject::Artist {
                artist_id: None,
                key: Some("artist-0".into()),
            })
        );
    });
    cx.refresh().unwrap();
    let chip_with_pic = cx.debug_bounds("history-music-chip").unwrap();

    // Back to All music, then click the library-bound artist without a picture:
    page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
    cx.refresh().unwrap();
    let artist_none_bounds = cx.debug_bounds("hist-artist-1").unwrap();
    cx.simulate_click(artist_none_bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert_eq!(
            p.what.subject(),
            Some(&HistorySubject::artist_id(lib_artist.into()))
        );
    });
    cx.refresh().unwrap();
    let chip_without_pic = cx.debug_bounds("history-music-chip").unwrap();
    assert_eq!(chip_with_pic.size.height, chip_without_pic.size.height);
}

#[gpui::test]
fn pictures_cached_by_image_id_never_by_subject_on_metadata_reload(cx: &mut gpui::TestAppContext) {
    use std::collections::HashMap;

    cx.executor().allow_parking();
    let img_a = Id::from_bytes([0x71; 16]);
    let img_b = Id::from_bytes([0x72; 16]);
    let (art_addr, art_seen) = art_server(HashMap::from([
        (img_a, ArtReply::Ok(test_jpeg([200, 40, 40]))),
        (img_b, ArtReply::Ok(test_jpeg([40, 120, 220]))),
    ]));
    let replies = vec![
        // Initial load (rev 1): subject artist-0 carries img_a.
        reply("history.span:month", two_year_gap_span_json(1)),
        reply(
            "history.artists",
            artists_payload(vec![custom_artist(0, None, Some(img_a), None, None)], 1),
        ),
        reply("history.albums", albums_payload(Vec::new(), 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Metadata reload (rev 2): same subject artist-0 now carries img_b.
        reply("history.span:month", two_year_gap_span_json(2)),
        reply(
            "history.artists",
            artists_payload(vec![custom_artist(0, None, Some(img_b), None, None)], 2),
        ),
        reply("history.albums", albums_payload(Vec::new(), 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
    ];
    let (net, _) = gated_hub(replies, None);
    let net = net.with_art(art_addr, vec![THUMB_PX]);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "rev 1 settled", |cx| is_idle(&page, cx));
    cx.refresh().unwrap();
    wait_for(cx, "img_a decoded", |cx| {
        page.read_with(cx, |p, _| p.thumbs.contains(img_a, THUMB_PX))
    });
    cx.refresh().unwrap();
    let bounds_a = cx.debug_bounds("hist-artist-0").unwrap();
    page.read_with(cx, |p, _| {
        assert!(p.thumbs.is_protected(img_a));
        assert!(!p.thumbs.is_protected(img_b));
    });

    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 2,
            changed: vec![LibraryChange::Metadata],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "rev 2 settled", |cx| {
        is_idle(&page, cx) && read_at(&page, cx) == 2
    });
    cx.refresh().unwrap();
    wait_for(cx, "img_b decoded", |cx| {
        page.read_with(cx, |p, _| p.thumbs.contains(img_b, THUMB_PX))
    });
    cx.refresh().unwrap();

    assert_eq!(cx.debug_bounds("hist-artist-0").unwrap(), bounds_a);
    page.read_with(cx, |p, _| {
        assert!(p.thumbs.is_protected(img_b), "new image id must be active");
        assert!(
            !p.thumbs.is_protected(img_a),
            "old image id must not stick to the subject"
        );
    });
    let seen = art_seen.lock().unwrap();
    let img_a_wire = ritornel_contract::ImageId::from(img_a).to_string();
    let img_b_wire = ritornel_contract::ImageId::from(img_b).to_string();
    assert!(seen.iter().any(|id| id == &img_a_wire));
    assert!(seen.iter().any(|id| id == &img_b_wire));
}

#[gpui::test]
fn failed_image_load_falls_back_to_no_picture_without_error_or_retry_storm(
    cx: &mut gpui::TestAppContext,
) {
    use std::collections::HashMap;

    cx.executor().allow_parking();
    let img_404 = Id::from_bytes([0x81; 16]);
    let img_500 = Id::from_bytes([0x82; 16]);
    let (art_addr, art_seen) = art_server(HashMap::from([
        (img_404, ArtReply::NotFound),
        (img_500, ArtReply::Error),
    ]));
    let artists = vec![
        custom_artist(0, None, None, None, None),
        custom_artist(1, None, Some(img_404), None, None),
        custom_artist(2, None, Some(img_500), None, None),
    ];
    let replies = vec![
        reply("history.span:month", two_year_gap_span_json(1)),
        reply("history.artists", artists_payload(artists, 1)),
        reply("history.albums", albums_payload(Vec::new(), 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];
    let (net, _) = gated_hub(replies, None);
    let net = net.with_art(art_addr, vec![THUMB_PX]);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "lists settled", |cx| is_idle(&page, cx));
    cx.refresh().unwrap();
    let img_404_wire = ritornel_contract::ImageId::from(img_404).to_string();
    let img_500_wire = ritornel_contract::ImageId::from(img_500).to_string();
    wait_for(cx, "both failed image fetches settled", |cx| {
        let seen = art_seen.lock().unwrap();
        let got_both =
            seen.iter().any(|id| id == &img_404_wire) && seen.iter().any(|id| id == &img_500_wire);
        got_both && page.read_with(cx, |p, _| !p.thumbs.has_in_flight())
    });
    // Re-render repeatedly; neither 404 nor 500 may retry in a storm or show an error.
    for _ in 0..5 {
        cx.refresh().unwrap();
        cx.run_until_parked();
    }

    let b_none = cx.debug_bounds("hist-artist-0").unwrap();
    let b_404 = cx.debug_bounds("hist-artist-1").unwrap();
    let b_500 = cx.debug_bounds("hist-artist-2").unwrap();
    assert_eq!(b_404.size, b_none.size);
    assert_eq!(b_500.size, b_none.size);
    page.read_with(cx, |p, _| {
        assert!(!p.thumbs.contains(img_404, THUMB_PX));
        assert!(!p.thumbs.contains(img_500, THUMB_PX));
        assert!(p.active_problem().is_none());
        assert!(!p.has_river_problem());
        assert!(p.view.as_ref().unwrap().artists.is_ready());
    });
    let seen = art_seen.lock().unwrap();
    assert_eq!(
        seen.iter().filter(|id| *id == &img_404_wire).count(),
        1,
        "404 image must be remembered as missing without retrying"
    );
    assert_eq!(
        seen.iter().filter(|id| *id == &img_500_wire).count(),
        1,
        "500 image must back off without a render-loop retry storm"
    );
}

#[gpui::test]
fn library_change_kinds_and_unknown_words_handled_without_error(cx: &mut gpui::TestAppContext) {
    use std::collections::HashMap;

    cx.executor().allow_parking();
    let img_late = Id::from_bytes([0x91; 16]);
    let (art_addr, _) = art_server(HashMap::from([(
        img_late,
        ArtReply::Ok(test_jpeg([80, 180, 90])),
    )]));
    let round = |rev: u64, img: Option<Id>| {
        vec![
            reply("history.span:month", two_year_gap_span_json(rev)),
            reply(
                "history.artists",
                artists_payload(vec![custom_artist(0, None, img, None, None)], rev),
            ),
            reply("history.albums", albums_payload(Vec::new(), rev)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": rev }),
            ),
        ]
    };
    let mut replies = round(1, None);
    replies.extend(round(6, Some(img_late)));
    replies.extend(round(7, Some(img_late)));
    replies.extend(round(8, Some(img_late)));
    replies.extend(round(9, Some(img_late)));
    let (net, asked) = gated_hub(replies, None);
    let net = net.with_art(art_addr, vec![THUMB_PX]);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "rev 1 settled", |cx| is_idle(&page, cx));
    cx.refresh().unwrap();
    let bounds_before = cx.debug_bounds("hist-artist-0").unwrap();
    let calls_after_initial = asked.lock().unwrap().len();

    // Unknown LibraryChange wire word while visible: ignored without error or reload.
    let unknown_event: Event = serde_json::from_value(serde_json::json!({
        "topic": "library",
        "libraryRevision": 2,
        "catalogRevision": 2,
        "changed": ["future_history_art"],
    }))
    .unwrap();
    let expected_unknown = LibraryChange::Unrecognized("future_history_art".into());
    assert!(matches!(
        &unknown_event,
        Event::Library(e) if e.changed == vec![expected_unknown]
    ));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Server(unknown_event)));
    assert!(page.read_with(cx, |p, _| p.quiet.is_none()));
    cx.background_executor.advance_clock(SETTLE);
    cx.run_until_parked();
    assert_eq!(asked.lock().unwrap().len(), calls_after_initial);

    // Unknown LibraryChange while hidden must not mark the page stale.
    page.update(cx, |p, cx| p.seen(false, cx));
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 3,
            catalog_revision: 3,
            changed: vec![LibraryChange::Unrecognized("future_history_art".into())],
        })));
    });
    page.update(cx, |p, cx| p.seen(true, cx));
    cx.run_until_parked();
    assert!(is_idle(&page, cx));
    assert_eq!(asked.lock().unwrap().len(), calls_after_initial);

    // Ratings, empty changed list, and unknown event topics are all ignored.
    let unknown_topic: Event =
        serde_json::from_value(serde_json::json!({ "topic": "future_topic" })).unwrap();
    assert_eq!(unknown_topic, Event::Unrecognized);
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 4,
            catalog_revision: 4,
            changed: vec![LibraryChange::Ratings],
        })));
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 5,
            catalog_revision: 5,
            changed: Vec::new(),
        })));
        cx.emit(LinkEvent::Server(unknown_topic));
    });
    cx.background_executor.advance_clock(SETTLE);
    cx.run_until_parked();
    assert_eq!(asked.lock().unwrap().len(), calls_after_initial);

    // Unknown word paired with Metadata reloads visible rows so late art appears in place.
    let mixed: Event = serde_json::from_value(serde_json::json!({
        "topic": "library",
        "libraryRevision": 6,
        "catalogRevision": 6,
        "changed": ["future_history_art", "metadata"],
    }))
    .unwrap();
    link.update(cx, |_, cx| cx.emit(LinkEvent::Server(mixed)));
    assert!(page.read_with(cx, |p, _| p.quiet.is_some()));
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "metadata reload settled", |cx| {
        is_idle(&page, cx) && read_at(&page, cx) == 6
    });
    cx.refresh().unwrap();
    wait_for(cx, "late picture decoded in place", |cx| {
        page.read_with(cx, |p, _| p.thumbs.contains(img_late, THUMB_PX))
    });
    cx.refresh().unwrap();
    assert_eq!(cx.debug_bounds("hist-artist-0").unwrap(), bounds_before);

    // Membership, Stats and Artwork also schedule reloads. The last has what was
    // missing asked for again too.
    let changes = [
        LibraryChange::Membership,
        LibraryChange::Stats,
        LibraryChange::Artwork,
    ];
    for (rev, change) in (7..).zip(changes) {
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: rev,
                catalog_revision: rev,
                changed: vec![change],
            })));
        });
        assert!(page.read_with(cx, |p, _| p.quiet.is_some()));
        cx.background_executor.advance_clock(SETTLE);
        wait_for(cx, "change reload settled", |cx| {
            is_idle(&page, cx) && read_at(&page, cx) == rev
        });
    }
}

fn artist_what(name: &str, id: Option<u8>) -> HistoryWhat {
    let subject = match id {
        Some(b) => HistorySubject::artist_id(Id::from_bytes([b; 16]).into()),
        None => HistorySubject::Artist {
            artist_id: None,
            key: Some(name.to_lowercase()),
        },
    };
    HistoryWhat::Subject(Arc::new(ChosenMusic {
        subject,
        name: name.to_owned(),
        image_id: None,
        dominant_color: None,
        artist: None,
        album: None,
    }))
}

fn album_what(name: &str, id: u8) -> HistoryWhat {
    HistoryWhat::Subject(Arc::new(ChosenMusic {
        subject: HistorySubject::Album {
            album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
                id: Id::from_bytes([id; 16]).into(),
            }),
            artist_key: None,
            key: None,
        },
        name: name.to_owned(),
        image_id: None,
        dominant_color: None,
        artist: None,
        album: None,
    }))
}

fn song_what(name: &str, id: u8) -> HistoryWhat {
    HistoryWhat::Subject(Arc::new(ChosenMusic {
        subject: HistorySubject::Song {
            recording_id: Some(Id::from_bytes([id; 16]).into()),
            artist_key: None,
            title_key: None,
        },
        name: name.to_owned(),
        image_id: None,
        dominant_color: None,
        artist: None,
        album: None,
    }))
}

fn month_span_json(plays: u64, days: u64, period: &str, rev: u64) -> Value {
    let buckets = if plays > 0 {
        serde_json::json!([{
            "period": period, "plays": plays, "days": days, "layers": []
        }])
    } else {
        serde_json::json!([])
    };
    span_json(plays, days, rev, buckets)
}

#[gpui::test]
fn choosing_artist_album_and_song_loads_only_required_reads_and_keeps_when(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let artist = artist_what("Alder", Some(0x11));
    let album = album_what("Cairn", 0x22);
    let song = song_what("Harbor", 0x33);
    let replies = vec![
        // Initial All music + All time:
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(3, 3, 1)),
        reply("history.albums", rich_albums_json(3, 3, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Narrow to 2018:
        reply("history.span", span_json(25, 8, 1, serde_json::json!([]))),
        reply("history.artists", rich_artists_json(2, 2, 1)),
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Artist in 2018 -> subject lifetime span (Month) + year span (Day) + albums + songs:
        reply("history.span:month", month_span_json(40, 12, "2018-03", 1)),
        reply(
            "history.span:day",
            span_json(15, 5, 1, serde_json::json!([])),
        ),
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Album in 2018 -> subject lifetime span (Month) + year span (Day) + songs ONLY:
        reply("history.span:month", month_span_json(20, 6, "2018-03", 1)),
        reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Song in 2018 -> subject lifetime span (Month) + year span (Day) ONLY (no lists):
        reply("history.span:month", month_span_json(8, 3, "2018-03", 1)),
        reply(
            "history.span:day",
            span_json(4, 2, 1, serde_json::json!([])),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018 loaded", |cx| is_idle(&page, cx));
    let before_subjects = asked.lock().unwrap().len();

    page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
    wait_for(cx, "artist in 2018 loaded", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.what, artist);
        assert_eq!(p.when, HistoryWhen::Year(2018));
        assert!(
            p.find_cached(&artist, HistoryWhen::Year(2018), p.lens)
                .is_some()
        );
    });

    page.update(cx, |p, cx| p.choose_what(album.clone(), false, cx));
    wait_for(cx, "album in 2018 loaded", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.what, album);
        assert_eq!(p.when, HistoryWhen::Year(2018));
        assert!(
            p.find_cached(&album, HistoryWhen::Year(2018), p.lens)
                .is_some()
        );
    });

    page.update(cx, |p, cx| p.choose_what(song.clone(), false, cx));
    wait_for(cx, "song in 2018 loaded", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.what, song);
        assert_eq!(p.when, HistoryWhen::Year(2018));
        assert!(
            p.find_cached(&song, HistoryWhen::Year(2018), p.lens)
                .is_some()
        );
    });

    let calls = asked.lock().unwrap();
    let sub_calls: Vec<&str> = calls[before_subjects..]
        .iter()
        .map(|(m, _)| m.as_str())
        .collect();
    assert!(
        !sub_calls.contains(&"history.artists"),
        "subject views must never call history.artists: {sub_calls:?}"
    );
    assert_eq!(
        sub_calls.iter().filter(|&&m| m == "history.albums").count(),
        1,
        "only Artist calls history.albums"
    );
    assert_eq!(
        sub_calls.iter().filter(|&&m| m == "history.songs").count(),
        2,
        "Artist and Album call history.songs, Song does not"
    );
    for (_, params) in calls[before_subjects..]
        .iter()
        .filter(|(m, _)| m == "history.span")
    {
        let kind = params["scope"]["subject"]["type"].as_str();
        let expected = if kind == Some("artist") {
            Some("albums")
        } else {
            None
        };
        assert_eq!(
            params.get("layers").and_then(Value::as_str),
            expected,
            "explicit SpanLayers must match subject kind: {params}"
        );
    }
}

#[gpui::test]
fn changing_what_while_reads_in_flight_drops_stale_answers(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist_a = artist_what("Artist A", Some(0x11));
    let artist_b = artist_what("Artist B", Some(0x22));
    let (rel_a_span, gate_a_span) = oneshot::channel();
    let (rel_a_albums, gate_a_albums) = oneshot::channel();
    let (rel_a_songs, gate_a_songs) = oneshot::channel();
    let replies = vec![
        // Initial All music + All time:
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(3, 3, 1)),
        reply("history.albums", rich_albums_json(3, 3, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Artist A at All time (gated in flight):
        GatedReply {
            method: "history.span",
            outcome: Ok(month_span_json(99, 20, "2018-01", 1)),
            gate: Some(gate_a_span),
        },
        GatedReply {
            method: "history.albums",
            outcome: Ok(rich_albums_json(2, 2, 1)),
            gate: Some(gate_a_albums),
        },
        GatedReply {
            method: "history.songs",
            outcome: Ok(serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 })),
            gate: Some(gate_a_songs),
        },
        // Artist B at All time (completes cleanly):
        reply("history.span", month_span_json(12, 4, "2016-05", 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial load", |cx| is_idle(&page, cx));

    // Each gated read must have claimed its reply, or Artist B's could claim it instead.
    let sub_a = serde_json::to_value(artist_a.subject().unwrap()).unwrap();
    page.update(cx, |p, cx| p.choose_what(artist_a.clone(), false, cx));
    wait_for(cx, "Artist A gated reads received by hub", |_| {
        let calls = asked.lock().unwrap();
        ["history.span", "history.albums", "history.songs"]
            .iter()
            .all(|method| {
                calls
                    .iter()
                    .any(|(m, p)| m == method && p["scope"]["subject"] == sub_a)
            })
    });

    // Switch to Artist B while Artist A's span/albums/songs are still pending:
    page.update(cx, |p, cx| p.choose_what(artist_b.clone(), false, cx));
    wait_for(cx, "Artist B settled", |cx| is_idle(&page, cx));

    // Release Artist A's late answers after Artist B has landed:
    let _ = rel_a_span.send(());
    let _ = rel_a_albums.send(());
    let _ = rel_a_songs.send(());
    cx.run_until_parked();

    page.read_with(cx, |p, _| {
        assert_eq!(p.what, artist_b);
        let view = p.view.as_ref().unwrap();
        assert_eq!(view.what, artist_b);
        assert_eq!(view.span_ready().unwrap().plays, 12);
        assert!(
            p.find_cached(&artist_a, HistoryWhen::AllTime, p.lens)
                .is_none(),
            "stale Artist A answers must never enter the cache"
        );
        assert!(
            p.find_cached(&artist_b, HistoryWhen::AllTime, p.lens)
                .is_some()
        );
    });
}

#[gpui::test]
fn switching_year_for_same_subject_adopts_subject_span_and_all_time_reuses_span(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let song = song_what("Harbor", 0x33);
    let (rel_life, gate_life) = oneshot::channel();
    let replies = vec![
        // All music + All time:
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Year 2016 all music:
        reply("history.span", span_json(10, 4, 1, serde_json::json!([]))),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Song in 2016: lifetime span (Month, gated) + 2016 span (Day):
        GatedReply {
            method: "history.span:month",
            outcome: Ok(month_span_json(18, 7, "2016-03", 1)),
            gate: Some(gate_life),
        },
        reply(
            "history.span:day",
            span_json(7, 3, 1, serde_json::json!([])),
        ),
        // Switch Song to 2018 while lifetime span is still in flight -> only 2018 Day span:
        reply(
            "history.span:day",
            span_json(11, 4, 1, serde_json::json!([])),
        ),
        // Barrier song read to flush the mock hub channel after AllTime reuse:
        reply("history.span:month", month_span_json(2, 1, "2018-01", 1)),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "2016", |cx| is_idle(&page, cx));
    let before = asked.lock().unwrap().len();

    let song_sub_json = serde_json::to_value(song.subject().unwrap()).unwrap();
    page.update(cx, |p, cx| p.choose_what(song.clone(), false, cx));
    wait_for(cx, "song 2016 day span done, lifetime gated at hub", |cx| {
        asked.lock().unwrap().iter().any(|(m, p)| {
            m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == song_sub_json
        }) && page.read_with(cx, |p, _| {
            p.subject_river.is_reading() && !p.reading_any_view()
        })
    });

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    let _ = rel_life.send(());
    wait_for(cx, "song 2018 + adopted lifetime settled", |cx| {
        is_idle(&page, cx)
    });

    // Clear time to AllTime for the same Song -> reuses stored lifetime span with zero
    // `history.span` RPCs (only neighbours and Latest plays read).
    let before_all_time = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 18);
        assert!(!p.reading_current_span());
        assert!(!p.subject_river.is_reading());
    });

    // Synchronize through the mock hub with a real follow-up read so any
    // unexpected span RPC spawned by the AllTime transition would be recorded first.
    let other = song_what("Other", 0x44);
    let other_sub_json = serde_json::to_value(other.subject().unwrap()).unwrap();
    page.update(cx, |p, cx| p.choose_what(other, false, cx));
    wait_for(cx, "barrier read processed by hub", |cx| {
        asked
            .lock()
            .unwrap()
            .iter()
            .any(|(m, p)| m == "history.span" && p["scope"]["subject"] == other_sub_json)
            && is_idle(&page, cx)
    });

    let calls = asked.lock().unwrap();
    let song_month_spans = calls[before..]
        .iter()
        .filter(|(m, p)| {
            m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == song_sub_json
        })
        .count();
    assert_eq!(
        song_month_spans, 1,
        "lifetime month span must be adopted across year switches and reused at AllTime"
    );
    assert!(
        calls[before_all_time..]
            .iter()
            .all(|(m, p)| !(m == "history.span" && p["scope"]["subject"] == song_sub_json)),
        "AllTime for a song whose lifetime span is loaded must issue zero span RPCs for it"
    );
}

#[gpui::test]
fn finder_maps_canonical_ids_and_widens_empty_year_to_all_time(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist_id = Id::from_bytes([0x51; 16]);
    let album_id = Id::from_bytes([0x52; 16]);
    let artist_sub = HistorySubject::artist_id(artist_id.into());
    let album_sub = HistorySubject::Album {
        album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
            id: album_id.into(),
        }),
        artist_key: None,
        key: None,
    };
    let search_json = serde_json::to_value(ritornel_contract::HistorySearchResults {
        artists: vec![HeardArtist {
            key: "alder".into(),
            name: "Alder".into(),
            artist_id: Some(artist_id.into()),
            subject: Some(artist_sub.clone()),
            image_id: None,
            portrait: Some(false),
            dominant_color: None,
            heard: Heard {
                plays: 30,
                days: Some(10),
                ..Default::default()
            },
        }],
        albums: vec![HeardAlbum {
            artist_key: "alder".into(),
            key: "cairn".into(),
            name: "Cairn".into(),
            artist_name: "Alder".into(),
            release_group_id: Some(album_id.into()),
            subject: Some(album_sub.clone()),
            artist_subject: Some(artist_sub.clone()),
            image_id: None,
            dominant_color: None,
            heard: Heard {
                plays: 20,
                days: Some(8),
                ..Default::default()
            },
        }],
        songs: Vec::new(),
        totals: ritornel_contract::HistorySearchTotals {
            artists: 1,
            albums: 1,
            songs: 0,
        },
        library_revision: 1,
    })
    .unwrap();
    let (rel_empty_day, gate_empty_day) = oneshot::channel();
    let replies = vec![
        // All music + All time:
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Narrow to 2018:
        reply("history.span", span_json(25, 8, 1, serde_json::json!([]))),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // history.search("Alder"):
        reply("history.search", search_json),
        // Choosing searched Artist while in 2018: lifetime span + 2018 span (0 plays!) + lists:
        reply("history.span:month", month_span_json(30, 10, "2016-03", 1)),
        GatedReply {
            method: "history.span:day",
            outcome: Ok(span_json(0, 0, 1, serde_json::json!([]))),
            gate: Some(gate_empty_day),
        },
        reply("history.albums", rich_albums_json(0, 0, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Widened to AllTime automatically (reuses lifetime span; loads lists):
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    let events: Arc<Mutex<Vec<HistoryEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_sub = Arc::clone(&events);
    cx.update(|_, cx| {
        cx.subscribe(&page, move |_, ev: &HistoryEvent, _| {
            events_sub.lock().unwrap().push(ev.clone());
        })
        .detach();
    });

    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018", |cx| is_idle(&page, cx));

    search_for(&page, "Alder", cx);
    wait_for(cx, "finder results", |cx| !found(&page, cx).is_empty());

    // Finder queries history.search across All time (no scope) with limit 8:
    {
        let calls = asked.lock().unwrap();
        let search_call = calls
            .iter()
            .rev()
            .find(|(m, _)| m == "history.search")
            .unwrap();
        assert_eq!(search_call.1["query"], "Alder");
        assert_eq!(search_call.1["limit"], 8);
        assert!(
            search_call.1.get("scope").is_none() || search_call.1["scope"].is_null(),
            "finder must search all time so narrowing to a year can still find other years"
        );
    }

    let rows = found(&page, cx);
    assert_eq!(rows.len(), 2);
    let (chosen_artist, chosen_album) = (rows[0].clone(), rows[1].clone());
    assert_eq!(chosen_artist.subject, artist_sub);
    assert_eq!(chosen_album.subject, album_sub);
    assert_eq!(
        chosen_album.artist.as_ref().unwrap().subject,
        artist_sub,
        "finder carries server-verified artistSubject from history.search"
    );

    events.lock().unwrap().clear();
    let chosen_artist_sub = chosen_artist.subject.clone();
    page.update(cx, |p, cx| {
        p.choose_what(HistoryWhat::Subject(Arc::new(chosen_artist)), true, cx);
    });
    wait_for(cx, "lifetime span stored before empty year settles", |cx| {
        page.read_with(cx, |p, _| p.find_subject_span(&chosen_artist_sub).is_some())
    });
    let _ = rel_empty_day.send(());
    wait_for(cx, "widened to AllTime", |cx| {
        is_idle(&page, cx) && page.read_with(cx, |p, _| p.when == HistoryWhen::AllTime)
    });
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, HistoryEvent::Sync(v) if v.when == HistoryWhen::AllTime)),
        "widening an empty searched year must emit HistoryEvent::Sync"
    );
}

#[gpui::test]
fn gone_library_subject_cancels_siblings_and_recovers_to_all_music(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let gone_artist = artist_what("Vanished", Some(0x99));
    let (rel_albums, gate_albums) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Gone artist: span returns NotFound while albums is still gated:
        err_reply("history.span", ErrorCode::NotFound, "artist removed"),
        GatedReply {
            method: "history.albums",
            outcome: Ok(rich_albums_json(1, 1, 1)),
            gate: Some(gate_albums),
        },
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_what(gone_artist.clone(), false, cx));
    wait_for(cx, "gone artist settled", |cx| is_idle(&page, cx));
    let _ = rel_albums.send(());
    cx.run_until_parked();

    page.read_with(cx, |p, _| {
        assert_eq!(p.what, gone_artist);
        let v = p.view.as_ref().unwrap();
        assert!(matches!(v.span, Slot::Failed(SpanError::NotFound)));
        assert!(
            p.find_cached(&gone_artist, HistoryWhen::AllTime, p.lens)
                .is_none()
        );
    });

    // Choosing All music recovers cleanly from cache:
    page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.what, HistoryWhat::All);
        assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 35);
    });
}

#[gpui::test]
fn contract_19_drops_what_and_when_and_dormant_warm_stays_all_music(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist = artist_what("Alder", Some(0x11));
    let old_replies = Vec::new();
    let old_desc = descriptor_with_contract(ServerRole::Hub, 19, None);
    let (old_net, _) = gated_hub(old_replies, Some(old_desc));
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    let events: Arc<Mutex<Vec<HistoryEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_sub = Arc::clone(&events);
    cx.update(|cx| {
        cx.subscribe(&page, move |_, ev: &HistoryEvent, _| {
            events_sub.lock().unwrap().push(ev.clone());
        })
        .detach();
    });

    page.update(cx, |p, cx| {
        p.what = artist.clone();
        p.when = HistoryWhen::Year(2018);
        cx.notify();
    });
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(old_net))));
    wait_for(cx, "old hub river loaded", |cx| is_idle(&page, cx));

    page.read_with(cx, |p, _| {
        assert!(p.hub_too_old());
        assert_eq!(p.what, HistoryWhat::All);
        assert_eq!(p.when, HistoryWhen::AllTime);
    });
    assert!(events.lock().unwrap().iter().any(|e| matches!(
        e,
        HistoryEvent::Sync(v) if v.what == HistoryWhat::All && v.when == HistoryWhen::AllTime
    )));

    // Dormant warm never runs when a subject is selected (even on reconnect
    // with no river loaded), and does run when `what` is All music:
    let (fresh_net, asked) = gated_hub(vec![], None);
    let link2 = cx.update(crate::link::unlinked);
    let dormant = gpui::AppContext::new(cx, |cx| {
        let mut p = HistoryPage::new_dormant(&link2, cx);
        p.what = artist.clone();
        p
    });
    link2.update(cx, |_, cx| {
        cx.emit(LinkEvent::Connected(Arc::new(fresh_net)));
    });
    cx.background_executor.advance_clock(WARM_DELAY);
    cx.run_until_parked();
    dormant.read_with(cx, |p, _| {
        assert!(
            p.warm.is_none() && !p.all_river.is_reading() && !p.reading_any_view(),
            "dormant warm must not start while a subject is chosen"
        );
    });
    assert!(
        asked.lock().unwrap().is_empty(),
        "dormant warm must stay All music + All time only"
    );
    // Control: switching the same hidden page back to All music and reconnecting warms:
    let (all_net, _) = gated_hub(
        vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", rich_artists_json(1, 1, 1)),
            reply("history.albums", rich_albums_json(1, 1, 1)),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ],
        None,
    );
    dormant.update(cx, |p, _| p.what = HistoryWhat::All);
    link2.update(cx, |_, cx| {
        cx.emit(LinkEvent::Connected(Arc::new(all_net)));
    });
    cx.background_executor.advance_clock(WARM_DELAY);
    wait_for(cx, "dormant warm runs for All music on reconnect", |cx| {
        dormant.read_with(cx, |p, _| p.all_span.is_some()) && is_idle(&dormant, cx)
    });

    // HistoryVisit::is_start and same_position include `what`:
    let start = HistoryVisit::default();
    assert!(start.is_start());
    let with_artist = HistoryVisit {
        what: artist.clone(),
        ..HistoryVisit::default()
    };
    assert!(!with_artist.is_start());
    assert!(!start.same_position(&with_artist));
    let _ = dormant;

    // Older hub with ONLY a chosen subject (at AllTime) must also drop `what` to All:
    let old_replies2 = Vec::new();
    let old_desc2 = descriptor_with_contract(ServerRole::Hub, 19, None);
    let (old_net2, _) = gated_hub(old_replies2, Some(old_desc2));
    let link3 = cx.update(crate::link::unlinked);
    let page3 = gpui::AppContext::new(cx, |cx| shown_page(&link3, cx));
    let events3: Arc<Mutex<Vec<HistoryEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events3_sub = Arc::clone(&events3);
    cx.update(|cx| {
        cx.subscribe(&page3, move |_, ev: &HistoryEvent, _| {
            events3_sub.lock().unwrap().push(ev.clone());
        })
        .detach();
    });
    page3.update(cx, |p, _| {
        p.what = artist.clone();
        p.when = HistoryWhen::AllTime;
    });
    link3.update(cx, |_, cx| {
        cx.emit(LinkEvent::Connected(Arc::new(old_net2)))
    });
    wait_for(cx, "old hub subject-only drop", |cx| is_idle(&page3, cx));
    page3.read_with(cx, |p, _| {
        assert_eq!(p.what, HistoryWhat::All);
        assert_eq!(p.when, HistoryWhen::AllTime);
    });
    assert!(events3.lock().unwrap().iter().any(|e| matches!(
        e,
        HistoryEvent::Sync(v) if v.what == HistoryWhat::All && v.when == HistoryWhen::AllTime
    )));
}

#[gpui::test]
fn finder_supports_streamed_only_separate_versions_guest_artists_and_short_queries(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let guest_id = Id::from_bytes([0x61; 16]);
    let rel_id = Id::from_bytes([0x63; 16]);
    let rec_id = Id::from_bytes([0x64; 16]);
    let guest_sub = HistorySubject::artist_id(guest_id.into());
    let streamed_artist_sub = HistorySubject::Artist {
        artist_id: None,
        key: Some("mira-stream".into()),
    };
    let sep_version_sub = HistorySubject::Album {
        album: Some(ritornel_contract::AlbumRef::Release { id: rel_id.into() }),
        artist_key: None,
        key: None,
    };
    let streamed_album_sub = HistorySubject::Album {
        album: None,
        artist_key: Some("mira-stream".into()),
        key: Some("tide-ep".into()),
    };
    let song_sub = HistorySubject::song_recording(rec_id.into());

    // Separate-version release-group album (AlbumRef::Release), streamed-only
    // artist/album, guest-only artist, and a song on the separate-version album.
    let search_results = ritornel_contract::HistorySearchResults {
        artists: vec![
            HeardArtist {
                key: "mira-stream".into(),
                name: "Mira Stream".into(),
                artist_id: None,
                subject: Some(streamed_artist_sub.clone()),
                image_id: None,
                portrait: None,
                dominant_color: None,
                heard: Heard {
                    plays: 42,
                    days: Some(12),
                    ..Default::default()
                },
            },
            HeardArtist {
                key: "guest-vocal".into(),
                name: "Guest Vocal".into(),
                artist_id: Some(guest_id.into()),
                subject: Some(guest_sub.clone()),
                image_id: None,
                portrait: Some(false),
                dominant_color: None,
                heard: Heard {
                    plays: 11,
                    days: Some(4),
                    ..Default::default()
                },
            },
        ],
        albums: vec![
            HeardAlbum {
                artist_key: "guest-vocal".into(),
                key: "cairn-deluxe".into(),
                name: "Cairn (Deluxe)".into(),
                artist_name: "Guest Vocal".into(),
                release_group_id: None,
                subject: Some(sep_version_sub.clone()),
                artist_subject: Some(guest_sub.clone()),
                image_id: None,
                dominant_color: None,
                heard: Heard {
                    plays: 25,
                    days: Some(8),
                    ..Default::default()
                },
            },
            HeardAlbum {
                artist_key: "mira-stream".into(),
                key: "tide-ep".into(),
                name: "Tide EP".into(),
                artist_name: "Mira Stream".into(),
                release_group_id: None,
                subject: Some(streamed_album_sub.clone()),
                artist_subject: Some(streamed_artist_sub.clone()),
                image_id: None,
                dominant_color: None,
                heard: Heard {
                    plays: 19,
                    days: Some(6),
                    ..Default::default()
                },
            },
        ],
        songs: vec![HeardSong {
            subject: song_sub.clone(),
            artist_subject: Some(guest_sub.clone()),
            title: "Harbor".into(),
            artist_name: "Guest Vocal".into(),
            image_id: None,
            dominant_color: None,
            albums: vec![ritornel_contract::SongAlbum {
                subject: sep_version_sub.clone(),
                artist_subject: Some(guest_sub.clone()),
                artist_name: Some("Guest Vocal".into()),
                name: "Cairn (Deluxe)".into(),
                image_id: None,
                dominant_color: None,
                plays: 14,
            }],
            album_count: None,
            heard: Heard {
                plays: 14,
                days: Some(5),
                ..Default::default()
            },
        }],
        totals: ritornel_contract::HistorySearchTotals {
            artists: 2,
            albums: 2,
            songs: 1,
        },
        library_revision: 1,
    };
    let search_json = serde_json::to_value(&search_results).unwrap();

    let heard_sep_album = search_results.albums[0].clone();
    let albums_payload = serde_json::to_value(HeardAlbums {
        albums: vec![heard_sep_album.clone()],
        total: 1,
        library_revision: 1,
    })
    .unwrap();
    let songs_payload = serde_json::to_value(ritornel_contract::HeardSongs {
        songs: search_results.songs.clone(),
        total: 1,
        library_revision: 1,
    })
    .unwrap();
    let one_char_json = serde_json::to_value(ritornel_contract::HistorySearchResults {
        artists: vec![search_results.artists[0].clone()],
        albums: Vec::new(),
        songs: Vec::new(),
        totals: ritornel_contract::HistorySearchTotals {
            artists: 1,
            albums: 0,
            songs: 0,
        },
        library_revision: 1,
    })
    .unwrap();

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", albums_payload.clone()),
        reply("history.songs", songs_payload.clone()),
        // 1-char query ("m"):
        reply("history.search", one_char_json),
        // Full query ("a"):
        reply("history.search", search_json),
        // 1. Pick streamed-only artist verbatim:
        reply("history.span:month", month_span_json(42, 12, "2016-03", 1)),
        reply("history.albums", albums_payload.clone()),
        reply("history.songs", songs_payload.clone()),
        // 2. Pick song from finder -> separate-version album crumb -> guest artist:
        reply("history.span:month", month_span_json(14, 5, "2016-03", 1)),
        reply("history.span:month", month_span_json(25, 8, "2016-03", 1)),
        reply("history.songs", songs_payload.clone()),
        reply("history.span:month", month_span_json(11, 4, "2016-03", 1)),
        reply("history.albums", albums_payload),
        reply("history.songs", songs_payload),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial load", |cx| is_idle(&page, cx));

    // Empty and whitespace-only queries send zero history.search RPCs:
    let before_empty = asked.lock().unwrap().len();
    cx.update(|window, cx| {
        page.update(cx, |p, cx| {
            p.finder.open(window, cx);
            p.finder_typed("   ".to_owned(), window, cx);
        });
    });
    cx.background_executor
        .advance_clock(crate::search::SETTLE + Duration::from_millis(50));
    cx.run_until_parked();
    assert_eq!(
        asked.lock().unwrap().len(),
        before_empty,
        "whitespace-only query must not call history.search"
    );
    assert!(found(&page, cx).is_empty());

    // 1-char query sends history.search directly:
    search_for(&page, "m", cx);
    wait_for(cx, "1-char search settled", |cx| {
        found(&page, cx).len() == 1
    });
    {
        let calls = asked.lock().unwrap();
        let last = calls
            .iter()
            .rev()
            .find(|(m, _)| m == "history.search")
            .unwrap();
        assert_eq!(last.1["query"], "m");
    }

    // Mixed results: first row of each kind ordered by plays, then tails
    // merged by plays without reordering within a kind, keeping Release
    // album, streamed-only subjects, and guest-only artist verbatim:
    search_for(&page, "a", cx);
    wait_for(cx, "mixed finder rows settled", |cx| {
        found(&page, cx).len() == 5
    });
    // Played 42, 25 and 14 times, then 19 and 11: each kind's first row, then
    // the rest by plays.
    let rows: [ChosenMusic; 5] = found(&page, cx).try_into().unwrap();
    let [
        streamed_artist,
        sep_album,
        song_row,
        streamed_album,
        guest_artist,
    ] = rows;
    assert_eq!(streamed_artist.subject, streamed_artist_sub);
    assert_eq!(sep_album.subject, sep_version_sub);
    assert_eq!(streamed_album.subject, streamed_album_sub);
    assert_eq!(song_row.subject, song_sub);
    assert_eq!(guest_artist.subject, guest_sub);

    // Pick streamed-only artist verbatim:
    page.update(cx, |p, cx| {
        p.choose_what(HistoryWhat::Subject(Arc::new(streamed_artist)), true, cx);
    });
    wait_for(cx, "streamed artist settled", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p.what.subject().cloned()),
        Some(streamed_artist_sub)
    );

    // Pick song -> follow separate-version Release album crumb -> carries guest artist crumb!
    page.update(cx, |p, cx| {
        p.choose_what(HistoryWhat::Subject(Arc::new(song_row)), true, cx);
    });
    wait_for(cx, "finder song settled", |cx| is_idle(&page, cx));
    let song_album_crumb =
        page.read_with(cx, |p, _| p.what.chosen().unwrap().album.clone().unwrap());
    assert_eq!(song_album_crumb.subject, sep_version_sub);
    assert_eq!(
        song_album_crumb.artist.as_ref().unwrap().subject,
        guest_sub,
        "SongAlbum.artistSubject must attach artist crumb onto song's album crumb"
    );

    page.update(cx, |p, cx| p.choose_crumb(&song_album_crumb, cx));
    // Before any RPC finishes, the album immediately has its guest artist crumb:
    assert_eq!(
        page.read_with(cx, |p, _| p
            .what
            .chosen()
            .unwrap()
            .artist
            .as_ref()
            .unwrap()
            .subject
            .clone()),
        guest_sub
    );
    wait_for(cx, "separate-version album settled", |cx| {
        is_idle(&page, cx)
    });
    let crumb_album_what = page.read_with(cx, |p, _| p.what.clone());
    let album_artist_crumb =
        page.read_with(cx, |p, _| p.what.chosen().unwrap().artist.clone().unwrap());
    page.update(cx, |p, cx| p.choose_crumb(&album_artist_crumb, cx));
    wait_for(cx, "guest artist settled", |cx| is_idle(&page, cx));

    // Clicking same separate-version Release album from artist's list hits cache (0 RPCs):
    let before_revisit = asked.lock().unwrap().len();
    let list_album = ChosenMusic::from_album(&heard_sep_album).unwrap();
    page.update(cx, |p, cx| {
        p.choose_what(HistoryWhat::Subject(Arc::new(list_album)), false, cx);
    });
    assert_eq!(asked.lock().unwrap().len(), before_revisit);
    assert_eq!(page.read_with(cx, |p, _| p.what.clone()), crumb_album_what);
}

#[gpui::test]
fn bidirectional_lifetime_span_adoption_between_all_time_and_year(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist_a = artist_what("Alder", Some(0x71));
    let artist_b = artist_what("Birch", Some(0x72));
    let (rel_a_month, gate_a_month) = oneshot::channel();
    let (rel_b_month, gate_b_month) = oneshot::channel();
    let replies = vec![
        // Initial All music + All time:
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Narrow to 2016:
        reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Direction 1 (Year -> AllTime): Artist A in 2016 starts gated lifetime month span:
        GatedReply {
            method: "history.span:month",
            outcome: Ok(month_span_json(44, 15, "2016-03", 1)),
            gate: Some(gate_a_month),
        },
        reply(
            "history.span:day",
            span_json(12, 5, 1, serde_json::json!([])),
        ),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Switch Artist A to AllTime while month span still gated -> ONLY lists (NO 2nd month):
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Direction 2 (AllTime -> Year): Artist B at AllTime starts gated lifetime month span:
        GatedReply {
            method: "history.span:month",
            outcome: Ok(month_span_json(28, 9, "2018-04", 1)),
            gate: Some(gate_b_month),
        },
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Switch Artist B to 2018 while month span still gated -> ONLY day span + lists:
        reply(
            "history.span:day",
            span_json(9, 3, 1, serde_json::json!([])),
        ),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "2016 loaded", |cx| is_idle(&page, cx));

    // Direction 1: Year -> AllTime while month span is in flight:
    let sub_a = serde_json::to_value(artist_a.subject().unwrap()).unwrap();
    let sub_b = serde_json::to_value(artist_b.subject().unwrap()).unwrap();
    let has_month = |sub: &Value| {
        asked.lock().unwrap().iter().any(|(m, p)| {
            m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == *sub
        })
    };
    page.update(cx, |p, cx| p.choose_what(artist_a.clone(), false, cx));
    wait_for(cx, "Artist A 2016 view done, month span gated", |cx| {
        has_month(&sub_a)
            && page.read_with(cx, |p, _| {
                p.subject_river.is_reading() && !p.reading_any_view()
            })
    });
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));
    wait_for(
        cx,
        "Artist A AllTime lists done, still waiting on month span",
        |cx| {
            page.read_with(cx, |p, _| {
                !p.reading_lists.any_running() && p.reading_current_all_time_river()
            })
        },
    );
    let _ = rel_a_month.send(());
    wait_for(
        cx,
        "Artist A AllTime settled with adopted month span",
        |cx| is_idle(&page, cx),
    );
    page.read_with(cx, |p, _| {
        assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 44);
        assert!(
            p.find_cached(&artist_a, HistoryWhen::AllTime, p.lens)
                .is_some()
        );
    });

    // Direction 2: AllTime -> Year while month span is in flight:
    page.update(cx, |p, cx| p.choose_what(artist_b.clone(), false, cx));
    wait_for(cx, "Artist B AllTime lists done, month span gated", |cx| {
        has_month(&sub_b)
            && page.read_with(cx, |p, _| {
                !p.reading_lists.any_running() && p.subject_river.is_reading()
            })
    });
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(
        cx,
        "Artist B 2018 view done, month span still gated",
        |cx| {
            page.read_with(cx, |p, _| {
                !p.reading_any_view() && p.subject_river.is_reading()
            })
        },
    );
    let _ = rel_b_month.send(());
    wait_for(cx, "Artist B 2018 settled with adopted month span", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, _| {
        assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 9);
        assert_eq!(
            p.find_subject_span(artist_b.subject().unwrap())
                .unwrap()
                .plays,
            28
        );
        assert!(p.calendar().is_some());
    });

    let calls = asked.lock().unwrap();
    let count_month = |sub: &Value| {
        calls
            .iter()
            .filter(|(m, p)| {
                m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == *sub
            })
            .count()
    };
    assert_eq!(
        count_month(&sub_a),
        1,
        "Year -> AllTime must adopt month span"
    );
    assert_eq!(
        count_month(&sub_b),
        1,
        "AllTime -> Year must adopt month span"
    );
}

#[gpui::test]
fn subject_lifetime_span_is_reread_after_library_reload(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist = artist_what("Alder", Some(0x73));
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // First load of Artist at AllTime (40 plays):
        reply("history.span:month", month_span_json(40, 12, "2016-03", 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Reload after library change (55 plays):
        reply("history.span:all-month", two_year_gap_span_json(2)),
        reply("history.span:month", month_span_json(55, 16, "2018-04", 2)),
        reply("history.albums", rich_albums_json(2, 2, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
    wait_for(cx, "artist loaded", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 40);
        assert_eq!(
            p.find_subject_span(artist.subject().unwrap())
                .unwrap()
                .plays,
            40
        );
    });

    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 1,
            changed: vec![LibraryChange::Stats],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "artist reloaded after library change", |cx| {
        is_idle(&page, cx) && read_at(&page, cx) >= 2
    });
    page.read_with(cx, |p, _| {
        assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 55);
        assert_eq!(
            p.find_subject_span(artist.subject().unwrap())
                .unwrap()
                .plays,
            55
        );
    });
}

#[gpui::test]
fn finder_pick_in_year_with_plays_keeps_year_fresh_and_cached(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist = artist_what("Alder", Some(0x74));
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Narrow to 2018:
        reply(
            "history.span:day",
            span_json(25, 8, 1, serde_json::json!([])),
        ),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Fresh finder pick of Artist in 2018 with 12 plays -> MUST keep 2018:
        reply("history.span:month", month_span_json(40, 12, "2018-03", 1)),
        reply(
            "history.span:day",
            span_json(12, 5, 1, serde_json::json!([])),
        ),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018", |cx| is_idle(&page, cx));

    // Fresh path:
    page.update(cx, |p, cx| p.choose_what(artist.clone(), true, cx));
    wait_for(cx, "fresh artist in 2018 settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.when, HistoryWhen::Year(2018));
        assert!(!p.widen_on_empty);
        assert!(
            p.find_cached(&artist, HistoryWhen::Year(2018), p.lens)
                .is_some()
        );
    });

    // Cached path: go back to All in 2018 (cached), then pick Artist again with widen=true:
    page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
    page.update(cx, |p, cx| p.choose_what(artist.clone(), true, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.what, artist);
        assert_eq!(p.when, HistoryWhen::Year(2018));
        assert!(!p.widen_on_empty);
    });
}

#[gpui::test]
fn switching_subjects_within_year_fetches_new_subject_lifetime_river(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let artist_a = artist_what("Artist A", Some(0x75));
    let artist_b = artist_what("Artist B", Some(0x76));
    let (rel_a_month, gate_a_month) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply(
            "history.span:day",
            span_json(25, 8, 1, serde_json::json!([])),
        ),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Artist A in 2018 (month span gated):
        GatedReply {
            method: "history.span:month",
            outcome: Ok(month_span_json(40, 12, "2016-03", 1)),
            gate: Some(gate_a_month),
        },
        reply(
            "history.span:day",
            span_json(5, 2, 1, serde_json::json!([])),
        ),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Switch to Artist B in 2018 while A's month span is still pending:
        reply("history.span:month", month_span_json(12, 4, "2018-05", 1)),
        reply(
            "history.span:day",
            span_json(12, 4, 1, serde_json::json!([])),
        ),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018", |cx| is_idle(&page, cx));

    let sub_a = serde_json::to_value(artist_a.subject().unwrap()).unwrap();
    page.update(cx, |p, cx| p.choose_what(artist_a.clone(), false, cx));
    wait_for(cx, "A day span settled while A month span gated", |cx| {
        asked.lock().unwrap().iter().any(|(m, p)| {
            m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == sub_a
        }) && page.read_with(cx, |p, _| {
            !p.reading_any_view() && p.subject_river.is_reading()
        })
    });

    page.update(cx, |p, cx| p.choose_what(artist_b.clone(), false, cx));
    wait_for(cx, "B settled", |cx| is_idle(&page, cx));

    // Release A's cancelled month span AFTER B settled:
    let _ = rel_a_month.send(());
    cx.run_until_parked();

    page.read_with(cx, |p, _| {
        assert_eq!(p.what, artist_b);
        assert!(
            p.find_subject_span(artist_a.subject().unwrap()).is_none(),
            "cancelled lifetime span for A must never be stored"
        );
        assert_eq!(
            p.find_subject_span(artist_b.subject().unwrap())
                .unwrap()
                .plays,
            12
        );
        assert_eq!(p.calendar().unwrap().active_years(), vec![2018]);
    });
    let calls = asked.lock().unwrap();
    let sub_b = serde_json::to_value(artist_b.subject().unwrap()).unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|(m, p)| {
                m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == sub_b
            })
            .count(),
        1,
        "switching A -> B within a year must fetch B's own lifetime span"
    );
}

#[gpui::test]
fn cancelled_lifetime_answer_is_ignored_and_pre_reload_one_replaced(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let song_a = song_what("Alpha", 0x77);
    let song_b = song_what("Beta", 0x78);
    let (rel_cancelled, gate_cancelled) = oneshot::channel();
    let (rel_pre_reload, gate_pre_reload) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Song A at AllTime (gated, then cancelled by clearing to All music):
        GatedReply {
            method: "history.span:month",
            outcome: Ok(month_span_json(77, 10, "2016-03", 1)),
            gate: Some(gate_cancelled),
        },
        // Song B at AllTime (gated pre-reload answer 999, then reload answers 12):
        GatedReply {
            method: "history.span:month",
            outcome: Ok(month_span_json(999, 50, "2016-03", 1)),
            gate: Some(gate_pre_reload),
        },
        reply("history.span:all-month", two_year_gap_span_json(2)),
        reply("history.span:month", month_span_json(12, 4, "2018-03", 2)),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    // Part 1: cancel Song A's lifetime span by switching back to All music:
    let sub_a = serde_json::to_value(song_a.subject().unwrap()).unwrap();
    page.update(cx, |p, cx| p.choose_what(song_a.clone(), false, cx));
    wait_for(cx, "Song A month span received by hub", |cx| {
        asked.lock().unwrap().iter().any(|(m, p)| {
            m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == sub_a
        }) && page.read_with(cx, |p, _| p.subject_river.is_reading())
    });
    page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
    let _ = rel_cancelled.send(());
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert!(p.find_subject_span(song_a.subject().unwrap()).is_none());
        assert!(p.subject_calendar.is_none());
    });

    // Part 2: Song B pre-reload answer is read once more after the reload:
    let sub_b = serde_json::to_value(song_b.subject().unwrap()).unwrap();
    page.update(cx, |p, cx| p.choose_what(song_b.clone(), false, cx));
    wait_for(cx, "Song B pre-reload span received by hub", |cx| {
        asked.lock().unwrap().iter().any(|(m, p)| {
            m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == sub_b
        }) && page.read_with(cx, |p, _| p.subject_river.is_reading())
    });
    page.update(cx, |p, cx| p.load_all(cx));
    let _ = rel_pre_reload.send(());
    wait_for(cx, "Song B reload settled with 12 plays", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, _| {
        assert_eq!(
            p.find_subject_span(song_b.subject().unwrap())
                .unwrap()
                .plays,
            12
        );
        assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 12);
    });
}

#[gpui::test]
fn not_found_from_view_or_lifetime_span_cancels_siblings_and_clears_subject_span(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let artist_a = artist_what("Removed After Cached", Some(0x79));
    let artist_b = artist_what("Removed On Lifetime", Some(0x7a));
    let (rel_a_albums, gate_a_albums) = oneshot::channel();
    let (rel_b_day, gate_b_day) = oneshot::channel();
    let (rel_b_albums, gate_b_albums) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Case 1: Load Artist A at AllTime so subject_spans + subject_calendar are populated:
        reply("history.span:month", month_span_json(30, 10, "2016-03", 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Narrow Artist A to 2018 -> view day span returns NotFound while albums is gated:
        err_reply("history.span:day", ErrorCode::NotFound, "gone"),
        GatedReply {
            method: "history.albums",
            outcome: Ok(rich_albums_json(1, 1, 1)),
            gate: Some(gate_a_albums),
        },
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Case 2: Choose Artist B in 2018 -> lifetime month span returns NotFound while
        // day span and albums are gated:
        err_reply("history.span:month", ErrorCode::NotFound, "gone"),
        GatedReply {
            method: "history.span:day",
            outcome: Ok(span_json(5, 2, 1, serde_json::json!([]))),
            gate: Some(gate_b_day),
        },
        GatedReply {
            method: "history.albums",
            outcome: Ok(rich_albums_json(1, 1, 1)),
            gate: Some(gate_b_albums),
        },
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_what(artist_a.clone(), false, cx));
    wait_for(cx, "Artist A loaded with lifetime span", |cx| {
        is_idle(&page, cx)
    });
    assert!(page.read_with(cx, |p, _| {
        p.find_subject_span(artist_a.subject().unwrap()).is_some() && p.subject_calendar.is_some()
    }));

    // View NotFound cancels sibling reads and evicts subject_spans + subject_calendar:
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "Artist A view NotFound cancels siblings", |cx| {
        is_idle(&page, cx)
    });
    let _ = rel_a_albums.send(());
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert!(matches!(
            p.view.as_ref().unwrap().span,
            Slot::Failed(SpanError::NotFound)
        ));
        assert!(p.find_subject_span(artist_a.subject().unwrap()).is_none());
        assert!(p.subject_calendar.is_none());
    });

    // Lifetime span NotFound must cancel sibling day span & list reads too:
    page.update(cx, |p, cx| p.choose_what(artist_b.clone(), false, cx));
    wait_for(cx, "Artist B lifetime NotFound cancels siblings", |cx| {
        is_idle(&page, cx)
    });
    let _ = rel_b_day.send(());
    let _ = rel_b_albums.send(());
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        assert_eq!(p.what, artist_b);
        assert!(matches!(
            p.view.as_ref().unwrap().span,
            Slot::Failed(SpanError::NotFound)
        ));
        assert!(p.find_subject_span(artist_b.subject().unwrap()).is_none());
        assert!(p.subject_calendar.is_none());
        assert!(
            p.find_cached(&artist_b, HistoryWhen::Year(2018), p.lens)
                .is_none()
        );
    });
}

#[gpui::test]
fn failed_subject_lifetime_span_retries_when_shown_again(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist = artist_what("Alder", Some(0x7b));
    let song = song_what("Harbor", 0x7c);
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply(
            "history.span:day",
            span_json(25, 8, 1, serde_json::json!([])),
        ),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // 1. Artist in Year(2018): lifetime span fails first, succeeds on seen(true) retry:
        err_reply("history.span:month", ErrorCode::Internal, "river down"),
        reply(
            "history.span:day",
            span_json(10, 4, 1, serde_json::json!([])),
        ),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply("history.span:month", month_span_json(30, 10, "2018-03", 1)),
        // 2. Song at AllTime: lifetime span fails first, succeeds on seen(true) retry:
        err_reply("history.span:month", ErrorCode::Internal, "river down"),
        reply("history.span:month", month_span_json(14, 5, "2018-04", 1)),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018", |cx| is_idle(&page, cx));

    // Year case:
    page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
    wait_for(cx, "artist lifetime failed", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.has_river_problem()));
    page.update(cx, |p, cx| p.seen(false, cx));
    page.update(cx, |p, cx| p.seen(true, cx));
    wait_for(cx, "artist lifetime retried on seen(true)", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, _| {
        assert!(!p.has_river_problem());
        assert!(p.subject_calendar.is_some());
    });

    // AllTime case:
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));
    page.update(cx, |p, cx| p.choose_what(song.clone(), false, cx));
    wait_for(cx, "song AllTime lifetime failed", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.has_river_problem()));
    page.update(cx, |p, cx| p.seen(false, cx));
    page.update(cx, |p, cx| p.seen(true, cx));
    wait_for(cx, "song AllTime lifetime retried on seen(true)", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, _| {
        assert!(!p.has_river_problem());
        assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 14);
    });
}

#[gpui::test]
fn choosing_music_resets_list_expansion(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist = artist_what("Alder", Some(0x7d));
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(6, 40, 1)),
        reply("history.albums", rich_albums_json(6, 20, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Expanding Albums:
        reply("history.albums", rich_albums_json(20, 20, 1)),
        // Choosing Artist must reset expansion and request collapsed limit (6):
        reply("history.span:month", month_span_json(30, 10, "2018-03", 1)),
        reply("history.albums", rich_albums_json(6, 15, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.toggle_expand(ListKind::Albums, cx));
    wait_for(cx, "albums expanded", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.expanded.albums));

    let before = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_what(artist, false, cx));
    wait_for(cx, "artist loaded", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p.expanded),
        ExpandedLists::default()
    );
    let calls = asked.lock().unwrap();
    let album_call = calls[before..]
        .iter()
        .find(|(m, _)| m == "history.albums")
        .unwrap();
    assert_eq!(album_call.1["limit"], COLLAPSED_LIMIT);
}

#[gpui::test]
fn reconnect_keeps_subject_calendar_until_fresh_span_arrives(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist = artist_what("Alder", Some(0x7e));
    let replies1 = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply("history.span:month", month_span_json(40, 12, "2016-03", 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];
    let (rel_fresh, gate_fresh) = oneshot::channel();
    let replies2 = vec![
        reply("history.span:all-month", two_year_gap_span_json(2)),
        GatedReply {
            method: "history.span:month",
            outcome: Ok(month_span_json(77, 20, "2018-04", 2)),
            gate: Some(gate_fresh),
        },
        reply("history.albums", rich_albums_json(1, 1, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
    ];

    let (net1, _) = gated_hub(replies1, None);
    let (net2, _) = gated_hub(replies2, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net1))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
    wait_for(cx, "artist loaded", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.calendar().is_some()));

    link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net2))));
    wait_for(cx, "reconnected while fresh lifetime span gated", |cx| {
        page.read_with(cx, |p, _| {
            !p.all_river.is_reading() && p.subject_river.is_reading()
        })
    });
    page.read_with(cx, |p, _| {
        assert!(
            p.calendar().is_some(),
            "subject river must stay on screen across reconnect until fresh span arrives"
        );
        assert_eq!(p.subject_calendar.as_ref().unwrap().span.plays, 40);
    });

    let _ = rel_fresh.send(());
    wait_for(cx, "reconnected fresh lifetime span settled", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, _| {
        assert_eq!(p.subject_calendar.as_ref().unwrap().span.plays, 77);
        assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 77);
    });
}

#[gpui::test]
fn legend_click_attaches_artist_only_from_server_sent_artist_subject(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let artist_id = Id::from_bytes([0x81; 16]);
    let solo_rg = Id::from_bytes([0x82; 16]);
    let comp_rg = Id::from_bytes([0x83; 16]);
    let artist_sub = HistorySubject::artist_id(artist_id.into());
    let solo_sub = HistorySubject::Album {
        album: Some(ritornel_contract::AlbumRef::ReleaseGroup { id: solo_rg.into() }),
        artist_key: None,
        key: None,
    };
    let comp_sub = HistorySubject::Album {
        album: Some(ritornel_contract::AlbumRef::ReleaseGroup { id: comp_rg.into() }),
        artist_key: None,
        key: None,
    };
    let artist = artist_what("Alder", Some(0x81));
    let artist_albums = serde_json::to_value(HeardAlbums {
        albums: vec![
            HeardAlbum {
                artist_key: "alder".into(),
                key: "solo".into(),
                name: "Solo".into(),
                artist_name: "Alder".into(),
                release_group_id: Some(solo_rg.into()),
                subject: Some(solo_sub.clone()),
                artist_subject: Some(artist_sub.clone()),
                image_id: None,
                dominant_color: None,
                heard: Heard {
                    plays: 20,
                    days: Some(6),
                    ..Default::default()
                },
            },
            HeardAlbum {
                artist_key: "various".into(),
                key: "comp".into(),
                name: "Autumn Mix".into(),
                artist_name: "Various Artists".into(),
                release_group_id: Some(comp_rg.into()),
                subject: Some(comp_sub.clone()),
                artist_subject: None,
                image_id: None,
                dominant_color: None,
                heard: Heard {
                    plays: 10,
                    days: Some(4),
                    ..Default::default()
                },
            },
        ],
        total: 2,
        library_revision: 1,
    })
    .unwrap();

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Artist AllTime (populates cached albums with solo + compilation):
        reply("history.span:month", month_span_json(30, 10, "2018-03", 1)),
        reply("history.albums", artist_albums),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Click compilation in legend -> about has artistSubject: null:
        reply("history.span:month", {
            let mut v = month_span_json(10, 4, "2018-03", 1);
            v["about"] = serde_json::to_value(SubjectSummary {
                subject: Some(comp_sub.clone()),
                name: "Autumn Mix".into(),
                artist_name: Some("Various Artists".into()),
                artist_subject: None,
                album_name: None,
                album_subject: None,
                image_id: None,
                portrait: None,
                dominant_color: None,
            })
            .unwrap();
            v
        }),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Click solo album in legend -> about carries verified artistSubject:
        reply("history.span:month", {
            let mut v = month_span_json(20, 6, "2018-03", 1);
            v["about"] = serde_json::to_value(SubjectSummary {
                subject: Some(solo_sub.clone()),
                name: "Solo".into(),
                artist_name: Some("Alder".into()),
                artist_subject: Some(artist_sub.clone()),
                album_name: None,
                album_subject: None,
                image_id: None,
                portrait: None,
                dominant_color: None,
            })
            .unwrap();
            v
        }),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
    wait_for(cx, "artist loaded", |cx| is_idle(&page, cx));

    // Clicking compilation series must NOT attach Alder as parent crumb:
    let comp_series = SpanSeries {
        subject: Some(comp_sub),
        name: "Autumn Mix".into(),
        cohort_year: None,
        image_id: None,
        dominant_color: None,
        plays: 10,
    };
    page.update(cx, |p, cx| p.choose_legend_series(&comp_series, cx));
    wait_for(cx, "compilation loaded", |cx| is_idle(&page, cx));
    assert!(
        page.read_with(cx, |p, _| p.what.chosen().unwrap().artist.is_none()),
        "compilation album from legend must have no artist crumb"
    );

    // Return to artist (cached) and click solo album -> gets server-sent artistSubject:
    page.update(cx, |p, cx| p.choose_what(artist, false, cx));
    let solo_series = SpanSeries {
        subject: Some(solo_sub),
        name: "Solo".into(),
        cohort_year: None,
        image_id: None,
        dominant_color: None,
        plays: 20,
    };
    page.update(cx, |p, cx| p.choose_legend_series(&solo_series, cx));
    wait_for(cx, "solo album loaded", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .what
            .chosen()
            .unwrap()
            .artist
            .as_ref()
            .unwrap()
            .subject
            .clone()),
        artist_sub,
        "single-artist album from legend gets server-sent artistSubject"
    );
}

#[gpui::test]
fn restoring_subject_at_all_time_with_span_in_flight_waits_for_scroll_and_adopts_on_tab_return(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let artist = artist_what("Alder", Some(0x84));
    let (rel_month, gate_month) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Artist at AllTime: lists finish immediately while lifetime month span stays gated:
        GatedReply {
            method: "history.span:month",
            outcome: Ok(month_span_json(40, 12, "2018-03", 1)),
            gate: Some(gate_month),
        },
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));
    let before_artist = asked.lock().unwrap().len();

    let artist_sub = serde_json::to_value(artist.subject().unwrap()).unwrap();
    page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
    wait_for(cx, "artist lists done while month span gated", |cx| {
        asked.lock().unwrap().iter().any(|(m, p)| {
            m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == artist_sub
        }) && page.read_with(cx, |p, _| {
            !p.reading_lists.any_running() && p.reading_current_all_time_river()
        })
    });

    // Restore the same subject visit with saved scroll top while lifetime span is in flight:
    let visit = HistoryVisit {
        what: artist.clone(),
        when: HistoryWhen::AllTime,
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists::default(),
        top: 240.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&visit, cx));
    page.read_with(cx, |p, _| {
        let waiting = matches!(
            p.pending_scroll,
            Some(PendingScroll::WaitingForView { target, .. }) if (target - 240.).abs() < 0.5
        );
        assert!(
            waiting,
            "restored scroll must wait while subject lifetime span is still in flight"
        );
    });

    // Tab round trip while lifetime span is still in flight must adopt and re-read nothing:
    page.update(cx, |p, cx| p.seen(false, cx));
    page.update(cx, |p, cx| p.restore(&visit, cx));
    page.update(cx, |p, cx| p.seen(true, cx));
    page.read_with(cx, |p, _| {
        let waiting = matches!(
            p.pending_scroll,
            Some(PendingScroll::WaitingForView { target, .. }) if (target - 240.).abs() < 0.5
        );
        assert!(
            waiting,
            "tab return must still wait for in-flight subject lifetime span"
        );
        assert!(!p.reading_lists.any_running());
    });

    let _ = rel_month.send(());
    wait_for(cx, "adopted lifetime span settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert!(
            matches!(
                p.pending_scroll,
                Some(PendingScroll::ReadyToApply { target, .. }) if (target - 240.).abs() < 0.5
            ),
            "scroll must promote once lifetime span finishes"
        );
        assert!(
            p.find_cached(&artist, HistoryWhen::AllTime, p.lens)
                .is_some()
        );
    });

    let calls = asked.lock().unwrap();
    let after = &calls[before_artist..];
    let count = |m: &str| after.iter().filter(|(method, _)| method == m).count();
    assert_eq!(count("history.span"), 1);
    assert_eq!(count("history.albums"), 1);
    assert_eq!(count("history.songs"), 1);
}

#[gpui::test]
fn restored_uncached_song_draws_name_picture_color_and_crumbs_from_about(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let artist_id = Id::from_bytes([0x91; 16]);
    let album_id = Id::from_bytes([0x92; 16]);
    let song_id = Id::from_bytes([0x93; 16]);
    let cover_id = Id::from_bytes([0x94; 16]);
    let artist_sub = HistorySubject::artist_id(artist_id.into());
    let album_sub = HistorySubject::Album {
        album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
            id: album_id.into(),
        }),
        artist_key: None,
        key: None,
    };
    let song_sub = HistorySubject::song_recording(song_id.into());
    let song_color = DominantColor {
        hue: 170,
        saturation: 72,
    };
    let song_about = SubjectSummary {
        subject: Some(song_sub.clone()),
        name: "Harbor".into(),
        artist_name: Some("Alder".into()),
        artist_subject: Some(artist_sub.clone()),
        album_name: Some("Cairn".into()),
        album_subject: Some(album_sub.clone()),
        image_id: Some(cover_id.into()),
        portrait: None,
        dominant_color: Some(song_color),
    };
    let mut month_with_about = month_span_json(14, 6, "2018-03", 1);
    month_with_about["about"] = serde_json::to_value(&song_about).unwrap();
    let mut empty_day_with_about = span_json(0, 0, 1, serde_json::json!([]));
    empty_day_with_about["about"] = serde_json::to_value(&song_about).unwrap();

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(0, 0, 1)),
        reply("history.albums", rich_albums_json(0, 0, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Restore bare uncached song in Year(2016) where plays == 0 (resolves but empty):
        reply("history.span:month", month_with_about),
        reply("history.span:day", empty_day_with_about),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    let bare_song = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
        song_sub.clone(),
        String::new(),
        None,
        None,
    )));
    let visit = HistoryVisit {
        what: bare_song,
        when: HistoryWhen::Year(2016),
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists::default(),
        top: 0.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&visit, cx));
    wait_for(cx, "restored song settled", |cx| is_idle(&page, cx));

    page.read_with(cx, |p, _| {
        let chosen = p.what.chosen().unwrap();
        assert_eq!(chosen.name, "Harbor");
        assert_eq!(chosen.image_id, Some(cover_id.into()));
        assert_eq!(chosen.dominant_color, Some(song_color));
        assert_eq!(chosen.artist.as_ref().unwrap().name, "Alder");
        assert_eq!(chosen.artist.as_ref().unwrap().subject, artist_sub);
        assert_eq!(chosen.album.as_ref().unwrap().name, "Cairn");
        assert_eq!(chosen.album.as_ref().unwrap().subject, album_sub);
        // Empty-period span stays ready with 0 plays (not treated as NotFound):
        assert_eq!(p.view.as_ref().unwrap().span_ready().unwrap().plays, 0);

        // Song river palette uses the song's own cover colour from `about`,
        // not the app accent fallback:
        let accent = gpui::rgb(0xd45b28);
        let bg = gpui::rgb(0x141414);
        let with_song_color =
            RiverPalette::for_subject(chosen.dominant_color, &[], accent, bg, true);
        let accent_fallback = RiverPalette::for_subject(None, &[], accent, bg, true);
        assert_ne!(
            with_song_color.bands[0], accent_fallback.bands[0],
            "song river must use about.dominantColor instead of accent fallback"
        );
    });
}

#[test]
fn song_album_artist_subject_carries_artist_only_when_verified() {
    let artist_id = Id::from_bytes([0x95; 16]);
    let solo_rg = Id::from_bytes([0x96; 16]);
    let comp_rg = Id::from_bytes([0x97; 16]);
    let rec_id = Id::from_bytes([0x98; 16]);
    let artist_sub = HistorySubject::artist_id(artist_id.into());
    let solo_sub = HistorySubject::Album {
        album: Some(ritornel_contract::AlbumRef::ReleaseGroup { id: solo_rg.into() }),
        artist_key: None,
        key: None,
    };
    let comp_sub = HistorySubject::Album {
        album: Some(ritornel_contract::AlbumRef::ReleaseGroup { id: comp_rg.into() }),
        artist_key: None,
        key: None,
    };

    let solo_song = HeardSong {
        subject: HistorySubject::song_recording(rec_id.into()),
        artist_subject: Some(artist_sub.clone()),
        title: "Harbor".into(),
        artist_name: "Alder".into(),
        image_id: None,
        dominant_color: None,
        albums: vec![ritornel_contract::SongAlbum {
            subject: solo_sub,
            artist_subject: Some(artist_sub.clone()),
            artist_name: Some("Alder".into()),
            name: "Cairn".into(),
            image_id: None,
            dominant_color: None,
            plays: 10,
        }],
        album_count: None,
        heard: Heard {
            plays: 10,
            days: Some(4),
            ..Default::default()
        },
    };
    let solo_chosen = ChosenMusic::from_song(&solo_song, None);
    assert_eq!(
        solo_chosen
            .album
            .as_ref()
            .unwrap()
            .artist
            .as_ref()
            .unwrap()
            .subject,
        artist_sub,
        "verified SongAlbum.artistSubject carries artist crumb"
    );

    let comp_song = HeardSong {
        albums: vec![ritornel_contract::SongAlbum {
            subject: comp_sub,
            artist_subject: None,
            artist_name: None,
            name: "Various Mix".into(),
            image_id: None,
            dominant_color: None,
            plays: 5,
        }],
        ..solo_song.clone()
    };
    let comp_chosen = ChosenMusic::from_song(&comp_song, None);
    assert!(
        comp_chosen.album.as_ref().unwrap().artist.is_none(),
        "compilation SongAlbum without artistSubject carries no artist crumb"
    );

    let host_artist_id = Id::from_bytes([0x99; 16]);
    let host_artist_sub = HistorySubject::artist_id(host_artist_id.into());
    let guest_album_rg = Id::from_bytes([0x9a; 16]);
    let guest_album_sub = HistorySubject::Album {
        album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
            id: guest_album_rg.into(),
        }),
        artist_key: None,
        key: None,
    };
    let guest_song = HeardSong {
        albums: vec![ritornel_contract::SongAlbum {
            subject: guest_album_sub,
            artist_subject: Some(host_artist_sub.clone()),
            artist_name: Some("Host Artist".into()),
            name: "Host Album".into(),
            image_id: None,
            dominant_color: None,
            plays: 4,
        }],
        ..solo_song
    };
    let guest_chosen = ChosenMusic::from_song(&guest_song, None);
    let guest_album_artist = guest_chosen
        .album
        .as_ref()
        .unwrap()
        .artist
        .as_ref()
        .unwrap();
    assert_eq!(
        guest_album_artist.subject, host_artist_sub,
        "guest track's album crumb must carry SongAlbum.artistSubject, not the song's artist"
    );
    assert_ne!(guest_album_artist.subject, artist_sub);
    assert_eq!(
        guest_album_artist.name, "Host Artist",
        "SongAlbum.artistName supplies the album artist's display name immediately"
    );
}

#[test]
fn with_about_preserves_navigated_album_crumb_and_known_artwork() {
    let artist_sub = HistorySubject::artist_id(Id::from_bytes([0xa1; 16]).into());
    let nav_album_sub = HistorySubject::Album {
        album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
            id: Id::from_bytes([0xa2; 16]).into(),
        }),
        artist_key: None,
        key: None,
    };
    let primary_album_sub = HistorySubject::Album {
        album: Some(ritornel_contract::AlbumRef::ReleaseGroup {
            id: Id::from_bytes([0xa3; 16]).into(),
        }),
        artist_key: None,
        key: None,
    };
    let song_sub = HistorySubject::song_recording(Id::from_bytes([0xa4; 16]).into());
    let row_img = ImageId::from(Id::from_bytes([0xa5; 16]));
    let new_img = ImageId::from(Id::from_bytes([0xa6; 16]));
    let row_color = DominantColor {
        hue: 210,
        saturation: 64,
    };
    let new_color = DominantColor {
        hue: 45,
        saturation: 80,
    };

    let navigated_album = ChosenMusic::new(
        nav_album_sub.clone(),
        "Live Edition".into(),
        Some(row_img),
        Some(row_color),
    );
    let song = HeardSong {
        subject: song_sub.clone(),
        artist_subject: Some(artist_sub.clone()),
        title: "Harbor".into(),
        artist_name: "Alder".into(),
        image_id: Some(row_img),
        dominant_color: Some(row_color),
        albums: vec![ritornel_contract::SongAlbum {
            subject: primary_album_sub.clone(),
            artist_subject: Some(artist_sub.clone()),
            artist_name: Some("Alder".into()),
            name: "Cairn".into(),
            image_id: None,
            dominant_color: None,
            plays: 12,
        }],
        album_count: None,
        heard: Heard {
            plays: 12,
            days: Some(4),
            ..Default::default()
        },
    };
    let chosen = ChosenMusic::from_song(&song, Some(&navigated_album));
    assert_eq!(chosen.album.as_ref().unwrap().subject, nav_album_sub);

    let about_no_art = SubjectSummary {
        subject: Some(song_sub.clone()),
        name: "Harbor".into(),
        artist_name: Some("Alder".into()),
        artist_subject: Some(artist_sub.clone()),
        album_name: Some("Cairn".into()),
        album_subject: Some(primary_album_sub.clone()),
        image_id: None,
        portrait: None,
        dominant_color: None,
    };
    let kept = chosen.with_about(&about_no_art);
    assert_eq!(
        kept.album.as_ref().unwrap().subject,
        nav_album_sub,
        "about's primary album must not overwrite the album crumb navigated from"
    );
    assert_eq!(kept.album.as_ref().unwrap().name, "Live Edition");
    assert_eq!(kept.image_id, Some(row_img));
    assert_eq!(kept.dominant_color, Some(row_color));

    let about_same_img_unmeasured = SubjectSummary {
        image_id: Some(row_img),
        dominant_color: None,
        ..about_no_art.clone()
    };
    let kept_color = chosen.with_about(&about_same_img_unmeasured);
    assert_eq!(kept_color.image_id, Some(row_img));
    assert_eq!(kept_color.dominant_color, Some(row_color));

    let about_new_art_no_color = SubjectSummary {
        image_id: Some(new_img),
        dominant_color: None,
        ..about_no_art.clone()
    };
    let cleared_color = chosen.with_about(&about_new_art_no_color);
    assert_eq!(cleared_color.image_id, Some(new_img));
    assert_eq!(
        cleared_color.dominant_color, None,
        "replacing the image with a different unmeasured image must not keep the old colour"
    );

    let about_new_art = SubjectSummary {
        image_id: Some(new_img),
        dominant_color: Some(new_color),
        ..about_no_art
    };
    let updated = chosen.with_about(&about_new_art);
    assert_eq!(updated.image_id, Some(new_img));
    assert_eq!(updated.dominant_color, Some(new_color));
}

#[gpui::test]
fn what_equality_ignores_name_and_restore_applies_cached_about(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist_sub = HistorySubject::artist_id(Id::from_bytes([0xb1; 16]).into());
    let cover_id = ImageId::from(Id::from_bytes([0xb2; 16]));
    let color = DominantColor {
        hue: 120,
        saturation: 60,
    };
    let bare = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
        artist_sub.clone(),
        String::new(),
        None,
        None,
    )));
    let named = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
        artist_sub.clone(),
        "Alder".into(),
        Some(cover_id),
        Some(color),
    )));
    assert_eq!(bare, named, "HistoryWhat equality must ignore name/about");
    assert!(
        HistoryVisit {
            what: bare.clone(),
            ..Default::default()
        }
        .same_position(&HistoryVisit {
            what: named.clone(),
            ..Default::default()
        })
    );

    let about = SubjectSummary {
        subject: Some(artist_sub.clone()),
        name: "Alder".into(),
        artist_name: None,
        artist_subject: None,
        album_name: None,
        album_subject: None,
        image_id: Some(cover_id),
        portrait: Some(true),
        dominant_color: Some(color),
    };
    let mut month_with_about = month_span_json(20, 8, "2018-03", 1);
    month_with_about["about"] = serde_json::to_value(&about).unwrap();

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(0, 0, 1)),
        reply("history.albums", rich_albums_json(0, 0, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // First visit to bare artist at AllTime populates cache and subject_spans with `about`:
        reply("history.span:month", month_with_about),
        reply("history.albums", rich_albums_json(0, 0, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, seen) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    let visits: Rc<std::cell::RefCell<Vec<HistoryEvent>>> = Rc::default();
    let visits_seen = Rc::clone(&visits);
    let _sub = cx.update(|cx| {
        cx.subscribe(&page, move |_, event: &HistoryEvent, _| {
            visits_seen.borrow_mut().push(event.clone());
        })
    });
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    // Open bare subject; `about` enriches name, artwork, and colour.
    page.update(cx, |p, cx| p.choose_what(bare.clone(), false, cx));
    wait_for(cx, "bare subject settled", |cx| is_idle(&page, cx));
    assert_eq!(visits.borrow().len(), 1);
    page.read_with(cx, |p, _| {
        let chosen = p.what.chosen().unwrap();
        assert_eq!(chosen.name, "Alder");
        assert_eq!(chosen.image_id, Some(cover_id));
        assert_eq!(chosen.dominant_color, Some(color));
    });

    // Choosing the same subject again (named or bare) is one position: no second Visit event.
    visits.borrow_mut().clear();
    page.update(cx, |p, cx| p.choose_what(named.clone(), false, cx));
    page.update(cx, |p, cx| p.choose_what(bare.clone(), false, cx));
    assert!(
        visits.borrow().is_empty(),
        "same subject with or without about must not push a second Back entry"
    );

    // Move to All music, then restore the bare visit: hits cache (0 RPCs)
    // and applies cached `about`.
    page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
    wait_for(cx, "back to all music", |cx| is_idle(&page, cx));
    let calls_before_restore = seen.lock().unwrap().len();
    let bare_visit = HistoryVisit {
        what: bare,
        when: HistoryWhen::AllTime,
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists::default(),
        top: 0.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&bare_visit, cx));
    assert_eq!(
        seen.lock().unwrap().len(),
        calls_before_restore,
        "restoring bare visit for cached subject must reuse same cache key with zero RPCs"
    );
    page.read_with(cx, |p, _| {
        let chosen = p.what.chosen().unwrap();
        assert_eq!(chosen.name, "Alder");
        assert_eq!(chosen.image_id, Some(cover_id));
        assert_eq!(chosen.dominant_color, Some(color));
    });
}

fn ym(year: i32, month: u32) -> HistoryWhen {
    HistoryWhen::month(year, month).unwrap()
}

#[gpui::test]
fn subject_metadata_reload_updates_chip_picture_and_color_in_place(cx: &mut gpui::TestAppContext) {
    use std::collections::HashMap;

    cx.executor().allow_parking();
    let img_late = Id::from_bytes([0xc1; 16]);
    let late_color = ritornel_contract::DominantColor {
        hue: 165,
        saturation: 68,
    };
    let (art_addr, _) = art_server(HashMap::from([(
        img_late,
        ArtReply::Ok(test_jpeg([30, 170, 140])),
    )]));
    let artist_sub = HistorySubject::Artist {
        artist_id: None,
        key: Some("artist-0".into()),
    };
    let history_only_artist = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
        artist_sub.clone(),
        "Artist 0".into(),
        None,
        None,
    )));

    let mut span_v2 = month_span_json(20, 8, "2018-03", 2);
    span_v2["about"] = serde_json::to_value(SubjectSummary {
        subject: Some(artist_sub.clone()),
        name: "Artist 0".into(),
        artist_name: None,
        artist_subject: None,
        album_name: None,
        album_subject: None,
        image_id: Some(img_late.into()),
        portrait: Some(true),
        dominant_color: Some(late_color),
    })
    .unwrap();

    let replies = vec![
        // Initial All music (rev 1):
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(0, 0, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Open history-only artist (rev 1, no picture or colour yet):
        reply("history.span:month", month_span_json(20, 8, "2018-03", 1)),
        reply("history.albums", rich_albums_json(0, 0, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Metadata reload (rev 2): server now returns image_id + dominant_color in `about`:
        reply("history.span:all-month", two_year_gap_span_json(2)),
        reply("history.span:month", span_v2),
        reply("history.albums", rich_albums_json(0, 0, 2)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let net = net.with_art(art_addr, vec![THUMB_PX]);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all music rev 1", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| {
        p.choose_what(history_only_artist.clone(), false, cx)
    });
    wait_for(cx, "history-only artist rev 1", |cx| is_idle(&page, cx));
    cx.refresh().unwrap();
    let chip_before = cx.debug_bounds("history-music-chip").unwrap();
    page.read_with(cx, |p, _| {
        let chosen = p.what.chosen().unwrap();
        assert_eq!(chosen.image_id, None);
        assert_eq!(chosen.dominant_color, None);
    });

    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 2,
            changed: vec![LibraryChange::Metadata],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "metadata reload rev 2", |cx| {
        is_idle(&page, cx) && read_at(&page, cx) == 2
    });
    cx.refresh().unwrap();
    wait_for(cx, "chip picture decoded in place", |cx| {
        page.read_with(cx, |p, _| p.thumbs.contains(img_late, THUMB_PX))
    });
    cx.refresh().unwrap();

    let chip_after = cx.debug_bounds("history-music-chip").unwrap();
    assert_eq!(chip_after.size, chip_before.size);
    page.read_with(cx, |p, _| {
        let chosen = p.what.chosen().unwrap();
        assert_eq!(chosen.subject, artist_sub);
        assert_eq!(chosen.image_id, Some(img_late.into()));
        assert_eq!(chosen.dominant_color, Some(late_color));
        assert!(p.thumbs.is_protected(img_late));
    });
}

#[gpui::test]
fn month_opens_with_daily_span_leap_february_cache_and_stepping_across_gaps(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty_lists_replies = || {
        vec![
            reply(
                "history.artists",
                serde_json::json!({ "artists": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply(
                "history.albums",
                serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 }),
            ),
            reply(
                "history.songs",
                serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
            ),
        ]
    };
    let mut replies = vec![reply("history.span:all-month", two_year_gap_span_json(1))];
    replies.extend(empty_lists_replies());
    // 2016-03, 2018-03, 2024-02 (leap), 2023-02 (non-leap):
    for (plays, days, period, prev, next) in [
        (10, 4, "2016-03-04", None, Some("2018-03-10")),
        (25, 7, "2018-03-10", Some("2016-03-04"), None),
        (8, 2, "2024-02-29", None, None),
        (6, 2, "2023-02-28", None, None),
    ] {
        let bucket = serde_json::json!([{
            "period": period, "plays": plays, "days": 1, "layers": []
        }]);
        let mut month_span = span_json(plays, days, 1, bucket.clone());
        if let Some(p) = prev {
            month_span["previousDate"] = serde_json::json!(p);
        }
        if let Some(n) = next {
            month_span["nextDate"] = serde_json::json!(n);
        }
        replies.push(reply("history.span:day_hour:month", month_span));
        replies.push(reply(
            "history.span:day:year",
            span_json(plays, days, 1, bucket),
        ));
        replies.extend(empty_lists_replies());
    }

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    // Open first active month 2016-03.
    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(cx, "2016-03 loaded", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.step_target(-1), None, "disabled at first active month");
        assert_eq!(
            p.step_target(1),
            Some(ym(2018, 3)),
            "steps across silent 2017 and year boundary"
        );
        assert!(
            p.find_cached(&HistoryWhat::All, ym(2016, 3), p.lens)
                .is_some()
        );
    });

    // Step forward -> 2018-03 (last active month).
    page.update(cx, |p, cx| p.step_when(1, cx));
    wait_for(cx, "2018-03 loaded", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.when, ym(2018, 3));
        assert_eq!(p.step_target(1), None, "disabled at last active month");
        assert_eq!(p.step_target(-1), Some(ym(2016, 3)));
    });

    // Step back -> hits both view cache and year_spans cache for 2016-03 without extra RPCs.
    let before_cached = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.step_when(-1, cx));
    assert_eq!(asked.lock().unwrap().len(), before_cached);
    assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 3));

    // Leap vs non-leap February send exact end-of-month bounds.
    page.update(cx, |p, cx| p.choose_when(ym(2024, 2), cx));
    wait_for(cx, "2024-02 loaded", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.choose_when(ym(2023, 2), cx));
    wait_for(cx, "2023-02 loaded", |cx| is_idle(&page, cx));

    let calls = asked.lock().unwrap();
    let spans: Vec<&Value> = calls
        .iter()
        .filter(|(m, _)| m == "history.span")
        .map(|(_, p)| p)
        .collect();
    assert!(spans.iter().any(|p| p["by"] == "day_hour"
        && p["layers"] == "artist_first_played_year"
        && p["scope"]["fromDate"] == "2016-03-01"
        && p["scope"]["toDate"] == "2016-03-31"));
    assert!(spans.iter().any(|p| p["by"] == "day_hour"
        && p["layers"] == "artist_first_played_year"
        && p["scope"]["fromDate"] == "2024-02-01"
        && p["scope"]["toDate"] == "2024-02-29"));
    assert!(spans.iter().any(|p| p["by"] == "day_hour"
        && p["layers"] == "artist_first_played_year"
        && p["scope"]["fromDate"] == "2023-02-01"
        && p["scope"]["toDate"] == "2023-02-28"));
}

#[gpui::test]
fn changing_month_while_reads_in_flight_drops_stale_answers(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_span, gate_span) = oneshot::channel();
    let (rel_year, gate_year) = oneshot::channel();
    let (rel_artists, gate_artists) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // 2016-03 gated:
        GatedReply {
            method: "history.span:day_hour:month",
            outcome: Ok(span_json(10, 4, 1, serde_json::json!([]))),
            gate: Some(gate_span),
        },
        GatedReply {
            method: "history.span:day:year",
            outcome: Ok(span_json(10, 4, 1, serde_json::json!([]))),
            gate: Some(gate_year),
        },
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(2, 2, 1)),
            gate: Some(gate_artists),
        },
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // 2018-03 immediate:
        reply(
            "history.span:day_hour:month",
            span_json(25, 7, 1, serde_json::json!([])),
        ),
        reply(
            "history.span:day:year",
            span_json(25, 7, 1, serde_json::json!([])),
        ),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(cx, "2016-03 gated reads received", |_| {
        let calls = asked.lock().unwrap();
        calls
            .iter()
            .any(|(m, p)| m == "history.span" && p["scope"]["fromDate"] == "2016-03-01")
            && calls
                .iter()
                .any(|(m, p)| m == "history.span" && p["scope"]["fromDate"] == "2016-01-01")
            && calls
                .iter()
                .any(|(m, p)| m == "history.artists" && p["scope"]["fromDate"] == "2016-03-01")
    });

    page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
    wait_for(cx, "2018-03 loaded", |cx| is_idle(&page, cx));

    // Release stale 2016-03 and 2016-year replies after 2018-03 settled.
    let _ = rel_span.send(());
    let _ = rel_year.send(());
    let _ = rel_artists.send(());
    cx.run_until_parked();

    page.read_with(cx, |p, _| {
        assert_eq!(p.when, ym(2018, 3));
        assert_eq!(
            p.view
                .as_deref()
                .and_then(|v| v.span_ready())
                .map(|s| s.plays),
            Some(25)
        );
        assert!(
            p.find_cached(&HistoryWhat::All, ym(2016, 3), p.lens)
                .is_none(),
            "stale month answers must never enter cache"
        );
        assert!(
            p.find_year_span(&HistoryWhat::All, 2016).is_none(),
            "stale parent-year span must never enter year_spans cache"
        );
    });
}

#[gpui::test]
fn month_with_subject_adopts_lifetime_span_and_widens_step_by_step_from_finder(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let artist = artist_what("Alder", Some(0x84));
    let song_in_year = song_what("Moss", 0x10);
    let song_all_time = song_what("Fern", 0x11);
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let (rel_song_year_month, gate_song_year_month) = oneshot::channel();
    let (rel_song_all_year, gate_song_all_year) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open 2018-03 for All music:
        reply(
            "history.span:day_hour:month",
            span_json(25, 7, 1, serde_json::json!([])),
        ),
        reply(
            "history.span:day:year",
            span_json(25, 7, 1, serde_json::json!([])),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Choose Artist at 2018-03 (non-finder): lifetime span has 2016-03 & 2018-03;
        // 2018-03 daily span has 0 plays (kept when not widened):
        reply(
            "history.span:month",
            serde_json::json!({
                "plays": 12, "days": 4, "undated": 0, "todayDate": "2026-12-20",
                "buckets": [
                    { "period": "2016-03", "plays": 5, "days": 2, "layers": [] },
                    { "period": "2018-03", "plays": 7, "days": 2, "layers": [] }
                ],
                "series": [], "libraryRevision": 1
            }),
        ),
        reply("history.span:day_hour:month", {
            let mut v = empty_span_json();
            v["previousDate"] = serde_json::json!("2016-03-04");
            v
        }),
        reply(
            "history.span:day:year",
            span_json(7, 2, 1, serde_json::json!([])),
        ),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Step to 2016-03 for Artist -> lifetime span reused, daily month + year + lists read:
        reply(
            "history.span:day_hour:month",
            span_json(5, 2, 1, serde_json::json!([])),
        ),
        reply(
            "history.span:day:year",
            span_json(5, 2, 1, serde_json::json!([])),
        ),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Finder pick of song_in_year at 2018-11: year span lands first (4 plays), then
        // month (0 plays) widens Month -> Year(2018) reusing cached year span:
        reply("history.span:month", month_span_json(4, 2, "2018-03", 1)),
        reply(
            "history.span:day:year",
            span_json(4, 2, 1, serde_json::json!([])),
        ),
        GatedReply {
            method: "history.span:day_hour:month",
            outcome: Ok(empty_span_json()),
            gate: Some(gate_song_year_month),
        },
        // Finder pick of song_all_time at 2016-11: year_river gated while month (0 plays)
        // widens to Year(2016) -> adopts gated year_river (0 plays) -> widens to AllTime(9):
        reply("history.span:month", month_span_json(9, 3, "2018-03", 1)),
        reply("history.span:day_hour:month", empty_span_json()),
        GatedReply {
            method: "history.span:day:year",
            outcome: Ok(empty_span_json()),
            gate: Some(gate_song_all_year),
        },
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
    wait_for(cx, "2018-03 all", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
    wait_for(cx, "artist 2018-03", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.when, ym(2018, 3));
        assert_eq!(p.step_target(-1), Some(ym(2016, 3)));
        assert_eq!(p.step_target(1), None);
    });

    let artist_sub = serde_json::to_value(artist.subject().unwrap()).unwrap();
    let before_step = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| {
            m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == artist_sub
        })
        .count();
    assert_eq!(before_step, 1);

    // Step artist back to 2016-03: lifetime span reused!
    page.update(cx, |p, cx| p.step_when(-1, cx));
    wait_for(cx, "artist 2016-03", |cx| is_idle(&page, cx));
    let after_step = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| {
            m == "history.span" && p["by"] == "month" && p["scope"]["subject"] == artist_sub
        })
        .count();
    assert_eq!(after_step, 1, "stepping months must reuse lifetime span");

    // Finder pick at 2018-11 widens ONE step (Month -> Year) and stops when Year has plays.
    page.update(cx, |p, _| p.when = ym(2018, 11));
    page.update(cx, |p, cx| p.choose_what(song_in_year.clone(), true, cx));
    wait_for(cx, "song_in_year 2018 year_span settled", |cx| {
        page.read_with(cx, |p, _| p.find_year_span(&song_in_year, 2018).is_some())
    });
    let _ = rel_song_year_month.send(());
    wait_for(cx, "widened to 2018", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2018));

    // Finder pick at 2016-11 widens Month -> Year (adopting gated year_river) -> AllTime.
    page.update(cx, |p, _| p.when = ym(2016, 11));
    page.update(cx, |p, cx| p.choose_what(song_all_time.clone(), true, cx));
    wait_for(cx, "widened to Year(2016) adopting year_river", |cx| {
        page.read_with(cx, |p, _| {
            p.when == HistoryWhen::Year(2016) && p.year_river.is_reading()
        })
    });
    let _ = rel_song_all_year.send(());
    wait_for(cx, "widened to AllTime", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);
}

#[gpui::test]
fn month_renders_strip_and_non_clickable_days_while_months_and_closed_slots_open(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    // 2016 has active March and November, silent January.
    let all_2016 = serde_json::json!({
        "plays": 24,
        "days": 4,
        "undated": 0,
        "todayDate": "2016-12-31",
        "series": [{ "name": "2016", "cohortYear": 2016, "plays": 24 }],
        "buckets": [
            {
                "period": "2016-03", "plays": 10, "days": 2,
                "layers": [{ "series": 0, "plays": 10 }],
            },
            {
                "period": "2016-11", "plays": 14, "days": 2,
                "layers": [{ "series": 0, "plays": 14 }],
            },
        ],
        "libraryRevision": 1,
    });
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        reply("history.span:all-month", all_2016),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Year(2016) daily span with March + November buckets:
        reply(
            "history.span:day:year",
            span_json(
                24,
                3,
                1,
                serde_json::json!([
                    { "period": "2016-03-04", "plays": 6, "days": 1, "layers": [] },
                    { "period": "2016-03-19", "plays": 4, "days": 1, "layers": [] },
                    { "period": "2016-11-08", "plays": 14, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Month(2016, 3) daily span (parent year span already cached from Year(2016)):
        reply(
            "history.span:day_hour:month",
            span_json(
                10,
                2,
                1,
                serde_json::json!([
                    { "period": "2016-03-04", "plays": 6, "days": 1, "layers": [] },
                    { "period": "2016-03-19", "plays": 4, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Month(2016, 11) daily span (parent year span still cached):
        reply(
            "history.span:day_hour:month",
            span_json(
                14,
                1,
                1,
                serde_json::json!([
                    { "period": "2016-11-08", "plays": 14, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(900.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    // Open Year(2016) and click the March row in the Months list.
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "year 2016", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let mar_row = cx.debug_bounds("history-month-2016-03").unwrap();
    cx.simulate_click(mar_row.center(), gpui::Modifiers::none());
    wait_for(cx, "month 2016-03", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 3));
    assert!(cx.refresh().is_ok());

    let day_cell_1 = cx.debug_bounds("history-strip-day-1").unwrap();
    let day_cell_4 = cx.debug_bounds("history-strip-day-4").unwrap();
    let day_row_4 = cx.debug_bounds("history-day-2016-03-04").unwrap();
    let year_crumb = cx.debug_bounds("history-time-year-crumb").unwrap();
    let nov_slot = cx.debug_bounds("history-strip-month-2016-11").unwrap();
    let jan_slot = cx.debug_bounds("history-strip-month-2016-01").unwrap();
    assert!(cx.debug_bounds("history-month-strip").is_some());

    // Focus-order check: walk the entire keyboard focus cycle and verify
    // focus rings visit clickable controls (year crumb, active closed month,
    // active day cell, active Days row) and NEVER land on silent day cells
    // or silent closed months.
    let ring = gpui::Hsla::from(theme::focus_ring());
    let mut saw_year_crumb = false;
    let mut saw_nov_slot = false;
    let mut saw_day_cell_4 = false;
    let mut saw_day_row_4 = false;
    let mut unique_stops = Vec::new();
    cx.simulate_keystrokes("tab");
    for _ in 0..24 {
        let (focused, scale, ring_boxes) = cx.update(|window, cx| {
            window.focus_next(cx);
            window.draw(cx).clear(cx);
            let boxes: Vec<Bounds<gpui::ScaledPixels>> = window
                .rendered_scene()
                .shadows
                .iter()
                .filter(|s| s.color == ring)
                .map(|s| s.bounds)
                .collect();
            (window.focused(cx), window.scale_factor(), boxes)
        });
        if let Some(f) = focused
            && !unique_stops.contains(&f)
        {
            unique_stops.push(f);
        }
        for b in ring_boxes {
            let c = b.center();
            if year_crumb.scale(scale).contains(&c) {
                saw_year_crumb = true;
            }
            if nov_slot.scale(scale).contains(&c) {
                saw_nov_slot = true;
            }
            if day_cell_4.scale(scale).contains(&c) {
                saw_day_cell_4 = true;
            }
            if day_row_4.scale(scale).contains(&c) {
                saw_day_row_4 = true;
            }
            assert!(
                !day_cell_1.scale(scale).contains(&c),
                "silent strip day cells must not enter focus order (ring at {b:?})"
            );
            assert!(
                !jan_slot.scale(scale).contains(&c),
                "silent closed month must not enter focus order (ring at {b:?})"
            );
        }
    }
    assert!(saw_year_crumb, "Tab must reach the year crumb button");
    assert!(saw_nov_slot, "Tab must reach active closed month November");
    assert!(saw_day_cell_4, "Tab must reach active strip day cell 4");
    assert!(saw_day_row_4, "Tab must reach active Days row 2016-03-04");
    assert!(
        unique_stops.len() <= 14,
        "focus ring must contain only the real interactive controls (got {})",
        unique_stops.len()
    );

    // Clicking silent strip day 1 (0 plays) must NOT change `when`.
    cx.simulate_click(day_cell_1.center(), gpui::Modifiers::none());
    assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 3));

    // Clicking silent closed month Jan (0 plays) must NOT change `when`.
    cx.simulate_click(jan_slot.center(), gpui::Modifiers::none());
    assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 3));

    // Clicking active closed month Nov opens Month(2016, 11).
    cx.simulate_click(nov_slot.center(), gpui::Modifiers::none());
    wait_for(cx, "month 2016-11", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 11));
    assert!(cx.refresh().is_ok());

    // Narrow width (< 960) hides closed months and keeps opened month strip cleanly.
    cx.simulate_window_resize(cx.window_handle(), size(px(500.), px(800.)));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-month-open-strip").is_some());
    assert!(cx.debug_bounds("history-strip-month-2016-03").is_none());

    // Clicking year crumb in time chip returns to Year(2016) (cached).
    let crumb = cx.debug_bounds("history-time-year-crumb").unwrap();
    cx.simulate_click(crumb.center(), gpui::Modifiers::none());
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2016));
}

#[gpui::test]
fn older_hub_drops_month_to_all_time_and_rejects_opening_month(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (net, _) = gated_hub(
        Vec::new(),
        Some(descriptor_with_contract(ServerRole::Hub, 19, None)),
    );
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    let synced = Rc::new(std::cell::RefCell::new(Vec::<HistoryWhen>::new()));
    let synced_out = Rc::clone(&synced);
    let _sub = cx.update(|cx| {
        cx.subscribe(&page, move |_, event, _| {
            if let HistoryEvent::Sync(v) = event {
                synced_out.borrow_mut().push(v.when);
            }
        })
    });
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "v19 river", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);

    let visit = HistoryVisit {
        what: HistoryWhat::All,
        when: ym(2016, 3),
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists::default(),
        top: 0.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&visit, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);
    assert_eq!(synced.borrow().as_slice(), &[HistoryWhen::AllTime]);
}

#[gpui::test]
fn month_visit_restores_scroll_and_recovers_on_reconnect(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let (net1, _) = gated_hub(
        vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply(
                "history.span:day_hour:month",
                span_json(10, 4, 1, serde_json::json!([])),
            ),
            reply(
                "history.span:day:year",
                span_json(10, 4, 1, serde_json::json!([])),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ],
        None,
    );
    let (net2, _) = gated_hub(
        vec![
            reply("history.span:all-month", two_year_gap_span_json(2)),
            reply(
                "history.span:day_hour:month",
                span_json(15, 5, 2, serde_json::json!([])),
            ),
            reply(
                "history.span:day:year",
                span_json(15, 5, 2, serde_json::json!([])),
            ),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ],
        None,
    );
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    let visit = HistoryVisit {
        what: HistoryWhat::All,
        when: ym(2016, 3),
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists::default(),
        top: 180.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&visit, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net1))));
    wait_for(cx, "restored month loaded", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.when, ym(2016, 3));
        assert!(matches!(
            p.pending_scroll,
            Some(PendingScroll::ReadyToApply { target, .. }) if (target - 180.).abs() < 0.5
        ));
        assert_eq!(
            p.view
                .as_deref()
                .and_then(|v| v.span_ready())
                .map(|s| s.plays),
            Some(10)
        );
    });

    // Disconnect and reconnect reloads Month(2016, 3) cleanly.
    link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net2))));
    wait_for(cx, "reconnected month loaded", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(p.when, ym(2016, 3));
        assert_eq!(
            p.view
                .as_deref()
                .and_then(|v| v.span_ready())
                .map(|s| s.plays),
            Some(15)
        );
    });
}

#[gpui::test]
fn month_strip_geometry_is_route_independent_adopts_year_span_and_isolates_year_and_subject(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let artist = artist_what("Alder", Some(0x88));

    // 2016 All: March peak is 10, November peak is 40 (so year max_day_plays = 40).
    let span_2016_mar = span_json(
        10,
        1,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] }
        ]),
    );
    let span_2016_nov = span_json(
        40,
        1,
        1,
        serde_json::json!([
            { "period": "2016-11-08", "plays": 40, "days": 1, "layers": [] }
        ]),
    );
    let span_2016_year = span_json(
        50,
        2,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] },
            { "period": "2016-11-08", "plays": 40, "days": 1, "layers": [] }
        ]),
    );
    // 2018 All: March peak is 5, June peak is 20 (distinct year max = 20, NOT 40).
    let span_2018_mar = span_json(
        5,
        1,
        1,
        serde_json::json!([
            { "period": "2018-03-02", "plays": 5, "days": 1, "layers": [] }
        ]),
    );
    let span_2018_year = span_json(
        25,
        2,
        1,
        serde_json::json!([
            { "period": "2018-03-02", "plays": 5, "days": 1, "layers": [] },
            { "period": "2018-06-12", "plays": 20, "days": 1, "layers": [] }
        ]),
    );
    // 2016 Artist: March peak is 3, September peak is 15 (distinct subject max = 15, NOT 40).
    let span_artist_2016_mar = span_json(
        3,
        1,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 3, "days": 1, "layers": [] }
        ]),
    );
    let span_artist_2016_year = span_json(
        18,
        2,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 3, "days": 1, "layers": [] },
            { "period": "2016-09-09", "plays": 15, "days": 1, "layers": [] }
        ]),
    );

    let geometry_of = |page: &Entity<HistoryPage>, cx: &gpui::TestAppContext| {
        page.read_with(cx, |p, _| {
            let HistoryWhen::Month(year, month) = p.when else {
                unreachable!("expected Month, got {:?}", p.when);
            };
            let span = p.view.as_deref().unwrap().span_ready().unwrap();
            let year_span = p.find_year_span(&p.what, year).unwrap();
            let layers = p.calendar().map_or(&[][..], |c| c.layers.as_slice());
            let cohorts = p.calendar().map_or(&[][..], |c| c.cohort_years.as_slice());
            views::month_strip_geometry(year, month, span, &year_span, layers, cohorts)
        })
    };

    // Route A: arrive at Month(2016, 3) DIRECTLY from AllTime.
    let (rel_direct_year, gate_direct_year) = oneshot::channel();
    let (net_direct, asked_direct) = gated_hub(
        vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Direct 2016-03 (year span gated to also test in-flight adoption on step):
            reply("history.span:day_hour:month", span_2016_mar.clone()),
            GatedReply {
                method: "history.span:day:year",
                outcome: Ok(span_2016_year.clone()),
                gate: Some(gate_direct_year),
            },
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Step to 2016-11 while 2016 year span is still in flight -> adopts it.
            reply("history.span:day_hour:month", span_2016_nov.clone()),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Change year to 2018-03 -> must fetch 2018's year span, never reuse 2016's!
            reply("history.span:day_hour:month", span_2018_mar.clone()),
            reply("history.span:day:year", span_2018_year.clone()),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Back to cached 2016-03, then switch subject -> fetches Artist's 2016 year span.
            reply("history.span:month", month_span_json(18, 2, "2016-03", 1)),
            reply("history.span:day_hour:month", span_artist_2016_mar.clone()),
            reply("history.span:day:year", span_artist_2016_year.clone()),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ],
        None,
    );
    let link_direct = cx.update(crate::link::unlinked);
    let page_direct = gpui::AppContext::new(cx, |cx| shown_page(&link_direct, cx));
    link_direct.update(cx, |_, cx| {
        cx.emit(LinkEvent::Connected(Arc::new(net_direct)))
    });
    wait_for(cx, "direct initial", |cx| is_idle(&page_direct, cx));

    // Open 2016-03 directly; while year_river is in flight, step to 2016-11 to adopt it.
    page_direct.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(
        cx,
        "direct 2016-03 month ready while year in flight",
        |cx| {
            page_direct.read_with(cx, |p, _| {
                !p.reading_any_view() && p.year_river.is_reading()
            })
        },
    );
    page_direct.update(cx, |p, cx| p.choose_when(ym(2016, 11), cx));
    wait_for(
        cx,
        "2016-11 month ready while adopted year still in flight",
        |cx| {
            page_direct.read_with(cx, |p, _| {
                !p.reading_any_view() && p.year_river.is_reading()
            })
        },
    );
    let _ = rel_direct_year.send(());
    wait_for(cx, "adopted 2016 year span landed", |cx| {
        is_idle(&page_direct, cx)
    });

    let year_2016_calls = asked_direct
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| {
            m == "history.span"
                && p["by"] == "day"
                && p["scope"]["fromDate"] == "2016-01-01"
                && p["scope"]["toDate"] == "2016-12-31"
                && p["scope"].get("subject").is_none()
        })
        .count();
    assert_eq!(
        year_2016_calls, 1,
        "stepping 2016-03 -> 2016-11 must adopt in-flight year span and issue no second read"
    );

    // Return to 2016-03 (cached!) -> still 1 year span read total, geometry scaled to 40.
    let before_step_back = asked_direct.lock().unwrap().len();
    page_direct.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    assert_eq!(
        asked_direct.lock().unwrap().len(),
        before_step_back,
        "returning to cached 2016-03 must reuse cached year span and issue 0 RPCs"
    );
    let direct_geom = geometry_of(&page_direct, cx);
    assert_eq!(direct_geom.max_day_plays, 40.0);

    // Route B: fresh page arrives at Month(2016, 3) THROUGH Year(2016).
    let (net_via_year, asked_via_year) = gated_hub(
        vec![
            reply("history.span:all-month", two_year_gap_span_json(1)),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Year(2016):
            reply("history.span:day:year", span_2016_year),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
            // Month(2016, 3) reuses Year(2016)'s span (no second year read):
            reply("history.span:day_hour:month", span_2016_mar),
            reply("history.artists", empty("artists")),
            reply("history.albums", empty("albums")),
            reply("history.songs", empty("songs")),
        ],
        None,
    );
    let link_via_year = cx.update(crate::link::unlinked);
    let page_via_year = gpui::AppContext::new(cx, |cx| shown_page(&link_via_year, cx));
    link_via_year.update(cx, |_, cx| {
        cx.emit(LinkEvent::Connected(Arc::new(net_via_year)))
    });
    wait_for(cx, "via_year initial", |cx| is_idle(&page_via_year, cx));
    page_via_year.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "via_year 2016", |cx| is_idle(&page_via_year, cx));
    page_via_year.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(cx, "via_year 2016-03", |cx| is_idle(&page_via_year, cx));

    let via_year_geom = geometry_of(&page_via_year, cx);
    assert_eq!(
        direct_geom, via_year_geom,
        "strip geometry for (All, 2016-03) must match directly vs via Year(2016)"
    );
    let via_year_calls = asked_via_year
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| {
            m == "history.span"
                && p["by"] == "day"
                && p["scope"]["fromDate"] == "2016-01-01"
                && p["scope"]["toDate"] == "2016-12-31"
        })
        .count();
    assert_eq!(
        via_year_calls, 1,
        "entering Month(2016, 3) from Year(2016) must reuse Year(2016)'s daily span"
    );

    // Year isolation: changing year to 2018-03 uses 2018's span (max 20), NOT 2016's (max 40).
    page_direct.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
    wait_for(cx, "direct 2018-03", |cx| is_idle(&page_direct, cx));
    let geom_2018 = geometry_of(&page_direct, cx);
    assert_eq!(
        geom_2018.max_day_plays, 20.0,
        "2018-03 must scale to 2018's peak day (20), never 2016's (40)"
    );
    assert_eq!(geom_2018.year_months[5][11].0, 20);
    assert_eq!(geom_2018.year_months[10][7].0, 0);

    // Subject isolation: switching to Artist at 2016-03 uses Artist's span (15), not All's.
    page_direct.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    page_direct.update(cx, |p, cx| p.choose_what(artist, false, cx));
    wait_for(cx, "artist 2016-03", |cx| is_idle(&page_direct, cx));
    let geom_artist_2016 = geometry_of(&page_direct, cx);
    assert_eq!(
        geom_artist_2016.max_day_plays, 15.0,
        "Artist 2016-03 must scale to Artist's 2016 peak day (15), never All's (40)"
    );
    assert_eq!(geom_artist_2016.year_months[8][8].0, 15);
    assert_eq!(geom_artist_2016.year_months[10][7].0, 0);
}

#[gpui::test]
fn opening_two_months_in_same_year_shows_each_months_own_data(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // 2016-03: 10 plays
        reply(
            "history.span:day_hour:month",
            span_json(
                10,
                2,
                1,
                serde_json::json!([
                    { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply(
            "history.span:day:year",
            span_json(
                52,
                4,
                1,
                serde_json::json!([
                    { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] },
                    { "period": "2016-06-15", "plays": 42, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // 2016-06: 42 plays (same year, parent year span already cached -> 0 second year read!)
        reply(
            "history.span:day_hour:month",
            span_json(
                42,
                3,
                1,
                serde_json::json!([
                    { "period": "2016-06-15", "plays": 42, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(cx, "2016-03", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_deref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        10
    );

    page.update(cx, |p, cx| p.choose_when(ym(2016, 6), cx));
    wait_for(cx, "2016-06", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_deref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        42,
        "second month of same year must show its own data, not the first month's"
    );

    // Switching back and forth hits distinct cache entries with 0 RPCs:
    let before = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_deref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        10
    );
    page.update(cx, |p, cx| p.choose_when(ym(2016, 6), cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_deref()
            .unwrap()
            .span_ready()
            .unwrap()
            .plays),
        42
    );
    assert_eq!(asked.lock().unwrap().len(), before);
}

#[gpui::test]
fn cached_widen_from_month_stops_at_non_empty_year(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist = artist_what("Alder", Some(0x89));
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Populate cache for (Artist, Year(2018)) with 12 plays:
        reply("history.span:month", month_span_json(12, 4, "2018-06", 1)),
        reply(
            "history.span:day:year",
            span_json(12, 4, 1, serde_json::json!([])),
        ),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Populate cache for (Artist, Month(2018, 3)) with 0 plays:
        reply("history.span:day_hour:month", empty_span_json()),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Visit (All, Month(2018, 3)):
        reply(
            "history.span:day_hour:month",
            span_json(25, 7, 1, serde_json::json!([])),
        ),
        reply(
            "history.span:day:year",
            span_json(25, 7, 1, serde_json::json!([])),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    // Cache (Artist, Year(2018)) = 12 plays and (Artist, Month(2018, 3)) = 0 plays.
    page.update(cx, |p, _| p.when = HistoryWhen::Year(2018));
    page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
    wait_for(cx, "artist year 2018 cached", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
    wait_for(cx, "artist 2018-03 cached empty", |cx| is_idle(&page, cx));

    // Switch back to All at Month(2018, 3), then pick Artist via finder (widen_if_empty: true).
    page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
    wait_for(cx, "all 2018-03 loaded", |cx| is_idle(&page, cx));

    let before = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_what(artist.clone(), true, cx));
    page.read_with(cx, |p, _| {
        assert_eq!(
            p.when,
            HistoryWhen::Year(2018),
            "cached widen from empty Month must stop at non-empty Year, not jump to AllTime"
        );
        assert_eq!(p.view.as_deref().unwrap().span_ready().unwrap().plays, 12);
    });
    assert_eq!(
        asked.lock().unwrap().len(),
        before,
        "cached widen must hit Year(2018) cache without extra RPCs"
    );
}

#[gpui::test]
fn month_snaps_river_springs_and_year_crumb_keeps_them_snapped(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open 2018-03 directly from AllTime:
        reply(
            "history.span:day_hour:month",
            span_json(25, 7, 1, serde_json::json!([])),
        ),
        reply(
            "history.span:day:year",
            span_json(25, 7, 1, serde_json::json!([])),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Return to Year(2018) via year crumb (reuses cached year span, reads lists):
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(900.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    // 2018 is year index 2 in two_year_gap_span_json (2016=0, 2017=1, 2018=2).
    page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
    page.read_with(cx, |p, _| {
        assert!(
            p.column.arrived() && p.open.arrived(),
            "opening a month must snap river springs immediately rather than aiming"
        );
        assert!((p.column.value() - 2.0).abs() < 1e-5);
        assert!((p.open.value() - 1.0).abs() < 1e-5);
    });

    wait_for(cx, "2018-03 loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());

    // Returning to Year(2018) via the year crumb finds the river already snapped open on 2018.
    let crumb = cx.debug_bounds("history-time-year-crumb").unwrap();
    cx.simulate_click(crumb.center(), gpui::Modifiers::none());
    page.read_with(cx, |p, _| {
        assert_eq!(p.when, HistoryWhen::Year(2018));
        assert!(
            p.column.arrived() && p.open.arrived(),
            "returning via year crumb must find river springs already arrived on 2018"
        );
        assert!((p.column.value() - 2.0).abs() < 1e-5);
        assert!((p.open.value() - 1.0).abs() < 1e-5);
    });
}

#[gpui::test]
fn month_to_year_mid_load_adopts_year_span_with_single_read(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_2016_mar = span_json(
        12,
        2,
        1,
        serde_json::json!([{ "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] }]),
    );
    let span_2016_year = span_json(
        52,
        4,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] },
            { "period": "2016-11-10", "plays": 40, "days": 1, "layers": [] }
        ]),
    );
    let (rel_year, gate_year) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open 2016-03 while 2016 year span is gated:
        reply("history.span:day_hour:month", span_2016_mar),
        GatedReply {
            method: "history.span:day:year",
            outcome: Ok(span_2016_year),
            gate: Some(gate_year),
        },
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Click year crumb to Year(2016) mid-load -> adopts year_river, reads only lists:
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(cx, "month ready while year span in flight", |cx| {
        page.read_with(cx, |p, _| {
            !p.reading_any_view() && p.year_river.is_reading()
        })
    });

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    assert!(
        page.read_with(cx, |p, _| p.year_river.is_reading()),
        "moving Month(2016, 3) -> Year(2016) must adopt in-flight year_river without resetting"
    );
    let _ = rel_year.send(());
    wait_for(cx, "year view settled", |cx| is_idle(&page, cx));

    let year_span_reads = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| {
            m == "history.span"
                && p["by"] == "day"
                && p["scope"]["fromDate"] == "2016-01-01"
                && p["scope"]["toDate"] == "2016-12-31"
        })
        .count();
    assert_eq!(
        year_span_reads, 1,
        "Month -> Year mid-load must send exactly one year daily span read"
    );
    page.read_with(cx, |p, _| {
        assert_eq!(p.view.as_deref().unwrap().span_ready().unwrap().plays, 52);
        assert!(
            p.find_cached(&HistoryWhat::All, HistoryWhen::Year(2016), p.lens)
                .is_some()
        );
    });
}

#[gpui::test]
fn year_to_month_mid_load_adopts_year_span_with_single_read(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_2016_year = span_json(
        52,
        4,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] },
            { "period": "2016-11-10", "plays": 40, "days": 1, "layers": [] }
        ]),
    );
    let span_2016_mar = span_json(
        12,
        2,
        1,
        serde_json::json!([{ "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] }]),
    );
    let (rel_year, gate_year) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open Year(2016) with year span gated:
        GatedReply {
            method: "history.span:day:year",
            outcome: Ok(span_2016_year),
            gate: Some(gate_year),
        },
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Move to Month(2016, 3) mid-load -> adopts year_river, reads only month span + lists:
        reply("history.span:day_hour:month", span_2016_mar),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "year lists ready while year span in flight", |cx| {
        page.read_with(cx, |p, _| {
            !p.reading_lists.any_running() && p.year_river.is_reading()
        })
    });

    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(
        cx,
        "month view ready while adopted year still in flight",
        |cx| {
            page.read_with(cx, |p, _| {
                !p.reading_any_view() && p.year_river.is_reading()
            })
        },
    );
    let _ = rel_year.send(());
    wait_for(cx, "month settled with adopted year span", |cx| {
        is_idle(&page, cx)
    });

    let year_span_reads = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| {
            m == "history.span"
                && p["by"] == "day"
                && p["scope"]["fromDate"] == "2016-01-01"
                && p["scope"]["toDate"] == "2016-12-31"
        })
        .count();
    assert_eq!(
        year_span_reads, 1,
        "Year -> Month mid-load must send exactly one year daily span read"
    );
    page.read_with(cx, |p, _| {
        assert_eq!(p.find_year_span(&HistoryWhat::All, 2016).unwrap().plays, 52);
        assert_eq!(p.view.as_deref().unwrap().span_ready().unwrap().plays, 12);
    });
}

#[gpui::test]
fn stepping_to_another_years_month_mid_load_replaces_in_flight_year_span(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_2016_mar = span_json(
        10,
        1,
        1,
        serde_json::json!([{ "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] }]),
    );
    let span_2016_year = span_json(
        10,
        1,
        1,
        serde_json::json!([{ "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] }]),
    );
    let span_2018_mar = span_json(
        25,
        1,
        1,
        serde_json::json!([{ "period": "2018-03-12", "plays": 25, "days": 1, "layers": [] }]),
    );
    let span_2018_year = span_json(
        25,
        1,
        1,
        serde_json::json!([{ "period": "2018-03-12", "plays": 25, "days": 1, "layers": [] }]),
    );
    let (rel_2016, gate_2016) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open 2016-03 with 2016 year span held open:
        reply("history.span:day_hour:month", span_2016_mar),
        GatedReply {
            method: "history.span:day:year:2016",
            outcome: Ok(span_2016_year),
            gate: Some(gate_2016),
        },
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Step to 2018-03 while 2016 year span is still in flight -> must load 2018!
        reply("history.span:day_hour:month", span_2018_mar),
        reply("history.span:day:year:2018", span_2018_year),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(cx, "2016-03 ready while 2016 year span in flight", |cx| {
        page.read_with(cx, |p, _| {
            !p.reading_any_view() && p.year_river.is_reading()
        })
    });

    // Step across the gap to 2018-03 while 2016 is still loading:
    page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
    wait_for(cx, "2018-03 and 2018 year span settled", |cx| {
        is_idle(&page, cx)
    });
    let _ = rel_2016.send(());
    cx.run_until_parked();

    page.read_with(cx, |p, _| {
        assert_eq!(
            p.find_year_span(&HistoryWhat::All, 2018).unwrap().plays,
            25,
            "stepping to another year mid-load must fetch the new year, not sit on placeholder"
        );
        assert!(
            p.find_year_span(&HistoryWhat::All, 2016).is_none(),
            "cancelled 2016 year span must not enter cache after stepping to 2018"
        );
    });
}

#[gpui::test]
fn year_view_reuses_cached_year_span_without_rereading(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_2016_mar = span_json(
        12,
        2,
        1,
        serde_json::json!([{ "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] }]),
    );
    let span_2016_year = span_json(
        48,
        5,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] },
            { "period": "2016-11-08", "plays": 36, "days": 1, "layers": [] }
        ]),
    );
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Direct to Month(2016, 3) populates year_spans[(All, 2016)]:
        reply("history.span:day_hour:month", span_2016_mar),
        reply("history.span:day:year", span_2016_year),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open Year(2016) for the first time -> must reuse cached year span (only lists read):
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(cx, "2016-03 settled", |cx| is_idle(&page, cx));
    let span_calls_before = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "history.span")
        .count();

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2016), cx));
    wait_for(cx, "Year(2016) settled", |cx| is_idle(&page, cx));
    let span_calls_after = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "history.span")
        .count();

    assert_eq!(
        span_calls_after, span_calls_before,
        "Year view must reuse the cached parent-year span without issuing history.span"
    );
    page.read_with(cx, |p, _| {
        assert_eq!(p.view.as_deref().unwrap().span_ready().unwrap().plays, 48);
    });
}

#[gpui::test]
fn failed_year_span_retries_when_page_shown_again(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_2016_mar = span_json(
        12,
        2,
        1,
        serde_json::json!([{ "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] }]),
    );
    let span_2016_year = span_json(
        48,
        5,
        1,
        serde_json::json!([{ "period": "2016-03-04", "plays": 12, "days": 1, "layers": [] }]),
    );
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Month(2016, 3): month span succeeds, year span fails.
        reply("history.span:day_hour:month", span_2016_mar),
        err_reply("history.span:day:year", ErrorCode::Internal, "transient"),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // On seen(true), the failed year span retries and succeeds:
        reply("history.span:day:year", span_2016_year),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(cx, "2016-03 settled with failed year span", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, _| {
        assert!(p.year_span_problem().is_some());
        assert!(p.find_year_span(&HistoryWhat::All, 2016).is_none());
    });

    page.update(cx, |p, cx| p.seen(false, cx));
    page.update(cx, |p, cx| p.seen(true, cx));
    wait_for(cx, "year span retried on seen(true)", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, _| {
        assert!(p.year_span_problem().is_none());
        assert_eq!(p.find_year_span(&HistoryWhat::All, 2016).unwrap().plays, 48);
    });
}

#[gpui::test]
fn not_found_drops_that_subjects_year_spans_without_dropping_others(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let artist_sub = HistorySubject::artist_id(Id::from_bytes([0xc1; 16]).into());
    let artist_what = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
        artist_sub,
        "Alder".into(),
        None,
        None,
    )));
    let day_bucket = |d: &str, n: u64| {
        span_json(
            n,
            1,
            1,
            serde_json::json!([{ "period": d, "plays": n, "days": 1, "layers": [] }]),
        )
    };
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Cache All-music 2016 year span:
        reply("history.span:day_hour:month", day_bucket("2016-03-04", 10)),
        reply("history.span:day:year", day_bucket("2016-03-04", 40)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Cache Artist 2016 year span:
        reply("history.span:month", month_span_json(15, 3, "2016-03", 1)),
        reply("history.span:day_hour:month", day_bucket("2016-03-04", 5)),
        reply("history.span:day:year", day_bucket("2016-03-04", 15)),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Step Artist to 2018-03 where Artist has been removed -> NotFound!
        err_reply(
            "history.span:day_hour:month",
            ErrorCode::NotFound,
            "removed",
        ),
        err_reply("history.span:day:year", ErrorCode::NotFound, "removed"),
        err_reply("history.albums", ErrorCode::NotFound, "removed"),
        err_reply("history.songs", ErrorCode::NotFound, "removed"),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(cx, "all 2016-03 settled", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.choose_what(artist_what.clone(), false, cx));
    wait_for(cx, "artist 2016-03 settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert!(p.find_year_span(&HistoryWhat::All, 2016).is_some());
        assert!(p.find_year_span(&artist_what, 2016).is_some());
    });

    page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
    wait_for(cx, "artist 2018-03 NotFound settled", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, _| {
        assert!(
            p.find_year_span(&artist_what, 2016).is_none(),
            "NotFound must drop that subject's cached year spans"
        );
        assert!(
            p.find_year_span(&HistoryWhat::All, 2016).is_some(),
            "NotFound must leave other subjects' cached year spans intact"
        );
    });
}

fn play_bounds(cx: &mut gpui::VisualTestContext, id: PlayId) -> Option<Bounds<Pixels>> {
    let sel: &'static str = Box::leak(format!("history-play-{id}").into_boxed_str());
    cx.debug_bounds(sel)
}

fn ymd(year: i32, month: u32, day: u32) -> HistoryWhen {
    HistoryWhen::parse_scripted(&format!("{year}-{month:02}-{day:02}")).unwrap()
}

fn play_id_of(seed: u16) -> PlayId {
    let mut bytes = [0u8; 16];
    bytes[0..2].copy_from_slice(&seed.to_be_bytes());
    bytes[15] = 1;
    Id::from_bytes(bytes).into()
}

fn cursor_of(seed: u16, ms: i64) -> Value {
    serde_json::json!({
        "playedAtMs": ms,
        "playId": play_id_of(seed).to_string(),
    })
}

fn day_ms(date: &str, hour: i8, minute: i8) -> i64 {
    let d = CalendarDate::parse_ymd(date).unwrap();
    jiff::tz::Offset::UTC
        .to_timestamp(
            jiff::civil::date(d.year as i16, d.month.number() as i8, d.day() as i8)
                .at(hour, minute, 0, 0),
        )
        .unwrap()
        .as_millisecond()
}

fn test_play_json(
    seed: u16,
    date: &str,
    hour: u32,
    minute: u32,
    session_start: bool,
    start_seed: u16,
) -> Value {
    let ms = day_ms(date, hour as i8, minute as i8);
    let item = HistorySessionPlay {
        play: ritornel_contract::HistoryPlay {
            play: ritornel_contract::Play {
                play_id: play_id_of(seed),
                played_at_ms: Some(ms),
                local_date: Some(date.to_owned()),
                local_hour: Some(hour),
                zone_name: Some("UTC".into()),
                utc_offset_minutes: Some(0),
                clock_basis: "server_wall".into(),
                track: ritornel_contract::PlayedTrack {
                    track_id: None,
                    recording_id: None,
                    title: Some(format!("Track {seed}")),
                    artist: Some("Alder".into()),
                    album: Some("Cairn".into()),
                    song_subject: Some(HistorySubject::Song {
                        recording_id: None,
                        artist_key: Some("alder".into()),
                        title_key: Some(format!("track-{seed}")),
                    }),
                    artist_subject: Some(HistorySubject::Artist {
                        artist_id: None,
                        key: Some("alder".into()),
                    }),
                    album_subject: Some(HistorySubject::Album {
                        album: None,
                        artist_key: Some("alder".into()),
                        key: Some("cairn".into()),
                    }),
                    image_id: None,
                    dominant_color: None,
                },
                played_ms: Some(180_000),
                duration_ms: Some(180_000),
                outcome: ritornel_contract::PlayOutcome::Listened,
                counts: true,
                excluded: false,
                captures: Vec::new(),
            },
            session_start,
            session_start_play_id: Some(play_id_of(start_seed)),
            first_song_play: seed.is_multiple_of(5),
            first_artist_play: seed == 1,
        },
        position: Some(0),
        omitted_before: None,
        matched: None,
    };
    serde_json::to_value(item).unwrap()
}

fn test_session_json(
    plays: Vec<Value>,
    omitted_before: Option<u64>,
    omitted_after: Option<u64>,
) -> Value {
    let start_id = plays
        .first()
        .and_then(|p| p.get("playId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let started_at_ms = plays
        .first()
        .and_then(|p| p.get("playedAtMs"))
        .and_then(Value::as_i64);
    let ended_at_ms = plays
        .last()
        .and_then(|p| p.get("playedAtMs"))
        .and_then(Value::as_i64);
    let play_count = match (omitted_before, omitted_after) {
        (Some(a), Some(b)) => Some(a + plays.len() as u64 + b),
        _ => None,
    };
    let mut obj = serde_json::json!({
        "plays": plays,
    });
    if omitted_before.is_some()
        && let Some(id) = start_id
    {
        obj["sessionStartPlayId"] = Value::String(id);
    }
    if let Some(c) = play_count {
        obj["playCount"] = Value::from(c);
    }
    if let Some(ms) = started_at_ms {
        obj["startedAtMs"] = Value::from(ms);
    }
    if let Some(ms) = ended_at_ms {
        obj["endedAtMs"] = Value::from(ms);
    }
    if let Some(b) = omitted_before {
        obj["omittedBefore"] = Value::from(b);
    }
    if let Some(a) = omitted_after {
        obj["omittedAfter"] = Value::from(a);
    }
    obj
}

fn sessions_page_json(
    sessions: Vec<Value>,
    older: Option<Value>,
    newer: Option<Value>,
    rev: u64,
) -> Value {
    let mut obj = serde_json::json!({
        "sessions": sessions,
        "libraryRevision": rev,
    });
    if let Some(o) = older {
        obj["older"] = o;
    }
    if let Some(n) = newer {
        obj["newer"] = n;
    }
    obj
}

fn dense_session(start_seed: u16, date: &str, hour: u32, count: u16) -> Value {
    let plays: Vec<Value> = (0..count)
        .map(|i| {
            let total_min = hour * 60 + u32::from(i);
            test_play_json(
                start_seed + i,
                date,
                (total_min / 60) % 24,
                total_min % 60,
                i == 0,
                start_seed,
            )
        })
        .collect();
    test_session_json(plays, Some(0), Some(0))
}

#[gpui::test]
fn day_prepend_and_append_keep_anchor_play_painted_position_unchanged(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let (rel_older, gate_older) = oneshot::channel();
    let (rel_newer, gate_newer) = oneshot::channel();

    let year_span = span_json(
        180,
        3,
        1,
        serde_json::json!([
            { "period": "2016-03-03", "plays": 40, "days": 1, "layers": [] },
            { "period": "2016-03-04", "plays": 80, "days": 1, "layers": [] },
            { "period": "2016-03-05", "plays": 60, "days": 1, "layers": [] }
        ]),
    );
    // 80 plays on Mar 4 (~3,600pt tall) so scrolling to the middle sits >1200pt from both ends
    // until we explicitly scroll near top / near bottom.
    let mar4 = dense_session(100, "2016-03-04", 10, 80);
    let mar3 = dense_session(1, "2016-03-03", 10, 40);
    let mar5 = dense_session(200, "2016-03-05", 10, 40);

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply("history.span:day:year", year_span),
        reply(
            "history.sessions:date",
            sessions_page_json(
                vec![mar4],
                Some(cursor_of(100, day_ms("2016-03-04", 10, 0))),
                Some(cursor_of(179, day_ms("2016-03-04", 11, 19))),
                1,
            ),
        ),
        GatedReply {
            method: "history.sessions:before",
            outcome: Ok(sessions_page_json(vec![mar3], None, None, 1)),
            gate: Some(gate_older),
        },
        GatedReply {
            method: "history.sessions:after",
            outcome: Ok(sessions_page_json(vec![mar5], None, None, 1)),
            gate: Some(gate_newer),
        },
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial all time", |cx| is_idle(&page, cx));

    // Open 2016-03-04 -> lands at top, which immediately starts Older prefetch (gated).
    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "day initial settled while older gated", |cx| {
        page.read_with(cx, |p, _| p.feed.settled && p.feed.older_read.is_reading())
    });
    assert!(cx.refresh().is_ok());

    // Measure painted Y of play #102 BEFORE prepend arrives.
    let y_before_prepend = f32::from(play_bounds(cx, play_id_of(102)).unwrap().origin.y);

    // Release Older prepend and re-render.
    let _ = rel_older.send(());
    wait_for(cx, "older prepended", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let y_after_prepend = f32::from(play_bounds(cx, play_id_of(102)).unwrap().origin.y);
    assert!(
        (y_after_prepend - y_before_prepend).abs() < 0.5,
        "prepend moved anchor play from {y_before_prepend} to {y_after_prepend}"
    );

    // Scroll near the bottom to trigger Newer prefetch (gated), measure painted Y of play #170.
    let near_bottom = page.read_with(cx, |p, _| p.feed.total_height - 900.);
    let scroll = page.read_with(cx, |p, _| p.scroll.clone());
    scroll.update(cx, |s, cx| s.jump(near_bottom - s.top(), 800., cx));
    wait_for(cx, "newer edge started", |cx| {
        page.read_with(cx, |p, _| p.feed.newer_read.is_reading())
    });
    assert!(cx.refresh().is_ok());

    let y_before_append = f32::from(play_bounds(cx, play_id_of(170)).unwrap().origin.y);

    let _ = rel_newer.send(());
    wait_for(cx, "newer appended", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let y_after_append = f32::from(play_bounds(cx, play_id_of(170)).unwrap().origin.y);
    assert!(
        (y_after_append - y_before_append).abs() < 0.5,
        "append moved anchor play from {y_before_append} to {y_after_append}"
    );
}

#[gpui::test]
fn day_deduplicates_edge_cursor_requests_and_recovers_per_end_failure_without_blanking(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let (rel_older, gate_older) = oneshot::channel();

    let year_span = span_json(
        80,
        2,
        1,
        serde_json::json!([
            { "period": "2016-03-03", "plays": 20, "days": 1, "layers": [] },
            { "period": "2016-03-04", "plays": 60, "days": 1, "layers": [] }
        ]),
    );
    let mar4 = dense_session(100, "2016-03-04", 10, 60);
    let mar3 = dense_session(1, "2016-03-03", 10, 20);

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply("history.span:day:year", year_span),
        reply(
            "history.sessions:date",
            sessions_page_json(
                vec![mar4],
                Some(cursor_of(100, day_ms("2016-03-04", 10, 0))),
                None,
                1,
            ),
        ),
        // First Older attempt fails; retry succeeds!
        GatedReply {
            method: "history.sessions:before",
            outcome: Err(RpcError::new(ErrorCode::Internal, "transient older error")),
            gate: Some(gate_older),
        },
        reply(
            "history.sessions:before",
            sessions_page_json(vec![mar3], None, None, 1),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "older in flight", |cx| {
        page.read_with(cx, |p, _| p.feed.settled && p.feed.older_read.is_reading())
    });

    // Fire repeated scroll events near the top while Older is in flight -> must NOT duplicate!
    let scroll = page.read_with(cx, |p, _| p.scroll.clone());
    for _ in 0..8 {
        scroll.update(cx, |s, cx| s.jump(10., 800., cx));
        scroll.update(cx, |s, cx| s.jump(-10., 800., cx));
        assert!(cx.refresh().is_ok());
    }
    let older_calls = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| m == "history.sessions" && p.get("before").is_some())
        .count();
    assert_eq!(
        older_calls, 1,
        "repeated scroll events must not duplicate in-flight cursor"
    );

    // Release Older failure: existing Mar 4 plays stay rendered AND top error notice appears.
    let _ = rel_older.send(());
    wait_for(cx, "older failed", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-feed-older-error").is_some());
    assert!(
        play_bounds(cx, play_id_of(100)).is_some(),
        "per-end failure must not blank the loaded scroll"
    );

    // Retry recovers and prepends Mar 3 cleanly.
    page.update(cx, |p, cx| p.retry_feed_edge(FeedDir::Older, cx));
    wait_for(cx, "older retry succeeded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-feed-older-error").is_none());
    assert_eq!(page.read_with(cx, |p, _| p.feed.pages.len()), 2);
}

#[gpui::test]
fn stale_feed_answers_dropped_on_strip_day_change_what_change_and_leave_return(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let artist = artist_what("Alder", Some(0x55));

    let year_span = span_json(
        30,
        3,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] },
            { "period": "2016-03-20", "plays": 10, "days": 1, "layers": [] },
            { "period": "2016-03-25", "plays": 10, "days": 1, "layers": [] }
        ]),
    );

    // Gates for stale Older and Newer pages in flight across day switches and leave/return.
    let (rel_old_1, gate_old_1) = oneshot::channel();
    let (rel_new_1, gate_new_1) = oneshot::channel();
    let (rel_old_2, gate_old_2) = oneshot::channel();
    let (rel_new_2, gate_new_2) = oneshot::channel();

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply("history.span:day:year", year_span.clone()),
        // 1) Initial Day 2016-03-04 (both Older and Newer gated)
        reply(
            "history.sessions:date",
            sessions_page_json(
                vec![dense_session(10, "2016-03-04", 12, 3)],
                Some(cursor_of(10, day_ms("2016-03-04", 12, 0))),
                Some(cursor_of(12, day_ms("2016-03-04", 12, 2))),
                1,
            ),
        ),
        GatedReply {
            method: "history.sessions:before",
            outcome: Ok(sessions_page_json(
                vec![dense_session(900, "2016-02-01", 9, 2)],
                None,
                None,
                1,
            )),
            gate: Some(gate_old_1),
        },
        GatedReply {
            method: "history.sessions:after",
            outcome: Ok(sessions_page_json(
                vec![dense_session(910, "2016-04-01", 9, 2)],
                None,
                None,
                1,
            )),
            gate: Some(gate_new_1),
        },
        // 2) Switch day by strip to 2016-03-20 (both Older and Newer gated)
        reply(
            "history.sessions:date",
            sessions_page_json(
                vec![dense_session(20, "2016-03-20", 14, 3)],
                Some(cursor_of(20, day_ms("2016-03-20", 14, 0))),
                Some(cursor_of(22, day_ms("2016-03-20", 14, 2))),
                1,
            ),
        ),
        GatedReply {
            method: "history.sessions:before",
            outcome: Ok(sessions_page_json(
                vec![dense_session(920, "2016-02-02", 9, 2)],
                None,
                None,
                1,
            )),
            gate: Some(gate_old_2),
        },
        GatedReply {
            method: "history.sessions:after",
            outcome: Ok(sessions_page_json(
                vec![dense_session(930, "2016-04-02", 9, 2)],
                None,
                None,
                1,
            )),
            gate: Some(gate_new_2),
        },
        // 3) Change `what` to Artist at 2016-03-20 -> reloads feed scoped to Artist,
        // cancelling and dropping stale all-music edge reads (`920`/`930`).
        reply("history.span:month", month_span_json(10, 3, "2016-03", 1)),
        reply("history.span:day:year", year_span),
        reply(
            "history.sessions:around",
            sessions_page_json(vec![dense_session(30, "2016-03-20", 14, 2)], None, None, 1),
        ),
        // 4) Leave to Month(2016, 3) and return to Day(2016-03-25)
        reply(
            "history.span:day_hour:month",
            span_json(10, 3, 1, serde_json::json!([])),
        ),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![dense_session(40, "2016-03-25", 18, 3)], None, None, 1),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    // 1) Open 2016-03-04 -> wait until BOTH ends are in flight.
    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "both ends in flight for 03-04", |cx| {
        page.read_with(cx, |p, _| {
            p.feed.older_read.is_reading() && p.feed.newer_read.is_reading()
        })
    });

    // Change day by strip to 2016-03-20, then release stale 03-04 edges.
    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 20), cx));
    let _ = rel_old_1.send(());
    let _ = rel_new_1.send(());
    wait_for(cx, "both ends in flight for 03-20", |cx| {
        page.read_with(cx, |p, _| {
            p.feed.older_read.is_reading() && p.feed.newer_read.is_reading()
        })
    });
    page.read_with(cx, |p, _| {
        assert!(p.feed.session(play_id_of(900)).is_none());
        assert!(p.feed.session(play_id_of(910)).is_none());
        assert!(p.feed.session(play_id_of(20)).is_some());
    });

    // 2) Change `what` to Artist while at 03-20: cancels all-music edge reads and
    // reloads the subject-filtered feed; releasing stale edges drops `920`/`930`.
    let epoch_before = page.read_with(cx, |p, _| p.feed.epoch);
    page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
    let _ = rel_old_2.send(());
    let _ = rel_new_2.send(());
    wait_for(cx, "artist feed settled on 03-20", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert_ne!(p.feed.epoch, epoch_before);
        assert_eq!(p.feed.what, artist);
        assert!(p.feed.session(play_id_of(920)).is_none());
        assert!(p.feed.session(play_id_of(930)).is_none());
        assert!(p.feed.session(play_id_of(30)).is_some());
    });

    // 3) Leave to Month and return to 2016-03-25.
    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 25), cx));
    wait_for(cx, "returned day 03-25 idle", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert!(p.feed.session(play_id_of(920)).is_none());
        assert!(p.feed.session(play_id_of(930)).is_none());
        assert!(p.feed.session(play_id_of(40)).is_some());
        assert_eq!(p.feed.pages.len(), 1);
    });
    let _ = asked;
}

#[gpui::test]
fn sliding_window_evicts_distant_pages_and_rereads_on_scroll_back(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });

    // 5 pages of 35 plays each (~1600pt per page) with max_pages = 4, trim_guard = 200.
    let mk_page = |idx: u16, has_older: bool, has_newer: bool| {
        let date = format!("2016-03-{:02}", idx + 1);
        let start = idx * 40 + 1;
        let older = has_older.then(|| cursor_of(start, day_ms(&date, 10, 0)));
        let newer = has_newer.then(|| cursor_of(start + 34, day_ms(&date, 10, 34)));
        sessions_page_json(vec![dense_session(start, &date, 10, 35)], older, newer, 1)
    };

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.span:day:year",
            span_json(175, 5, 1, serde_json::json!([])),
        ),
        reply("history.sessions:date", mk_page(0, false, true)),
        reply("history.sessions:after", mk_page(1, true, true)),
        reply("history.sessions:after", mk_page(2, true, true)),
        reply("history.sessions:after", mk_page(3, true, true)),
        reply("history.sessions:after", mk_page(4, true, false)),
        // Re-read page 0 when scrolling back to the top!
        reply("history.sessions:before", mk_page(0, false, true)),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    page.update(cx, |p, _| {
        p.feed.max_pages = 4;
        p.feed.trim_guard = 200.;
    });
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 1), cx));
    wait_for(cx, "page 0 ready", |cx| is_idle(&page, cx));

    // Scroll steadily to the bottom across pages 1..=4 until page 4 loads and page 0 evicts.
    let scroll = page.read_with(cx, |p, _| p.scroll.clone());
    for _ in 0..4 {
        assert!(cx.refresh().is_ok());
        let target = page.read_with(cx, |p, _| (p.feed.total_height - 500.).max(0.));
        scroll.update(cx, |s, cx| s.jump(target - s.top(), 700., cx));
        wait_for(cx, "next page loaded", |cx| is_idle(&page, cx));
    }

    page.read_with(cx, |p, _| {
        assert_eq!(
            p.feed.pages.len(),
            4,
            "sliding window must stay bounded at max_pages"
        );
        assert!(
            p.feed.session(play_id_of(1)).is_none(),
            "oldest page 0 must be evicted once distant"
        );
        assert!(
            p.feed.session(play_id_of(161)).is_some(),
            "newest page 4 must be loaded"
        );
        assert!(
            p.feed.older_cursor().is_some(),
            "evicting front must expose retained page 1's server-issued older cursor"
        );
    });

    // Scroll back to the top -> triggers a fresh `before` read using
    // retained cursor & reloads page 0.
    scroll.update(cx, |s, cx| s.jump(-s.top(), 700., cx));
    wait_for(cx, "page 0 re-read on scroll back", |cx| is_idle(&page, cx));
    assert!(
        page.read_with(cx, |p, _| p.feed.session(play_id_of(1)).is_some()),
        "scrolling back must re-read evicted page 0"
    );
    assert!(
        asked
            .lock()
            .unwrap()
            .iter()
            .any(|(m, p)| m == "history.sessions" && p.get("before").is_some()),
        "scroll back must issue a `before` cursor request"
    );
}

#[gpui::test]
fn strip_and_chip_follow_scroll_across_midnight_month_and_year_end(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });

    let span_24_25 = serde_json::json!({
        "plays": 40,
        "days": 2,
        "undated": 0,
        "todayDate": "2025-12-31",
        "series": [{ "name": "2024", "cohortYear": 2024, "plays": 40 }],
        "buckets": [
            {
                "period": "2024-12", "plays": 20, "days": 1,
                "layers": [{ "series": 0, "plays": 20 }],
            },
            {
                "period": "2025-01", "plays": 20, "days": 1,
                "layers": [{ "series": 0, "plays": 20 }],
            },
        ],
        "libraryRevision": 1,
    });
    let span_2024 = span_json(
        20,
        1,
        1,
        serde_json::json!([
            { "period": "2024-12-31", "plays": 20, "days": 1, "layers": [] }
        ]),
    );
    let span_2025 = span_json(
        20,
        1,
        1,
        serde_json::json!([
            { "period": "2025-01-01", "plays": 20, "days": 1, "layers": [] }
        ]),
    );

    // Overnight session: 10 plays on 2024-12-31 23:40..23:49, then
    // 10 plays on 2025-01-01 00:05..00:14.
    let mut plays = Vec::new();
    for i in 0..10u16 {
        plays.push(test_play_json(
            1 + i,
            "2024-12-31",
            23,
            40 + u32::from(i),
            i == 0,
            1,
        ));
    }
    for i in 0..10u16 {
        plays.push(test_play_json(
            11 + i,
            "2025-01-01",
            0,
            5 + u32::from(i),
            false,
            1,
        ));
    }
    let overnight = test_session_json(plays, Some(0), Some(0));

    let replies = vec![
        reply("history.span:all-month", span_24_25),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply("history.span:day:year", span_2024),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![overnight], None, None, 1),
        ),
        reply("history.span:day:year", span_2025),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    let visits = Rc::new(std::cell::RefCell::new(Vec::<HistoryWhen>::new()));
    let syncs = Rc::new(std::cell::RefCell::new(Vec::<HistoryWhen>::new()));
    let visits_out = Rc::clone(&visits);
    let syncs_out = Rc::clone(&syncs);
    let _sub = cx.update(|_, cx| {
        cx.subscribe(&page, move |_, event, _| match event {
            HistoryEvent::Visit { next, .. } => visits_out.borrow_mut().push(next.when),
            HistoryEvent::Sync(v) => syncs_out.borrow_mut().push(v.when),
            HistoryEvent::Notice(_) => {}
        })
    });
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2024, 12, 31), cx));
    wait_for(cx, "dec 31 loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());

    // Overnight session filed under Dec 31, with MidnightDivider for Jan 1.
    assert!(cx.debug_bounds("history-feed-day-2024-12-31").is_some());
    assert!(
        cx.debug_bounds("history-feed-midnight-2025-01-01")
            .is_some()
    );
    assert_eq!(visits.borrow().as_slice(), &[ymd(2024, 12, 31)]);

    // Scroll past midnight into 2025-01-01 -> `when` updates via Sync
    // (no new Visit!) and 2025 span loads.
    let jan1_y = page.read_with(cx, |p, _| {
        p.feed
            .offset_of(&FeedAnchorKey::Play(play_id_of(13)))
            .unwrap()
    });
    let scroll = page.read_with(cx, |p, _| p.scroll.clone());
    scroll.update(cx, |s, cx| s.jump(jan1_y - s.top(), 700., cx));
    wait_for(cx, "2025 year span loaded after year crossing", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());

    assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2025, 1, 1));
    assert_eq!(
        visits.borrow().len(),
        1,
        "scrolling across midnight/month/year must emit Sync, never a new Visit"
    );
    assert!(syncs.borrow().contains(&ymd(2025, 1, 1)));
    assert!(
        page.read_with(cx, |p, _| p
            .find_year_span(&HistoryWhat::All, 2025)
            .is_some()),
        "crossing into 2025 must fetch 2025's daily span for the pinned strip"
    );
}

#[gpui::test]
fn long_session_opens_two_way_without_moving_anchor_and_preserves_unknown_omitted(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });

    // 300-play session: initially truncated with unknown `omittedBefore`
    // (`None`) and `omittedAfter: Some(100)`.
    let initial_plays: Vec<Value> = (101..=200u16)
        .map(|i| {
            test_play_json(
                i,
                "2016-03-04",
                10 + u32::from(i / 60),
                u32::from(i % 60),
                false,
                1,
            )
        })
        .collect();
    let truncated = test_session_json(initial_plays, None, Some(100));

    // `history.session` open returns plays 101..=200 with BOTH `older` and `newer` cursors!
    let open_plays: Vec<Value> = (101..=200u16)
        .map(|i| {
            test_play_json(
                i,
                "2016-03-04",
                10 + u32::from(i / 60),
                u32::from(i % 60),
                false,
                1,
            )
        })
        .collect();
    let before_plays: Vec<Value> = (1..=100u16)
        .map(|i| {
            test_play_json(
                i,
                "2016-03-04",
                8 + u32::from(i / 60),
                u32::from(i % 60),
                i == 1,
                1,
            )
        })
        .collect();
    let after_plays: Vec<Value> = (201..=300u16)
        .map(|i| {
            test_play_json(
                i,
                "2016-03-04",
                12 + u32::from(i / 60),
                u32::from(i % 60),
                false,
                1,
            )
        })
        .collect();

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.span:day:year",
            span_json(
                300,
                1,
                1,
                serde_json::json!([
                    { "period": "2016-03-04", "plays": 300, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![truncated], None, None, 1),
        ),
        reply(
            "history.session:before",
            serde_json::json!({
                "sessionStartPlayId": play_id_of(1).to_string(),
                "startedAtMs": day_ms("2016-03-04", 8, 1),
                "plays": before_plays,
                "libraryRevision": 1
            }),
        ),
        reply(
            "history.session:after",
            serde_json::json!({
                "endedAtMs": day_ms("2016-03-04", 17, 0),
                "plays": after_plays,
                "libraryRevision": 1
            }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "truncated session loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());

    // Unknown `omittedBefore: None` stays `None` (no invented count);
    // `omittedAfter` is `Some(100)`.
    page.read_with(cx, |p, _| {
        let mores: Vec<Option<u64>> = p
            .feed
            .items
            .iter()
            .filter_map(|item| match *item {
                feed::FeedItem::MoreRow { omitted, .. } => Some(omitted),
                _ => None,
            })
            .collect();
        assert_eq!(mores, vec![None, Some(100)]);
    });

    // Measure painted Y of play #103 BEFORE expanding (100 plays will be prepended above it!).
    let y_before = f32::from(play_bounds(cx, play_id_of(103)).unwrap().origin.y);

    // Expand one page Before, then one page After via `history.session` (`before` / `after`).
    let session_key = page.read_with(cx, |p, _| p.feed.pages[0].sessions[0].key);
    page.update(cx, |p, cx| {
        p.expand_session(session_key, GapTarget::Before, cx);
    });
    wait_for(cx, "before page expanded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let y_after = f32::from(play_bounds(cx, play_id_of(103)).unwrap().origin.y);
    assert!(
        (y_after - y_before).abs() < 0.5,
        "prepending 100 plays must preserve anchor Y ({y_before} -> {y_after})"
    );
    page.read_with(cx, |p, _| {
        assert_eq!(p.feed.pages[0].sessions[0].session.plays.len(), 200);
        assert_eq!(p.feed.pages[0].sessions[0].session.omitted_before, Some(0));
        assert_eq!(p.feed.pages[0].sessions[0].session.omitted_after, Some(100));
    });

    page.update(cx, |p, cx| {
        p.expand_session(session_key, GapTarget::After, cx);
    });
    wait_for(cx, "after page expanded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    page.read_with(cx, |p, _| {
        assert_eq!(p.feed.pages[0].sessions[0].session.plays.len(), 300);
        assert!(
            !p.feed
                .items
                .iter()
                .any(|item| matches!(item, feed::FeedItem::MoreRow { .. })),
            "all More rows must disappear once server returns no cursor on either side"
        );
    });

    let session_calls: Vec<Value> = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "history.session")
        .map(|(_, p)| p.clone())
        .collect();
    assert_eq!(session_calls.len(), 2);
    assert!(session_calls[0].get("playId").is_none());
    assert!(session_calls[0].get("beforePlayId").is_some());
    assert!(session_calls[1].get("playId").is_none());
    assert!(session_calls[1].get("afterPlayId").is_some());
    let _ = open_plays;
}

#[gpui::test]
fn empty_day_stands_between_nearest_older_and_newer_sessions(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });

    let mar01 = dense_session(1, "2016-03-01", 10, 5);
    let mar20 = dense_session(50, "2016-03-20", 18, 5);

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.span:day:year",
            span_json(
                10,
                2,
                1,
                serde_json::json!([
                    { "period": "2016-03-01", "plays": 5, "days": 1, "layers": [] },
                    { "period": "2016-03-20", "plays": 5, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply(
            "history.sessions:date",
            sessions_page_json(
                vec![],
                Some(cursor_of(5, day_ms("2016-03-01", 10, 4))),
                Some(cursor_of(50, day_ms("2016-03-20", 18, 0))),
                1,
            ),
        ),
        reply(
            "history.sessions:before",
            sessions_page_json(vec![mar01], None, None, 1),
        ),
        reply(
            "history.sessions:after",
            sessions_page_json(vec![mar20], None, None, 1),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    // Open silent day 2016-03-10 -> empty notice stands between Mar 1
    // (above) and Mar 20 (below).
    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 10), cx));
    wait_for(cx, "empty day and neighbors loaded", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());

    assert!(cx.debug_bounds("history-feed-empty-2016-03-10").is_some());
    page.read_with(cx, |p, _| {
        let y_mar01 = p
            .feed
            .offset_of(&FeedAnchorKey::Day(
                CalendarDate::parse_ymd("2016-03-01").unwrap(),
            ))
            .unwrap();
        let y_empty = p
            .feed
            .offset_of(&FeedAnchorKey::EmptyDay(
                CalendarDate::parse_ymd("2016-03-10").unwrap(),
            ))
            .unwrap();
        let y_mar20 = p
            .feed
            .offset_of(&FeedAnchorKey::Day(
                CalendarDate::parse_ymd("2016-03-20").unwrap(),
            ))
            .unwrap();
        assert!(
            y_mar01 < y_empty && y_empty < y_mar20,
            "empty day must stand between older and newer \
             ({y_mar01} < {y_empty} < {y_mar20})"
        );
        assert_eq!(p.when, ymd(2016, 3, 10));
    });
    // Verify neither Older nor Newer was duplicated when landing on empty day.
    let before_cnt = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| m == "history.sessions" && p.get("before").is_some())
        .count();
    let after_cnt = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| m == "history.sessions" && p.get("after").is_some())
        .count();
    assert_eq!((before_cnt, after_cnt), (1, 1));

    // Stepping away from the empty day to an already-loaded neighbor clears the
    // empty-day notice instead of leaving it pinned inside the feed.
    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 1), cx));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-feed-empty-2016-03-10").is_none());
    assert!(page.read_with(cx, |p, _| p.feed.empty_day.is_none()));
}

#[gpui::test]
fn day_restores_exact_play_and_offset_across_back_tab_return_and_library_reload(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });

    let ses_rev1 = dense_session(100, "2016-03-04", 10, 40);
    // After a new play arrives on 2016-03-04 (revision 2), session now has 41 plays!
    let ses_rev2 = dense_session(100, "2016-03-04", 10, 41);

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.span:day:year",
            span_json(
                40,
                1,
                1,
                serde_json::json!([
                    { "period": "2016-03-04", "plays": 40, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses_rev1.clone()], None, None, 1),
        ),
        // Back to Month, then Forward/restore Day via aroundPlayId:
        reply(
            "history.span:day_hour:month",
            span_json(40, 1, 1, serde_json::json!([])),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.sessions:around",
            sessions_page_json(vec![ses_rev1], None, None, 1),
        ),
        // Library-change reload (rev 2) reloads via aroundPlayId keeping scroll anchored!
        reply("history.span:all-month", two_year_gap_span_json(2)),
        reply(
            "history.span:day:year",
            span_json(
                41,
                1,
                2,
                serde_json::json!([
                    { "period": "2016-03-04", "plays": 41, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply(
            "history.sessions:refresh",
            sessions_page_json(vec![ses_rev2], None, None, 2),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    // Open 2016-03-04, scroll to a mid-play offset (play #115 + 17px offset).
    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());

    let target_play = play_id_of(115);
    let desired_top = page.read_with(cx, |p, _| {
        p.feed.offset_of(&FeedAnchorKey::Play(target_play)).unwrap() - 17.
    });
    let scroll = page.read_with(cx, |p, _| p.scroll.clone());
    scroll.update(cx, |s, cx| s.jump(desired_top - s.top(), 700., cx));
    assert!(cx.refresh().is_ok());

    let painted_y = f32::from(play_bounds(cx, target_play).unwrap().origin.y);
    let saved_visit = page.read_with(cx, |p, cx| p.visit(cx));
    assert!(matches!(
        saved_visit.feed_anchor,
        Some(FeedAnchor {
            key: FeedAnchorKey::Play(_),
            ..
        })
    ));

    // Leave to Month (drops feed) then restore the saved Day visit -> uses
    // `aroundPlayId` & exact Y!
    page.update(cx, |p, cx| p.choose_when(ym(2016, 3), cx));
    wait_for(cx, "month loaded", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.restore(&saved_visit, cx));
    wait_for(cx, "day restored via aroundPlayId", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let restored_y = f32::from(play_bounds(cx, target_play).unwrap().origin.y);
    assert!(
        (restored_y - painted_y).abs() < 0.5,
        "Back/Forward restore must hit exact play + pixel offset ({painted_y} -> {restored_y})"
    );

    // Tab away and return (fresh) -> keeps exact painted Y with zero RPCs.
    let before_tab = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.seen(false, cx));
    page.update(cx, |p, cx| p.seen(true, cx));
    assert!(cx.refresh().is_ok());
    assert_eq!(asked.lock().unwrap().len(), before_tab);
    let tab_y = f32::from(play_bounds(cx, target_play).unwrap().origin.y);
    assert!((tab_y - painted_y).abs() < 0.5);

    // Library change reload (new play #140 arrives!) -> reloads via
    // `aroundPlayId` without jumping.
    page.update(cx, |p, cx| p.load_all(cx));
    wait_for(cx, "library reload finished", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let reload_y = f32::from(play_bounds(cx, target_play).unwrap().origin.y);
    assert!(
        (reload_y - painted_y).abs() < 0.5,
        "library reload must preserve exact play + pixel offset ({painted_y} -> {reload_y})"
    );
    assert_eq!(
        page.read_with(cx, |p, _| p.feed.total_plays()),
        41,
        "new play from library reload must appear in the feed"
    );
}

#[gpui::test]
fn older_hub_drops_day_visit_to_all_time_and_rejects_opening_day(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (net, _) = gated_hub(
        Vec::new(),
        Some(descriptor_with_contract(ServerRole::Hub, 19, None)),
    );
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    let synced = Rc::new(std::cell::RefCell::new(Vec::<HistoryWhen>::new()));
    let synced_out = Rc::clone(&synced);
    let _sub = cx.update(|cx| {
        cx.subscribe(&page, move |_, event, _| {
            if let HistoryEvent::Sync(v) = event {
                synced_out.borrow_mut().push(v.when);
            }
        })
    });
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "v19 river", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);

    let visit = HistoryVisit {
        what: HistoryWhat::All,
        when: ymd(2016, 3, 4),
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists::default(),
        top: 0.,
        feed_anchor: Some(FeedAnchor {
            key: FeedAnchorKey::Play(play_id_of(1)),
            session_key: None,
            play_ms: None,
            offset: 12.,
        }),
    };
    page.update(cx, |p, cx| p.restore(&visit, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);
    assert_eq!(synced.borrow().as_slice(), &[HistoryWhen::AllTime]);
}

#[gpui::test]
fn day_strip_click_selected_returns_to_month_and_closed_month_opens_first_active_day(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let year_span = span_json(
        30,
        3,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] },
            { "period": "2016-11-08", "plays": 10, "days": 1, "layers": [] },
            { "period": "2016-11-12", "plays": 10, "days": 1, "layers": [] }
        ]),
    );

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply("history.span:day:year", year_span),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![dense_session(1, "2016-03-04", 10, 3)], None, None, 1),
        ),
        // Clicking closed Nov in Day view opens Nov's first active day (2016-11-08):
        reply(
            "history.sessions:date",
            sessions_page_json(vec![dense_session(20, "2016-11-08", 10, 3)], None, None, 1),
        ),
        // Clicking selected day 8 returns to Month(2016, 11):
        reply(
            "history.span:day_hour:month",
            span_json(
                20,
                2,
                1,
                serde_json::json!([
                    { "period": "2016-11-08", "plays": 10, "days": 1, "layers": [] },
                    { "period": "2016-11-12", "plays": 10, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "mar 4 loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-strip-day-on").is_some());

    // Click closed month Nov -> opens 2016-11-08 (first active day of Nov).
    let nov_slot = cx.debug_bounds("history-strip-month-2016-11").unwrap();
    cx.simulate_click(nov_slot.center(), gpui::Modifiers::none());
    wait_for(cx, "nov 8 loaded", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2016, 11, 8));
    assert!(cx.refresh().is_ok());

    // Click the already-selected day 8 -> returns to Month(2016, 11).
    let day_8 = cx.debug_bounds("history-strip-day-8").unwrap();
    cx.simulate_click(day_8.center(), gpui::Modifiers::none());
    wait_for(cx, "returned to month nov", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), ym(2016, 11));
}

#[gpui::test]
fn day_steps_across_silent_year_gap_and_play_row_subject_keeps_day(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let mut span_2018 = span_json(
        10,
        1,
        1,
        serde_json::json!([
            { "period": "2018-03-02", "plays": 10, "days": 1, "layers": [] }
        ]),
    );
    span_2018["previousDate"] = serde_json::json!("2016-11-08");
    let span_2016 = span_json(
        10,
        2,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 4, "days": 1, "layers": [] },
            { "period": "2016-11-08", "plays": 6, "days": 1, "layers": [] }
        ]),
    );
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open 2018-03-02
        reply("history.span:day:year", span_2018),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![dense_session(1, "2018-03-02", 10, 3)], None, None, 1),
        ),
        // Step earlier across silent 2017 -> fetches 2016 daily span -> lands on 2016-11-08!
        reply("history.span:day:year", span_2016.clone()),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![dense_session(20, "2016-11-08", 10, 30)], None, None, 1),
        ),
        // Choosing artist from play row keeps Day(2016-11-08) and reloads feed
        // scoped to Alder anchored around the reading play!
        reply("history.span:month", month_span_json(6, 1, "2016-11", 1)),
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:around",
            sessions_page_json(vec![dense_session(20, "2016-11-08", 10, 30)], None, None, 1),
        ),
        // Back to All music reloads All music around the saved anchor:
        reply(
            "history.sessions:around",
            sessions_page_json(vec![dense_session(20, "2016-11-08", 10, 30)], None, None, 1),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2018, 3, 2), cx));
    wait_for(cx, "2018-03-02 loaded", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.can_step(-1) && !p.can_step(1)));

    // Step earlier crosses silent 2017 into 2016-11-08 (last active day of 2016).
    page.update(cx, |p, cx| p.step_when(-1, cx));
    wait_for(cx, "stepped across gap to 2016-11-08", |cx| {
        is_idle(&page, cx) && page.read_with(cx, |p, _| p.when == ymd(2016, 11, 8))
    });
    assert!(cx.refresh().is_ok());

    // Scroll partway down 2016-11-08, then choose an artist from a play row:
    page.read_with(cx, |p, _| p.scroll.clone())
        .update(cx, |s, cx| s.jump(220., 800., cx));
    let top_before = page.read_with(cx, |p, cx| p.scroll.read(cx).top());
    assert!(top_before > 100.);
    let visit_before = page.read_with(cx, |p, cx| p.visit(cx));

    let alder = artist_what("Alder", None);
    page.update(cx, |p, cx| p.choose_what(alder.clone(), false, cx));
    wait_for(cx, "play row artist chosen at day", |cx| is_idle(&page, cx));
    let last_session_params = asked
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(m, _)| m == "history.sessions")
        .unwrap()
        .1
        .clone();
    assert_eq!(
        last_session_params["scope"]["subject"],
        serde_json::to_value(alder.subject().unwrap()).unwrap(),
        "choosing music at a Day must reload the feed with scope.subject set"
    );
    assert!(last_session_params.get("aroundPlayId").is_some());
    page.read_with(cx, |p, cx| {
        assert_eq!(p.when, ymd(2016, 11, 8));
        assert_eq!(p.what, alder);
        assert_eq!(p.feed.what, alder);
        assert!(p.feed.settled);
        assert!((p.scroll.read(cx).top() - top_before).abs() < 0.5);
    });

    // Restoring Back to All music reloads All music around the saved anchor.
    page.update(cx, |p, cx| p.restore(&visit_before, cx));
    wait_for(cx, "restored All music at 2016-11-08", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, cx| {
        assert_eq!(p.what, HistoryWhat::All);
        assert_eq!(p.feed.what, HistoryWhat::All);
        assert!((p.scroll.read(cx).top() - top_before).abs() < 0.5);
    });
}

#[gpui::test]
fn day_steppers_wait_for_current_year_span_and_stay_disabled_on_failure(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_2016 = span_json(
        20,
        2,
        1,
        serde_json::json!([
            { "period": "2016-03-10", "plays": 10, "days": 1, "layers": [] },
            { "period": "2016-03-20", "plays": 10, "days": 1, "layers": [] },
        ]),
    );

    // Part 1: direct restore to 2016-03-10 while 2016's daily span is gated.
    let (rel_2016, gate_2016) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        GatedReply {
            method: "history.span:day:year",
            outcome: Ok(span_2016.clone()),
            gate: Some(gate_2016),
        },
        reply(
            "history.sessions:date",
            sessions_page_json(vec![dense_session(1, "2016-03-10", 10, 4)], None, None, 1),
        ),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![dense_session(20, "2016-03-20", 10, 4)], None, None, 1),
        ),
    ];
    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, vcx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    link.update(vcx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(vcx, "all time loaded", |cx| is_idle(&page, cx));

    let visit = HistoryVisit {
        when: ymd(2016, 3, 10),
        ..HistoryVisit::default()
    };
    page.update(vcx, |p, cx| p.restore(&visit, cx));
    wait_for(vcx, "feed settled while 2016 span still gated", |cx| {
        page.read_with(cx, |p, _| p.feed.settled && p.year_river.is_reading())
    });
    page.read_with(vcx, |p, _| {
        assert!(
            !p.can_step(-1) && !p.can_step(1),
            "day steppers must stay disabled until the current year's span is loaded"
        );
    });

    let _ = rel_2016.send(());
    wait_for(vcx, "2016 span loaded", |cx| is_idle(&page, cx));
    page.read_with(vcx, |p, _| {
        assert!(!p.can_step(-1));
        assert!(p.can_step(1));
    });
    page.update(vcx, |p, cx| p.step_when(1, cx));
    wait_for(vcx, "stepped to 2016-03-20 in same year", |cx| {
        is_idle(&page, cx)
    });
    assert_eq!(page.read_with(vcx, |p, _| p.when), ymd(2016, 3, 20));

    // Part 2: 2016's daily span fails -> steppers stay disabled; after retry they enable.
    let replies_fail = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        err_reply("history.span:day:year", ErrorCode::Internal, "span down"),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![dense_session(1, "2016-03-10", 10, 4)], None, None, 1),
        ),
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![dense_session(20, "2016-03-20", 10, 4)], None, None, 1),
        ),
    ];
    let (net2, _) = gated_hub(replies_fail, None);
    let link2 = cx.update(crate::link::unlinked);
    let (page2, cx2) = cx.add_window_view(|_, cx| shown_page(&link2, cx));
    link2.update(cx2, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net2))));
    wait_for(cx2, "all time loaded", |cx| is_idle(&page2, cx));
    page2.update(cx2, |p, cx| p.restore(&visit, cx));
    wait_for(cx2, "failed year span settled", |cx| is_idle(&page2, cx));
    page2.read_with(cx2, |p, _| {
        assert!(p.year_span_problem().is_some());
        assert!(
            !p.can_step(-1) && !p.can_step(1),
            "failed year span must keep day steppers disabled instead of skipping to 2018"
        );
    });
    page2.update(cx2, |p, cx| p.retry_year_span(cx));
    wait_for(cx2, "retried year span loaded", |cx| is_idle(&page2, cx));
    assert!(page2.read_with(cx2, |p, _| p.can_step(1)));
    page2.update(cx2, |p, cx| p.step_when(1, cx));
    wait_for(cx2, "stepped after retry to 2016-03-20", |cx| {
        is_idle(&page2, cx)
    });
    assert_eq!(page2.read_with(cx2, |p, _| p.when), ymd(2016, 3, 20));
}

#[gpui::test]
fn live_restore_honours_saved_anchor_offset_and_reading_line_switches_day(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_2016 = span_json(
        40,
        2,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 20, "days": 1, "layers": [] },
            { "period": "2016-03-05", "plays": 20, "days": 1, "layers": [] },
        ]),
    );
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:date",
            sessions_page_json(
                vec![
                    dense_session(1, "2016-03-04", 10, 20),
                    dense_session(50, "2016-03-05", 10, 20),
                ],
                None,
                None,
                1,
            ),
        ),
    ];
    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(600.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());

    // Reading-line offset (40pt) decides when the observer switches `when` to Mar 5.
    let y_mar5 = page.read_with(cx, |p, _| {
        p.feed
            .offset_of(&FeedAnchorKey::Day(
                CalendarDate::parse_ymd("2016-03-05").unwrap(),
            ))
            .unwrap()
    });
    let scroll = page.read_with(cx, |p, _| p.scroll.clone());
    let above_line = y_mar5 - feed::READING_LINE_OFFSET - 2.;
    scroll.update(cx, |s, cx| s.jump(above_line - s.top(), 600., cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2016, 3, 4));
    scroll.update(cx, |s, cx| s.jump(4., 600., cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2016, 3, 5));

    // Capture a visit with a non-zero play anchor offset (17pt inside play #10),
    // scroll away, then live-restore and verify exact offset with zero RPCs.
    let y_p10 = page.read_with(cx, |p, _| {
        p.feed
            .offset_of(&FeedAnchorKey::Play(play_id_of(10)))
            .unwrap()
    });
    let saved_top = y_p10 + 17.;
    scroll.update(cx, |s, cx| s.jump(saved_top - s.top(), 600., cx));
    let visit = page.read_with(cx, |p, cx| p.visit(cx));
    assert!(matches!(
        &visit.feed_anchor,
        Some(FeedAnchor { key, offset, .. })
            if *key == FeedAnchorKey::Play(play_id_of(10)) && (*offset + 17.).abs() < 0.5
    ));

    scroll.update(cx, |s, cx| s.jump(y_mar5 - s.top(), 600., cx));
    let calls_before = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.restore(&visit, cx));
    assert_eq!(
        asked.lock().unwrap().len(),
        calls_before,
        "live restore inside loaded feed must issue zero RPCs"
    );
    let restored_top = page.read_with(cx, |p, cx| p.scroll.read(cx).top());
    assert!(
        (restored_top - saved_top).abs() < 0.5,
        "live restore must honour saved offset ({saved_top} vs {restored_top})"
    );
}

#[gpui::test]
fn long_session_3000_plays_bounded_both_ends_and_early_stop_never_complete(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    const TOTAL: usize = 3_000;
    const MAX_PLAYS_BOUND: usize = 1_200;

    let play_id_u32 = |i: usize| -> PlayId {
        let mut bytes = [0u8; 16];
        bytes[12..16].copy_from_slice(&(i as u32 + 1).to_be_bytes());
        Id::from_bytes(bytes).into()
    };
    let play_ms = |i: usize| -> i64 { day_ms("2016-03-04", 0, 0) + (i as i64) * 20_000 };
    let make_play_json = move |i: usize| -> Value {
        let pid = play_id_u32(i);
        let start = play_id_u32(0);
        let mins = (i * 20) / 60;
        let day_idx = mins / (24 * 60);
        let date = format!("2016-03-{:02}", 4 + day_idx);
        let hour = ((mins / 60) % 24) as u32;
        serde_json::to_value(HistorySessionPlay {
            play: ritornel_contract::HistoryPlay {
                play: ritornel_contract::Play {
                    play_id: pid,
                    played_at_ms: Some(play_ms(i)),
                    local_date: Some(date),
                    local_hour: Some(hour),
                    zone_name: Some("UTC".into()),
                    utc_offset_minutes: Some(0),
                    clock_basis: "server_wall".into(),
                    track: ritornel_contract::PlayedTrack {
                        track_id: None,
                        recording_id: None,
                        title: Some(format!("Track {i}")),
                        artist: Some("Alder".into()),
                        album: Some("Marathon".into()),
                        song_subject: None,
                        artist_subject: None,
                        album_subject: None,
                        image_id: None,
                        dominant_color: None,
                    },
                    played_ms: Some(20_000),
                    duration_ms: Some(20_000),
                    outcome: ritornel_contract::PlayOutcome::Listened,
                    counts: true,
                    excluded: false,
                    captures: Vec::new(),
                },
                session_start: i == 0,
                session_start_play_id: Some(start),
                first_song_play: false,
                first_artist_play: false,
            },
            position: Some(i as u64),
            omitted_before: None,
            matched: None,
        })
        .unwrap()
    };

    // Simulated server handling `history.sessions` (middle 50 plays) and `history.session`
    // (`before`/`after` 500-play pages) for a 3,000-play session.
    let (send, mut calls) = tokio::sync::mpsc::channel::<String>(64);
    let (answer, receive) = tokio::sync::mpsc::channel::<String>(64);
    let _guard = crate::net::rt().enter();
    let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
    let all_ids: Vec<PlayId> = (0..TOTAL).map(play_id_u32).collect();
    let all_ids_bg = all_ids.clone();
    crate::net::rt().spawn(async move {
        while let Some(text) = calls.recv().await {
            let Ok(Frame::Request(req)) = Frame::decode(&text) else {
                continue;
            };
            let params = req.params.clone().unwrap_or(Value::Null);
            let result = match req.method.as_str() {
                "history.span" => {
                    if params["by"] == "month" {
                        Ok(two_year_gap_span_json(1))
                    } else {
                        let bucket = serde_json::json!({
                            "period": "2016-03-04",
                            "plays": TOTAL as u64,
                            "days": 1,
                            "layers": [],
                        });
                        Ok(span_json(TOTAL as u64, 1, 1, serde_json::json!([bucket])))
                    }
                }
                "history.artists" => {
                    Ok(serde_json::json!({ "artists": [], "total": 0, "libraryRevision": 1 }))
                }
                "history.albums" => {
                    Ok(serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 }))
                }
                "history.songs" => {
                    Ok(serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }))
                }
                "history.sessions" => {
                    let mid: Vec<Value> = (1475..1525).map(&make_play_json).collect();
                    Ok(sessions_page_json(
                        vec![serde_json::json!({
                            "sessionStartPlayId": play_id_u32(0).to_string(),
                            "playCount": TOTAL as u64,
                            "startedAtMs": play_ms(0),
                            "endedAtMs": play_ms(TOTAL - 1),
                            "omittedBefore": 1475,
                            "omittedAfter": 1475,
                            "plays": mid,
                        })],
                        None,
                        None,
                        1,
                    ))
                }
                "history.session" => {
                    let limit = params["limit"].as_u64().unwrap_or(500) as usize;
                    if let Some(after_id) = params["afterPlayId"].as_str() {
                        let idx = all_ids_bg
                            .iter()
                            .position(|id| id.to_string() == after_id)
                            .unwrap();
                        let start = idx + 1;
                        let end = (start + limit).min(TOTAL);
                        let plays: Vec<Value> = (start..end).map(&make_play_json).collect();
                        let newer = (end < TOTAL).then(|| play_id_u32(end - 1).to_string());
                        Ok(serde_json::json!({
                            "sessionStartPlayId": play_id_u32(0).to_string(),
                            "playCount": TOTAL as u64,
                            "startedAtMs": play_ms(0),
                            "endedAtMs": (end == TOTAL).then(|| play_ms(TOTAL - 1)),
                            "omittedAfter": (TOTAL - end) as u64,
                            "plays": plays,
                            "newerPlayId": newer,
                            "libraryRevision": 1,
                        }))
                    } else if let Some(before_id) = params["beforePlayId"].as_str() {
                        let idx = all_ids_bg
                            .iter()
                            .position(|id| id.to_string() == before_id)
                            .unwrap();
                        let end = idx;
                        let start = end.saturating_sub(limit);
                        let plays: Vec<Value> = (start..end).map(&make_play_json).collect();
                        let older = (start > 0).then(|| play_id_u32(start).to_string());
                        Ok(serde_json::json!({
                            "sessionStartPlayId": play_id_u32(0).to_string(),
                            "playCount": TOTAL as u64,
                            "startedAtMs": play_ms(0),
                            "omittedBefore": start as u64,
                            "plays": plays,
                            "olderPlayId": older,
                            "libraryRevision": 1,
                        }))
                    } else {
                        Err(RpcError::new(ErrorCode::Internal, "missing anchor"))
                    }
                }
                _ => Err(RpcError::new(ErrorCode::Internal, "unexpected")),
            };
            let frame = Frame::Response(Response {
                id: Some(req.id),
                outcome: result,
            })
            .encode();
            let _ = answer.send(frame).await;
        }
    });
    let net = Net::satellite(client, true);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(600.)));
    page.update(cx, |p, _| {
        p.feed.max_plays = MAX_PLAYS_BOUND;
        p.feed.trim_guard = 200.;
    });
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time loaded", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "middle of 3000-play session loaded", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());

    let assert_invariants = |page: &Entity<HistoryPage>, cx: &mut gpui::VisualTestContext| {
        page.read_with(cx, |p, _| {
            let total_loaded = p.feed.total_plays();
            assert!(
                total_loaded <= MAX_PLAYS_BOUND,
                "loaded plays {total_loaded} exceeded bound {MAX_PLAYS_BOUND}"
            );
            let s = &p.feed.pages[0].sessions[0].session;
            let before = s.omitted_before.unwrap() as usize;
            let after = s.omitted_after.unwrap() as usize;
            assert_eq!(before + s.plays.len() + after, TOTAL);
            let got: Vec<PlayId> = s.plays.iter().map(|e| e.play.play.play_id).collect();
            assert_eq!(got, all_ids[before..before + s.plays.len()]);
        });
    };
    assert_invariants(&page, cx);

    // Open `After` once -> expands exactly ONE page (500 plays), leaving 975 remaining
    // (early stop never shows complete!).
    let key = page.read_with(cx, |p, _| p.feed.pages[0].sessions[0].key);
    page.update(cx, |p, cx| p.expand_session(key, GapTarget::After, cx));
    wait_for(cx, "first after page loaded", |cx| is_idle(&page, cx));
    assert_invariants(&page, cx);
    page.read_with(cx, |p, _| {
        let s = &p.feed.pages[0].sessions[0].session;
        assert_eq!(s.omitted_before, Some(1475));
        assert_eq!(s.omitted_after, Some(975));
    });

    // Scroll down to the true bottom end of the 3,000-play session.
    let scroll = page.read_with(cx, |p, _| p.scroll.clone());
    for _ in 0..10 {
        let (done, bottom_y) = page.read_with(cx, |p, _| {
            let s = &p.feed.pages[0].sessions[0].session;
            (s.omitted_after == Some(0), p.feed.total_height)
        });
        if done {
            break;
        }
        scroll.update(cx, |s, cx| s.jump(bottom_y - s.top(), 600., cx));
        wait_for(cx, "scrolling down 3000-play session", |cx| {
            is_idle(&page, cx)
        });
        assert_invariants(&page, cx);
    }
    page.read_with(cx, |p, _| {
        let s = &p.feed.pages[0].sessions[0].session;
        assert_eq!(s.omitted_after, Some(0));
        assert_eq!(
            s.plays.last().unwrap().play.play.play_id,
            all_ids[TOTAL - 1]
        );
        assert!(s.omitted_before.unwrap() >= (TOTAL - MAX_PLAYS_BOUND) as u64);
    });

    // Scroll all the way back up to the true start of the 3,000-play session.
    for _ in 0..12 {
        let done = page.read_with(cx, |p, _| {
            p.feed.pages[0].sessions[0].session.omitted_before == Some(0)
        });
        if done {
            break;
        }
        scroll.update(cx, |s, cx| s.jump(-s.top(), 600., cx));
        wait_for(cx, "scrolling up 3000-play session", |cx| {
            is_idle(&page, cx)
        });
        assert_invariants(&page, cx);
    }
    page.read_with(cx, |p, _| {
        let s = &p.feed.pages[0].sessions[0].session;
        assert_eq!(s.omitted_before, Some(0));
        assert_eq!(s.plays.first().unwrap().play.play.play_id, all_ids[0]);
        assert!(s.omitted_after.unwrap() >= (TOTAL - MAX_PLAYS_BOUND) as u64);
    });
}

#[gpui::test]
fn failed_or_early_stopped_session_expansion_never_marks_complete_and_unknown_start_anchors(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_2016 = span_json(
        20,
        2,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 10, "days": 1, "layers": [] },
            { "period": "2016-03-05", "plays": 10, "days": 1, "layers": [] },
        ]),
    );
    // Truncated overnight session whose start is initially unknown (`startedAtMs: None`,
    // `omittedBefore: None`), filed under Mar 5 until `Before` reaches Mar 4 23:30.
    let initial_plays: Vec<Value> = (10..15)
        .map(|i| test_play_json(i, "2016-03-05", 0, u32::from(i), false, 1))
        .collect();
    let truncated = serde_json::json!({
        "omittedAfter": 50,
        "plays": initial_plays,
    });
    let mar4_plays: Vec<Value> = (1..10)
        .map(|i| test_play_json(i, "2016-03-04", 23, 30 + u32::from(i), i == 1, 1))
        .collect();

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![truncated], None, None, 1),
        ),
        // 1. After expansion fails -> omittedAfter stays Some(50), never Some(0):
        err_reply("history.session:after", ErrorCode::Internal, "busy"),
        // 2. Before expansion discovers Mar 4 start -> re-files without moving Mar 5:
        reply(
            "history.session:before",
            serde_json::json!({
                "sessionStartPlayId": play_id_of(1).to_string(),
                "startedAtMs": day_ms("2016-03-04", 23, 31),
                "plays": mar4_plays,
                "libraryRevision": 1
            }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(600.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 5), cx));
    wait_for(cx, "truncated overnight session loaded", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());

    let mar4 = CalendarDate::parse_ymd("2016-03-04").unwrap();
    let mar5 = CalendarDate::parse_ymd("2016-03-05").unwrap();
    let key = page.read_with(cx, |p, _| {
        let fs = &p.feed.pages[0].sessions[0];
        assert_eq!(fs.filed_date(), Some(mar5));
        fs.key
    });

    // Failed After expansion must NOT mark omitted_after as Some(0).
    page.update(cx, |p, cx| p.expand_session(key, GapTarget::After, cx));
    wait_for(cx, "failed expand settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        let fs = &p.feed.pages[0].sessions[0];
        assert_eq!(fs.session.omitted_after, Some(50));
        assert!(fs.expand_error(GapTarget::After).is_some());
        assert!(fs.expand_error(GapTarget::Before).is_none());
    });

    // Record painted Y of Mar 5 play #10, then expand Before reaching Mar 4 start:
    assert!(cx.refresh().is_ok());
    let y_before = f32::from(play_bounds(cx, play_id_of(10)).unwrap().origin.y);
    page.update(cx, |p, cx| p.expand_session(key, GapTarget::Before, cx));
    wait_for(cx, "before start discovered", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let y_after = f32::from(play_bounds(cx, play_id_of(10)).unwrap().origin.y);
    assert!(
        (y_after - y_before).abs() < 0.5,
        "re-filing under discovered start must not move plays ({y_before} -> {y_after})"
    );
    page.read_with(cx, |p, _| {
        let fs = &p.feed.pages[0].sessions[0];
        assert_eq!(fs.filed_date(), Some(mar4));
        assert_eq!(fs.session.omitted_before, Some(0));
        assert_eq!(fs.session.omitted_after, Some(50));
    });
}

fn single_play_session_json(
    id: u16,
    day: &str,
    hour: i8,
    min: i8,
    omitted_after: u64,
    play_count: u64,
) -> Value {
    serde_json::json!({
        "sessionStartPlayId": play_id_of(id).to_string(),
        "startedAtMs": day_ms(day, hour, min),
        "endedAtMs": day_ms(day, hour, min + 3),
        "playCount": play_count,
        "omittedBefore": 0,
        "omittedAfter": omitted_after,
        "plays": [test_play_json(id, day, hour as u32, min as u32, true, 0)],
    })
}

#[gpui::test]
fn day_with_all_music_and_year_spans_failed_shows_single_retry_that_retries_both(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let ses_2016 = single_play_session_json(1, "2016-03-04", 10, 0, 0, 1);
    let span_2016 = span_json(
        5,
        2,
        1,
        serde_json::json!([
            {"period": "2016-03-04", "plays": 3, "days": 1, "layers": []},
            {"period": "2016-03-05", "plays": 2, "days": 1, "layers": []}
        ]),
    );
    let replies = vec![
        // Restoring directly to Day(2016-03-04) while BOTH river & year span fail:
        err_reply("history.span:all-month", ErrorCode::Internal, "span down"),
        err_reply("history.span:day:year", ErrorCode::Internal, "span down"),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses_2016], None, None, 1),
        ),
        // Retry recovers BOTH river & year span:
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.span:day:year", span_2016),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| HistoryPage::new_dormant(&followed, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    let visit = HistoryVisit {
        when: ymd(2016, 3, 4),
        ..HistoryVisit::default()
    };
    page.update(cx, |p, cx| p.restore(&visit, cx));
    page.update(cx, |p, cx| p.seen(true, cx));
    wait_for(
        cx,
        "day settled with both river and year span failed",
        |cx| is_idle(&page, cx),
    );
    assert!(cx.refresh().is_ok());

    // Must render the pinned retry notice (never stranded on a placeholder without retry).
    assert!(
        cx.debug_bounds("history-month-strip-notice").is_some(),
        "Day must draw a retry notice when both river and year span fail"
    );
    assert!(cx.debug_bounds("history-month-strip-placeholder").is_none());
    assert!(!page.read_with(cx, |p, _| p.can_step(1)));

    // Retrying retries BOTH all-music span (month) and year span (day) and restores strip.
    let before = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.retry_problem(ProblemSource::AllSpan, cx));
    wait_for(cx, "retry recovered both reads", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let retry_calls = &asked.lock().unwrap()[before..];
    assert!(
        retry_calls
            .iter()
            .any(|(m, p)| m == "history.span" && p["by"] == "month")
    );
    assert!(
        retry_calls
            .iter()
            .any(|(m, p)| m == "history.span" && p["by"] == "day")
    );
    assert!(cx.debug_bounds("history-month-strip").is_some());
    assert!(page.read_with(cx, |p, _| p.can_step(1)));
}

#[gpui::test]
fn jumping_in_window_from_silent_day_does_not_resurrect_empty_notice_on_edge_load(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let span_2016 = span_json(
        4,
        3,
        1,
        serde_json::json!([
            {"period": "2016-03-03", "plays": 1, "days": 1, "layers": []},
            {"period": "2016-03-05", "plays": 1, "days": 1, "layers": []},
            {"period": "2016-03-06", "plays": 2, "days": 1, "layers": []}
        ]),
    );
    let c = |b: u16, day: &str| {
        serde_json::json!({
            "playedAtMs": day_ms(day, 10, 0),
            "playId": play_id_of(b).to_string()
        })
    };
    let ses = |base: u16, day: &str| {
        let plays: Vec<Value> = (0..25u16)
            .map(|j| test_play_json(base * 30 + j + 1, day, 10, u32::from(j), j == 0, 1))
            .collect();
        serde_json::json!({
            "sessionStartPlayId": play_id_of(base * 30 + 1).to_string(),
            "startedAtMs": day_ms(day, 10, 0),
            "endedAtMs": day_ms(day, 10, 24),
            "playCount": 25,
            "omittedBefore": 0,
            "omittedAfter": 0,
            "plays": plays,
        })
    };
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Land on silent Mar 4 with older Mar 3 and newer Mar 5:
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:date",
            sessions_page_json(
                Vec::new(),
                Some(c(1, "2016-03-03")),
                Some(c(2, "2016-03-05")),
                1,
            ),
        ),
        reply(
            "history.sessions:before",
            sessions_page_json(
                vec![ses(1, "2016-03-03")],
                None,
                Some(c(2, "2016-03-05")),
                1,
            ),
        ),
        reply(
            "history.sessions:after",
            sessions_page_json(
                vec![ses(2, "2016-03-05")],
                Some(c(1, "2016-03-03")),
                Some(c(3, "2016-03-06")),
                1,
            ),
        ),
        // Subsequent newer edge load (Mar 6) after jumping in-window to Mar 5:
        reply(
            "history.sessions:after",
            sessions_page_json(
                vec![ses(3, "2016-03-06")],
                Some(c(2, "2016-03-05")),
                None,
                1,
            ),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "silent day + neighbours loaded", |cx| {
        is_idle(&page, cx)
    });
    assert!(page.read_with(cx, |p, _| p.feed.empty_day.is_some()));

    // Jump within the loaded window to Mar 5 (triggers Mar 6 newer edge load):
    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 5), cx));
    wait_for(cx, "jumped to Mar 5 and loaded Mar 6 edge", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, _| {
        assert_eq!(p.feed.empty_day, None, "old empty day must not resurrect");
        assert_eq!(p.feed.landed_empty_day, None);
        assert!(
            !p.feed
                .items
                .iter()
                .any(|it| matches!(it, FeedItem::EmptyDayNotice { .. }))
        );
    });
}

#[gpui::test]
fn session_expand_no_progress_empty_or_same_cursor_stops_prefetch_until_click(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let span_2016 = span_json(
        5,
        1,
        1,
        serde_json::json!([{"period": "2016-03-04", "plays": 5, "days": 1, "layers": []}]),
    );
    let ses = single_play_session_json(10, "2016-03-04", 12, 0, 20, 21);
    let same_id = play_id_of(10).to_string();
    let next_id = play_id_of(11).to_string();
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses], None, None, 1),
        ),
        // Case 1: empty page with non-null anchor -> no progress -> recoverable error:
        reply(
            "history.session:after",
            serde_json::json!({
                "sessionStartPlayId": play_id_of(10).to_string(),
                "playCount": 21,
                "plays": [],
                "olderPlayId": null,
                "newerPlayId": next_id,
                "omittedAfter": 20,
                "libraryRevision": 1
            }),
        ),
        // Case 2: non-empty page whose returned anchor equals the sent anchor -> no progress:
        reply(
            "history.session:after",
            serde_json::json!({
                "sessionStartPlayId": play_id_of(10).to_string(),
                "playCount": 21,
                "plays": [test_play_json(11, "2016-03-04", 12, 1, false, 1)],
                "olderPlayId": null,
                "newerPlayId": same_id,
                "omittedAfter": 19,
                "libraryRevision": 1
            }),
        ),
        // Case 3: explicit click retry recovers when server returns terminal page:
        reply(
            "history.session:after",
            serde_json::json!({
                "sessionStartPlayId": play_id_of(10).to_string(),
                "playCount": 2,
                "plays": [test_play_json(11, "2016-03-04", 12, 1, false, 1)],
                "olderPlayId": null,
                "newerPlayId": null,
                "omittedAfter": 0,
                "libraryRevision": 1
            }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
    let key = page.read_with(cx, |p, _| p.feed.pages[0].sessions[0].key);

    // 1. Empty page with cursor -> error recorded, scroll prefetch does NOT re-call.
    page.update(cx, |p, cx| p.expand_session(key, GapTarget::After, cx));
    wait_for(cx, "empty expand settled", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| {
        p.feed.pages[0].sessions[0]
            .expand_error(GapTarget::After)
            .is_some()
    }));
    let count_after_1 = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "history.session")
        .count();
    page.update(cx, |p, cx| p.maybe_prefetch_feed(0., 700., cx));
    cx.run_until_parked();
    assert_eq!(
        asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "history.session")
            .count(),
        count_after_1,
        "scroll prefetch must not loop after an empty non-terminal page"
    );

    // 2. Same cursor returned -> error recorded, scroll prefetch does NOT re-call.
    page.update(cx, |p, cx| p.expand_session(key, GapTarget::After, cx));
    wait_for(cx, "same-cursor expand settled", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| {
        p.feed.pages[0].sessions[0]
            .expand_error(GapTarget::After)
            .is_some()
    }));
    let count_after_2 = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "history.session")
        .count();
    page.update(cx, |p, cx| p.maybe_prefetch_feed(0., 700., cx));
    cx.run_until_parked();
    assert_eq!(
        asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "history.session")
            .count(),
        count_after_2,
        "scroll prefetch must not loop after a repeated cursor"
    );

    // 3. Explicit click retry completes cleanly.
    page.update(cx, |p, cx| p.expand_session(key, GapTarget::After, cx));
    wait_for(cx, "final expand settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        let fs = &p.feed.pages[0].sessions[0];
        assert!(fs.expand_error(GapTarget::After).is_none());
        assert_eq!(fs.session.omitted_after, Some(0));
    });
}

#[gpui::test]
fn clicking_play_row_song_or_album_leaves_album_artist_unset_until_about_arrives(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let guest_sub = HistorySubject::Artist {
        artist_id: None,
        key: Some("guest".into()),
    };
    let album_sub = HistorySubject::Album {
        album: None,
        artist_key: Some("compilation".into()),
        key: Some("anthology".into()),
    };
    let song_sub = HistorySubject::Song {
        recording_id: None,
        artist_key: Some("guest".into()),
        title_key: Some("duet".into()),
    };
    let mut play = test_play_json(1, "2016-03-04", 10, 0, true, 1);
    play["track"]["title"] = serde_json::json!("Duet");
    play["track"]["artist"] = serde_json::json!("Guest Artist");
    play["track"]["album"] = serde_json::json!("Anthology");
    play["track"]["artistSubject"] = serde_json::to_value(&guest_sub).unwrap();
    play["track"]["albumSubject"] = serde_json::to_value(&album_sub).unwrap();
    play["track"]["songSubject"] = serde_json::to_value(&song_sub).unwrap();
    let ses = serde_json::json!({
        "sessionStartPlayId": play_id_of(1).to_string(),
        "startedAtMs": day_ms("2016-03-04", 10, 0),
        "endedAtMs": day_ms("2016-03-04", 10, 3),
        "playCount": 1,
        "omittedBefore": 0,
        "omittedAfter": 0,
        "plays": [play],
    });
    let span_2016 = span_json(
        1,
        1,
        1,
        serde_json::json!([{"period": "2016-03-04", "plays": 1, "days": 1, "layers": []}]),
    );
    let (rel_song_span, gate_song_span) = oneshot::channel();
    let (rel_album_span, gate_album_span) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply("history.span:day:year", span_2016.clone()),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses.clone()], None, None, 1),
        ),
        // Clicking song -> gate spans so we inspect initial album crumb before about lands:
        GatedReply {
            method: "history.span:month",
            outcome: Ok(month_span_json(1, 1, "2016-03", 1)),
            gate: Some(gate_song_span),
        },
        reply("history.span:day:year", span_2016.clone()),
        reply(
            "history.sessions:around",
            sessions_page_json(vec![ses.clone()], None, None, 1),
        ),
        // Clicking album -> gate spans so we inspect initial artist crumb before about lands:
        GatedReply {
            method: "history.span:month",
            outcome: Ok(month_span_json(1, 1, "2016-03", 1)),
            gate: Some(gate_album_span),
        },
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:around",
            sessions_page_json(vec![ses], None, None, 1),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());

    // Click song title on the play row: album crumb's artist must be None (not Guest Artist).
    let row_box = play_bounds(cx, play_id_of(1)).unwrap();
    let song_pt = gpui::point(row_box.origin.x + px(140.), row_box.center().y);
    cx.simulate_click(song_pt, gpui::Modifiers::none());
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        let chosen = p.what.chosen().unwrap();
        assert_eq!(chosen.subject, song_sub);
        assert!(
            chosen.album.as_ref().unwrap().artist.is_none(),
            "clicking a play row song must leave its album crumb's artist unset"
        );
    });
    let _ = rel_song_span.send(());
    wait_for(cx, "song spans settled", |cx| is_idle(&page, cx));

    // Click album name on the play row: album's artist must be None until about supplies it.
    let album_pt = gpui::point(row_box.origin.x + px(780.), row_box.center().y);
    cx.simulate_click(album_pt, gpui::Modifiers::none());
    cx.run_until_parked();
    page.read_with(cx, |p, _| {
        let chosen = p.what.chosen().unwrap();
        assert_eq!(chosen.subject, album_sub);
        assert!(
            chosen.artist.is_none(),
            "clicking a play row album must leave its artist crumb unset for about"
        );
    });
    let _ = rel_album_span.send(());
    wait_for(cx, "album spans settled", |cx| is_idle(&page, cx));
}

#[gpui::test]
fn cross_year_day_step_uses_year_span_adjacent_dates_without_all_music_span(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let mut span_2016 = span_json(
        3,
        1,
        1,
        serde_json::json!([{"period": "2016-03-04", "plays": 3, "days": 1, "layers": []}]),
    );
    span_2016["nextDate"] = serde_json::json!("2018-02-10");
    let mut span_2018 = span_json(
        4,
        1,
        1,
        serde_json::json!([{"period": "2018-02-10", "plays": 4, "days": 1, "layers": []}]),
    );
    span_2018["previousDate"] = serde_json::json!("2016-03-04");
    let ses_2016 = single_play_session_json(1, "2016-03-04", 10, 0, 0, 1);
    let ses_2018 = single_play_session_json(2, "2018-02-10", 10, 0, 0, 1);
    let replies = vec![
        err_reply("history.span:all-month", ErrorCode::Internal, "span down"),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses_2016], None, None, 1),
        ),
        reply("history.span:day:year", span_2018),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses_2018], None, None, 1),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "2016-03-04 loaded", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert!(p.all_span.is_none());
        assert_eq!(p.step_target(-1), None);
        assert_eq!(p.step_target(1), Some(ymd(2018, 2, 10)));
    });

    page.update(cx, |p, cx| p.step_when(1, cx));
    wait_for(cx, "stepped across years to 2018-02-10", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, _| {
        assert_eq!(p.when, ymd(2018, 2, 10));
        assert_eq!(p.step_target(-1), Some(ymd(2016, 3, 4)));
        assert_eq!(p.step_target(1), None);
    });
}

#[gpui::test]
fn jumping_in_window_after_evicting_empty_day_notice_does_not_resurrect_it(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let span_2016 = span_json(
        5,
        5,
        1,
        serde_json::json!([
            {"period": "2016-03-03", "plays": 1, "days": 1, "layers": []},
            {"period": "2016-03-05", "plays": 1, "days": 1, "layers": []},
            {"period": "2016-03-06", "plays": 1, "days": 1, "layers": []},
            {"period": "2016-03-07", "plays": 1, "days": 1, "layers": []},
            {"period": "2016-03-08", "plays": 1, "days": 1, "layers": []}
        ]),
    );
    let c = |b: u16, day: &str| {
        serde_json::json!({
            "playedAtMs": day_ms(day, 10, 0),
            "playId": play_id_of(b).to_string()
        })
    };
    let ses = |base: u16, day: &str| {
        let plays: Vec<Value> = (0..25u16)
            .map(|j| test_play_json(base * 30 + j + 1, day, 10, u32::from(j), j == 0, 1))
            .collect();
        serde_json::json!({
            "sessionStartPlayId": play_id_of(base * 30 + 1).to_string(),
            "startedAtMs": day_ms(day, 10, 0),
            "endedAtMs": day_ms(day, 10, 24),
            "playCount": 25,
            "omittedBefore": 0,
            "omittedAfter": 0,
            "plays": plays,
        })
    };
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply("history.span:day:year", span_2016),
        // Land on silent Mar 4 with neighbours Mar 3 and Mar 5:
        reply(
            "history.sessions:date",
            sessions_page_json(
                Vec::new(),
                Some(c(1, "2016-03-03")),
                Some(c(2, "2016-03-05")),
                1,
            ),
        ),
        reply(
            "history.sessions:before",
            sessions_page_json(
                vec![ses(1, "2016-03-03")],
                None,
                Some(c(2, "2016-03-05")),
                1,
            ),
        ),
        reply(
            "history.sessions:after",
            sessions_page_json(
                vec![ses(2, "2016-03-05")],
                Some(c(1, "2016-03-03")),
                Some(c(3, "2016-03-06")),
                1,
            ),
        ),
        // Load two more newer pages so trimming evicts Mar 3 and the Mar 4 notice:
        reply(
            "history.sessions:after",
            sessions_page_json(
                vec![ses(3, "2016-03-06")],
                Some(c(2, "2016-03-05")),
                Some(c(4, "2016-03-07")),
                1,
            ),
        ),
        reply(
            "history.sessions:after",
            sessions_page_json(
                vec![ses(4, "2016-03-07")],
                Some(c(3, "2016-03-06")),
                Some(c(5, "2016-03-08")),
                1,
            ),
        ),
        reply(
            "history.sessions:after",
            sessions_page_json(
                vec![ses(5, "2016-03-08")],
                Some(c(4, "2016-03-07")),
                None,
                1,
            ),
        ),
        // After jumping in-window to Mar 6, loading older edges brings Mar 5 and Mar 3 back:
        reply(
            "history.sessions:before",
            sessions_page_json(
                vec![ses(2, "2016-03-05")],
                Some(c(1, "2016-03-03")),
                Some(c(3, "2016-03-06")),
                1,
            ),
        ),
        reply(
            "history.sessions:before",
            sessions_page_json(
                vec![ses(1, "2016-03-03")],
                None,
                Some(c(2, "2016-03-05")),
                1,
            ),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| {
        p.feed.max_pages = 3;
        p.feed.trim_guard = 0.;
        p.choose_when(ymd(2016, 3, 4), cx);
    });
    wait_for(cx, "silent day + neighbours loaded", |cx| {
        is_idle(&page, cx)
    });
    assert!(page.read_with(cx, |p, _| p.feed.empty_day.is_some()));

    // Scroll to the bottom so newer pages load and evict Mar 3 + Mar 4 empty notice.
    for _ in 0..4 {
        assert!(cx.refresh().is_ok());
        let bottom = page.read_with(cx, |p, _| p.feed.total_height);
        page.update(cx, |p, cx| {
            let content_h = p.day_content_height();
            p.scroll
                .update(cx, |s, _| s.set_top_with_height(bottom, content_h));
            let top = p.scroll.read(cx).top();
            p.maybe_prefetch_feed(top, p.last_viewport, cx);
        });
        wait_for(cx, "newer page settled", |cx| is_idle(&page, cx));
    }
    page.read_with(cx, |p, _| {
        assert_eq!(
            p.feed.empty_day, None,
            "distant empty-day notice must be evicted before the in-window jump"
        );
        assert_eq!(
            p.feed.landed_empty_day,
            CalendarDate::parse_ymd("2016-03-04")
        );
    });

    // Jump in-window to a loaded day (Mar 6); this must clear landed_empty_day
    // unconditionally even though empty_day was already evicted.
    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 6), cx));
    wait_for(cx, "in-window jump settled", |cx| is_idle(&page, cx));
    // Scroll to the top so older edges covering Mar 5 and Mar 3 load back into the window.
    for _ in 0..2 {
        page.update(cx, |p, cx| {
            let content_h = p.day_content_height();
            p.scroll
                .update(cx, |s, _| s.set_top_with_height(0., content_h));
            p.maybe_prefetch_feed(0., 700., cx);
        });
        wait_for(cx, "older edge settled", |cx| is_idle(&page, cx));
    }

    page.read_with(cx, |p, _| {
        let loaded_dates: Vec<_> = p
            .feed
            .pages
            .iter()
            .filter_map(|pg| pg.sessions.first().and_then(FeedSession::filed_date))
            .collect();
        assert!(
            loaded_dates.contains(&CalendarDate::parse_ymd("2016-03-03").unwrap())
                && loaded_dates.contains(&CalendarDate::parse_ymd("2016-03-05").unwrap()),
            "older edges must span Mar 3..Mar 5 so the old day is covered: {loaded_dates:?}"
        );
        assert_eq!(
            p.feed.empty_day, None,
            "loading an older edge covering Mar 3..Mar 5 must not resurrect evicted empty day"
        );
        assert_eq!(p.feed.landed_empty_day, None);
    });
}

fn dyn_bounds(cx: &mut gpui::VisualTestContext, sel: String) -> Option<Bounds<Pixels>> {
    let leaked: &'static str = Box::leak(sel.into_boxed_str());
    cx.debug_bounds(leaked)
}

fn scoped_play_json(
    id_byte: u16,
    date: &str,
    hm: (u32, u32),
    session_start: bool,
    matched: bool,
    omitted_before: Option<u64>,
    marks: (bool, bool),
) -> Value {
    let mut v = test_play_json(id_byte, date, hm.0, hm.1, session_start, 1);
    v["matched"] = serde_json::json!(matched);
    v["firstArtistPlay"] = serde_json::json!(marks.0);
    v["firstSongPlay"] = serde_json::json!(marks.1);
    if let Some(ob) = omitted_before {
        v["omittedBefore"] = serde_json::json!(ob);
    }
    v
}

#[gpui::test]
fn subject_day_choose_clear_position_rule_and_nearest_fallback(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_2016 = span_json(
        20,
        4,
        1,
        serde_json::json!([
            { "period": "2016-03-02", "plays": 4, "days": 1, "layers": [] },
            { "period": "2016-03-03", "plays": 4, "days": 1, "layers": [] },
            { "period": "2016-03-04", "plays": 6, "days": 1, "layers": [] },
            { "period": "2016-03-14", "plays": 6, "days": 1, "layers": [] },
        ]),
    );
    let ses_mar4 = dense_session(1, "2016-03-04", 12, 16);
    let ses_mar2 = dense_session(40, "2016-03-02", 14, 4);
    let ses_mar3 = dense_session(50, "2016-03-03", 15, 4);

    let alder = artist_what("Alder", Some(0x61));
    let birch = artist_what("Birch", Some(0x62));
    let cedar = artist_what("Cedar", Some(0x63));
    let zero = artist_what("Zero", Some(0x64));

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // 1. Open All music Day 2016-03-04
        reply("history.span:day:year", span_2016.clone()),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses_mar4.clone()], None, None, 1),
        ),
        // 2. Click Alder on play #6 -> aroundPlayId succeeds, anchors & marks play #6
        reply("history.span:month", month_span_json(6, 1, "2016-03", 1)),
        reply("history.span:day:year", span_2016.clone()),
        reply(
            "history.sessions:around",
            sessions_page_json(vec![ses_mar4.clone()], None, None, 1),
        ),
        // 3. Clear music back to All -> aroundPlayId keeps same Y
        reply(
            "history.sessions:around",
            sessions_page_json(vec![ses_mar4], None, None, 1),
        ),
        // 4. Pick unrelated Birch from finder -> around NotFound -> Date empty ->
        // older (Mar 2, 2d) is closer than newer (Mar 14, 10d) -> loads older!
        reply("history.span:month", month_span_json(4, 1, "2016-03", 1)),
        reply("history.span:day:year", span_2016.clone()),
        err_reply(
            "history.sessions:around",
            ErrorCode::NotFound,
            "not in subject",
        ),
        reply(
            "history.sessions:date",
            sessions_page_json(
                Vec::new(),
                Some(cursor_of(40, day_ms("2016-03-02", 14, 0))),
                Some(cursor_of(70, day_ms("2016-03-14", 12, 0))),
                1,
            ),
        ),
        reply(
            "history.sessions:before",
            sessions_page_json(vec![ses_mar2], None, None, 1),
        ),
        // 5. From Mar 2, pick Cedar -> around NotFound -> Date empty ->
        // newer (Mar 3, 1d) is closer than older (Feb 20, 11d) -> loads newer!
        reply("history.span:month", month_span_json(4, 1, "2016-03", 1)),
        reply("history.span:day:year", span_2016.clone()),
        err_reply(
            "history.sessions:around",
            ErrorCode::NotFound,
            "not in subject",
        ),
        reply(
            "history.sessions:date",
            sessions_page_json(
                Vec::new(),
                Some(cursor_of(80, day_ms("2016-02-20", 12, 0))),
                Some(cursor_of(50, day_ms("2016-03-03", 15, 0))),
                1,
            ),
        ),
        reply(
            "history.sessions:after",
            sessions_page_json(vec![ses_mar3], None, None, 1),
        ),
        // 6. Pick zero-play subject -> around NotFound -> Date empty (no cursors) -> stays put
        reply("history.span:month", month_span_json(0, 0, "2016-03", 1)),
        reply(
            "history.span:day:year",
            span_json(0, 0, 1, serde_json::json!([])),
        ),
        err_reply("history.sessions:around", ErrorCode::NotFound, "no plays"),
        reply(
            "history.sessions:date",
            sessions_page_json(Vec::new(), None, None, 1),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(600.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "mar 4 loaded", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| p.scroll.clone())
        .update(cx, |s, cx| s.jump(160., 600., cx));
    assert!(cx.refresh().is_ok());
    let p6 = play_id_of(6);
    let y_before = f32::from(play_bounds(cx, p6).unwrap().origin.y);

    // Choose Alder at play #6 -> keeps play #6 at exact same Y and marks it!
    page.update(cx, |p, cx| p.choose_what_at_play(alder.clone(), p6, cx));
    wait_for(cx, "alder anchored on play 6", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let y_alder = f32::from(play_bounds(cx, p6).unwrap().origin.y);
    assert!((y_alder - y_before).abs() < 0.5);
    page.read_with(cx, |p, _| {
        assert_eq!(p.what, alder);
        assert_eq!(p.feed.what, alder);
        assert_eq!(p.feed.marked_play, Some(p6));
        assert_eq!(p.when, ymd(2016, 3, 4));
    });

    // Clear music -> keeps reading position at exact same Y and clears mark.
    page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
    wait_for(cx, "cleared back to All music", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let y_all = f32::from(play_bounds(cx, p6).unwrap().origin.y);
    assert!((y_all - y_alder).abs() < 0.5);
    page.read_with(cx, |p, _| {
        assert_eq!(p.what, HistoryWhat::All);
        assert_eq!(p.feed.marked_play, None);
    });

    // Pick unrelated Birch -> lands on nearer older session (2016-03-02).
    page.update(cx, |p, cx| p.choose_what(birch.clone(), true, cx));
    wait_for(cx, "birch landed on nearest older day", |cx| {
        is_idle(&page, cx) && page.read_with(cx, |p, _| p.when == ymd(2016, 3, 2))
    });
    page.read_with(cx, |p, _| {
        assert_eq!(p.what, birch);
        assert!(p.feed.session(play_id_of(40)).is_some());
    });

    // Pick unrelated Cedar -> lands on nearer newer session (2016-03-03).
    page.update(cx, |p, cx| p.choose_what(cedar.clone(), true, cx));
    wait_for(cx, "cedar landed on nearest newer day", |cx| {
        is_idle(&page, cx) && page.read_with(cx, |p, _| p.when == ymd(2016, 3, 3))
    });
    page.read_with(cx, |p, _| {
        assert_eq!(p.what, cedar);
        assert!(p.feed.session(play_id_of(50)).is_some());
    });

    // Pick zero-play subject -> lands cleanly on empty day notice without looping.
    page.update(cx, |p, cx| p.choose_what(zero.clone(), true, cx));
    wait_for(cx, "zero-play subject settled cleanly", |cx| {
        is_idle(&page, cx)
    });
    page.read_with(cx, |p, _| {
        assert_eq!(p.what, zero);
        assert_eq!(
            p.feed.empty_day,
            Some(CalendarDate::parse_ymd("2016-03-03").unwrap())
        );
    });
}

#[gpui::test]
fn subject_scroll_marks_unknown_counts_and_mid_expansion_failures(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_2016 = span_json(
        10,
        1,
        1,
        serde_json::json!([
            { "period": "2016-03-04", "plays": 4, "days": 1, "layers": [] }
        ]),
    );
    let alder = artist_what("Alder", Some(0x65));
    // Session with unknown leading omitted (None), middle gap of 3, trailing gap of 2,
    // no playCount, and plays showing New artist > First play precedence + context play.
    let p10 = scoped_play_json(
        10,
        "2016-03-04",
        (12, 10),
        false,
        true,
        Some(0),
        (true, true),
    );
    let p11 = scoped_play_json(
        11,
        "2016-03-04",
        (12, 11),
        false,
        false,
        Some(0),
        (false, false),
    );
    let p15 = scoped_play_json(
        15,
        "2016-03-04",
        (12, 15),
        false,
        true,
        Some(3),
        (false, true),
    );
    let ses = serde_json::json!({
        "omittedAfter": 2,
        "plays": [p10, p11, p15],
    });
    let p9 = scoped_play_json(
        9,
        "2016-03-04",
        (12, 9),
        true,
        false,
        Some(0),
        (false, false),
    );
    let mid_plays = vec![
        scoped_play_json(
            12,
            "2016-03-04",
            (12, 12),
            false,
            false,
            None,
            (false, false),
        ),
        scoped_play_json(
            13,
            "2016-03-04",
            (12, 13),
            false,
            false,
            None,
            (false, false),
        ),
        scoped_play_json(
            14,
            "2016-03-04",
            (12, 14),
            false,
            false,
            None,
            (false, false),
        ),
        scoped_play_json(15, "2016-03-04", (12, 15), false, true, None, (false, true)),
    ];
    let after_plays = vec![
        scoped_play_json(
            16,
            "2016-03-04",
            (12, 16),
            false,
            false,
            Some(0),
            (false, false),
        ),
        scoped_play_json(
            17,
            "2016-03-04",
            (12, 17),
            false,
            false,
            Some(0),
            (false, false),
        ),
    ];

    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Choose Alder at AllTime, then open Day 2016-03-04
        reply("history.span:month", month_span_json(10, 1, "2016-03", 1)),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses], None, None, 1),
        ),
        // Fail Before, Middle, After once each, then succeed on retry:
        err_reply("history.session:before", ErrorCode::Internal, "boom before"),
        err_reply("history.session:after", ErrorCode::Internal, "boom middle"),
        err_reply("history.session:after", ErrorCode::Internal, "boom after"),
        reply(
            "history.session:before",
            serde_json::json!({
                "sessionStartPlayId": play_id_of(9).to_string(),
                "startedAtMs": day_ms("2016-03-04", 12, 9),
                "plays": [p9],
                "omittedBefore": 0,
                "libraryRevision": 1
            }),
        ),
        reply(
            "history.session:after",
            serde_json::json!({
                "plays": mid_plays,
                "omittedAfter": 0,
                "libraryRevision": 1
            }),
        ),
        reply(
            "history.session:after",
            serde_json::json!({
                "plays": after_plays,
                "omittedAfter": 0,
                "libraryRevision": 1
            }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_what(alder, false, cx));
    wait_for(cx, "alder all time", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "alder day loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());

    // Marks drawn on plays 10 ("New artist") and 15 ("First play"), absent on context play 11.
    assert!(dyn_bounds(cx, format!("history-play-tag-{}", play_id_of(10))).is_some());
    assert!(dyn_bounds(cx, format!("history-play-tag-{}", play_id_of(15))).is_some());
    assert!(dyn_bounds(cx, format!("history-play-tag-{}", play_id_of(11))).is_none());

    let mid_target = GapTarget::Middle {
        left: play_id_of(11),
        right: play_id_of(15),
        side: feed::MiddleSide::AfterLeft,
    };
    let key = page.read_with(cx, |p, _| {
        let fs = &p.feed.pages[0].sessions[0];
        assert_eq!(fs.session.omitted_before, None);
        assert_eq!(fs.session.omitted_after, Some(2));
        assert_eq!(fs.session.play_count, None);
        fs.key
    });

    // Fail all three gaps -> none clears or fabricates a count.
    for target in [GapTarget::Before, mid_target, GapTarget::After] {
        page.update(cx, |p, cx| p.expand_session(key, target, cx));
        wait_for(cx, "failed expand settled", |cx| is_idle(&page, cx));
    }
    page.read_with(cx, |p, _| {
        let fs = &p.feed.pages[0].sessions[0];
        assert!(fs.expand_error(GapTarget::Before).is_some());
        assert!(fs.expand_error(mid_target).is_some());
        assert!(fs.expand_error(GapTarget::After).is_some());
        assert_eq!(fs.session.omitted_before, None);
        assert_eq!(fs.session.omitted_after, Some(2));
        assert_eq!(fs.session.plays[2].omitted_before, Some(3));
    });

    // Retry all three -> every gap closes cleanly and full 9..=17 sequence is present.
    let before_retry = asked.lock().unwrap().len();
    for target in [GapTarget::Before, mid_target, GapTarget::After] {
        page.update(cx, |p, cx| p.expand_session(key, target, cx));
        wait_for(cx, "retried expand settled", |cx| is_idle(&page, cx));
    }
    let session_calls: Vec<Value> = asked.lock().unwrap()[before_retry..]
        .iter()
        .filter(|(m, _)| m == "history.session")
        .map(|(_, p)| p.clone())
        .collect();
    assert_eq!(session_calls.len(), 3);
    assert_eq!(
        session_calls[1]["afterPlayId"].as_str(),
        Some(play_id_of(11).to_string().as_str())
    );
    assert_eq!(
        session_calls[1]["untilPlayId"].as_str(),
        Some(play_id_of(15).to_string().as_str())
    );
    page.read_with(cx, |p, _| {
        let fs = &p.feed.pages[0].sessions[0];
        assert_eq!(fs.session.omitted_before, Some(0));
        assert_eq!(fs.session.omitted_after, Some(0));
        assert!(fs.middle_gaps.is_empty());
        let ids: Vec<PlayId> = fs
            .session
            .plays
            .iter()
            .map(|e| e.play.play.play_id)
            .collect();
        let expected: Vec<PlayId> = (9..=17).map(play_id_of).collect();
        assert_eq!(ids, expected);
    });
}

#[gpui::test]
fn latest_plays_rail_navigation_context_inertia_and_independent_retry(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_2016 = span_json(
        10,
        2,
        1,
        serde_json::json!([
            { "period": "2016-03-02", "plays": 4, "days": 1, "layers": [] },
            { "period": "2016-03-04", "plays": 6, "days": 1, "layers": [] },
        ]),
    );
    let alder = artist_what("Alder", Some(0x66));

    let p_ctx = scoped_play_json(
        20,
        "2016-03-04",
        (18, 10),
        true,
        false,
        Some(0),
        (false, false),
    );
    let p_match = scoped_play_json(
        21,
        "2016-03-04",
        (18, 15),
        false,
        true,
        Some(0),
        (false, true),
    );
    let latest_ses = serde_json::json!({
        "sessionStartPlayId": play_id_of(20).to_string(),
        "startedAtMs": day_ms("2016-03-04", 18, 10),
        "endedAtMs": day_ms("2016-03-04", 18, 25),
        "playCount": 6,
        "omittedBefore": 0,
        "omittedAfter": 4,
        "plays": [p_ctx, p_match],
    });
    let older_ses = serde_json::json!({
        "sessionStartPlayId": play_id_of(10).to_string(),
        "startedAtMs": day_ms("2016-03-02", 14, 0),
        "endedAtMs": day_ms("2016-03-02", 14, 5),
        "playCount": 2,
        "omittedBefore": 0,
        "omittedAfter": 0,
        "plays": [
            scoped_play_json(10, "2016-03-02", (14, 0), true, true, Some(0), (true, true))
        ],
    });

    let replies = vec![
        // Initial AllTime All music: latest fails independently while lists/span succeed!
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(2, 2, 1)),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        err_reply(
            "history.sessions:latest",
            ErrorCode::Internal,
            "latest busy",
        ),
        // Retry latest -> succeeds without re-reading lists or span!
        reply(
            "history.sessions:latest",
            sessions_page_json(vec![older_ses.clone(), latest_ses.clone()], None, None, 1),
        ),
        // Switch to Artist Alder at AllTime -> shows Latest plays for Alder
        reply("history.span:month", month_span_json(10, 2, "2016-03", 1)),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.sessions:latest",
            sessions_page_json(vec![older_ses, latest_ses.clone()], None, None, 1),
        ),
        // Clicking matching play #21 time -> opens Day(2016-03-04) anchored & marked on #21
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:around",
            sessions_page_json(vec![latest_ses], None, None, 1),
        ),
        // Clicking Latest plays Month link opens Month(2016, 3) keeping Alder:
        reply(
            "history.span:day_hour:month",
            span_json(10, 2, 1, serde_json::json!([])),
        ),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1280.), px(900.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial settled with latest error", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());

    // Latest error renders independently; healthy lists stay intact.
    assert!(cx.debug_bounds("history-latest-error").is_some());
    assert!(cx.debug_bounds("hist-artist-0").is_some());

    // Retrying latest issues ONLY history.sessions (no list or span reads).
    let before_retry = asked.lock().unwrap().len();
    let retry_btn = cx.debug_bounds("try-again").unwrap();
    cx.simulate_click(retry_btn.center(), gpui::Modifiers::none());
    wait_for(cx, "latest retry succeeded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let retry_methods: Vec<String> = asked.lock().unwrap()[before_retry..]
        .iter()
        .map(|(m, _)| m.clone())
        .collect();
    assert_eq!(retry_methods, vec!["history.sessions".to_owned()]);
    assert!(cx.debug_bounds("history-latest-plays").is_some());

    // Switch to Artist Alder at AllTime -> latest rail shows newest session first,
    // newest play (#21) above older context play (#20).
    page.update(cx, |p, cx| p.choose_what(alder.clone(), false, cx));
    wait_for(cx, "alder all time settled", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let y_match = f32::from(
        dyn_bounds(cx, format!("history-latest-play-{}", play_id_of(21)))
            .unwrap()
            .origin
            .y,
    );
    let y_ctx = f32::from(
        dyn_bounds(cx, format!("history-latest-play-{}", play_id_of(20)))
            .unwrap()
            .origin
            .y,
    );
    assert!(
        y_match < y_ctx,
        "Latest plays must draw newest play first ({y_match} < {y_ctx})"
    );

    // Clicking context play #20's time does NOT navigate (inert)!
    let ctx_time = dyn_bounds(cx, format!("history-latest-time-{}", play_id_of(20))).unwrap();
    cx.simulate_click(ctx_time.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::AllTime);

    // Clicking matching play #21's time opens Day(2016-03-04) anchored & marked on #21!
    let match_time = dyn_bounds(cx, format!("history-latest-time-{}", play_id_of(21))).unwrap();
    cx.simulate_click(match_time.center(), gpui::Modifiers::none());
    wait_for(cx, "opened day from latest plays", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    page.read_with(cx, |p, _| {
        assert_eq!(p.when, ymd(2016, 3, 4));
        assert_eq!(p.what, alder);
        assert_eq!(p.feed.marked_play, Some(play_id_of(21)));
    });
    assert!(
        cx.debug_bounds("history-latest-plays").is_none(),
        "Latest plays rail must not render at Day"
    );

    // Return to AllTime -> click Month YYYY link -> opens Month(2016, 3) keeping Alder,
    // and Latest plays rail is absent at Month!
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));
    wait_for(cx, "back to all time", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    let month_link = cx.debug_bounds("history-latest-month").unwrap();
    cx.simulate_click(month_link.center(), gpui::Modifiers::none());
    wait_for(cx, "opened month from latest plays", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());
    page.read_with(cx, |p, _| {
        assert_eq!(p.when, ym(2016, 3));
        assert_eq!(p.what, alder);
    });
    assert!(
        cx.debug_bounds("history-latest-plays").is_none(),
        "Latest plays rail must not render at Month"
    );
}

#[gpui::test]
fn latest_plays_overnight_session_header_links_to_feed_filing_date(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let overnight = serde_json::json!({
        "sessionStartPlayId": play_id_of(1).to_string(),
        "startedAtMs": day_ms("2016-12-31", 23, 50),
        "endedAtMs": day_ms("2017-01-01", 0, 10),
        "playCount": 2,
        "omittedBefore": 0,
        "omittedAfter": 0,
        "plays": [
            test_play_json(1, "2016-12-31", 23, 50, true, 1),
            test_play_json(2, "2017-01-01", 0, 10, false, 1),
        ],
    });
    let span_2016 = span_json(
        2,
        1,
        1,
        serde_json::json!([{"period": "2016-12-31", "plays": 2, "days": 1, "layers": []}]),
    );
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply(
            "history.sessions:latest",
            sessions_page_json(vec![overnight.clone()], None, None, 1),
        ),
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![overnight], None, None, 1),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(900.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time + latest plays settled", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());

    // Clicking the overnight session header in Latest plays must open Dec 31
    // (the feed's filing date), not Jan 1 (the newest play's date).
    let hdr = cx.debug_bounds("history-latest-session-0").unwrap();
    cx.simulate_click(hdr.center(), gpui::Modifiers::none());
    wait_for(cx, "opened overnight day from latest plays", |cx| {
        is_idle(&page, cx)
    });
    assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2016, 12, 31));
}

#[gpui::test]
fn choosing_music_while_reading_line_is_on_session_header_anchors_to_its_play(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let alder_sub = HistorySubject::Artist {
        artist_id: None,
        key: Some("alder".into()),
    };
    let alder = HistoryWhat::Subject(Arc::new(ChosenMusic::new(
        alder_sub.clone(),
        "Alder".into(),
        None,
        None,
    )));
    let ses1 = single_play_session_json(10, "2016-03-04", 9, 0, 0, 1);
    let ses2 = single_play_session_json(20, "2016-03-04", 15, 0, 0, 1);
    let ses2_play = scoped_play_json(20, "2016-03-04", (15, 0), true, true, None, (false, false));
    let ses2_scoped = serde_json::json!({
        "sessionStartPlayId": play_id_of(20).to_string(),
        "startedAtMs": day_ms("2016-03-04", 15, 0),
        "endedAtMs": day_ms("2016-03-04", 15, 3),
        "playCount": 1,
        "matchedCount": 1,
        "omittedBefore": 0,
        "omittedAfter": 0,
        "plays": [ses2_play],
    });
    let span_2016 = span_json(
        2,
        1,
        1,
        serde_json::json!([{"period": "2016-03-04", "plays": 2, "days": 1, "layers": []}]),
    );
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply("history.span:day:year", span_2016.clone()),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses1, ses2], None, None, 1),
        ),
        reply("history.span:month", month_span_json(1, 1, "2016-03", 1)),
        reply("history.span:day:year", span_2016),
        reply(
            "history.sessions:around",
            sessions_page_json(vec![ses2_scoped], None, None, 1),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());

    // Position the reading line directly on session 2's SessionHeader (non-PlayRow).
    let ses2_key = play_id_of(20);
    let hdr_y = page
        .read_with(cx, |p, _| {
            p.feed.offset_of(&FeedAnchorKey::Session(ses2_key))
        })
        .unwrap();
    let target_top = (hdr_y - feed::READING_LINE_OFFSET + 4.).max(0.);
    page.update(cx, |p, cx| {
        let content_h = p.day_content_height().max(target_top + 1200.);
        p.scroll
            .update(cx, |s, _| s.set_top_with_height(target_top, content_h));
        // Confirm capture_anchor at scroll_top does NOT point to ses2's play.
        assert_ne!(
            p.feed
                .capture_anchor(p.scroll.read(cx).top())
                .map(|a| a.key),
            Some(FeedAnchorKey::Play(ses2_key))
        );
    });

    let before = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_what(alder.clone(), false, cx));
    wait_for(cx, "subject scroll settled around session 2 play", |cx| {
        is_idle(&page, cx)
    });

    let calls = asked.lock().unwrap();
    let around = calls[before..]
        .iter()
        .find(|(m, _)| m == "history.sessions")
        .unwrap();
    assert_eq!(
        around.1["aroundPlayId"].as_str(),
        Some(ses2_key.to_string().as_str()),
        "choosing music on a session header must anchor via aroundPlayId on that session's play"
    );
}

#[gpui::test]
fn year_steppers_use_span_adjacent_dates_even_without_all_music_span(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let mut y2018 = span_json(25, 8, 1, serde_json::json!([]));
    y2018["previousDate"] = serde_json::json!("2016-03-04");
    let mut y2016 = span_json(10, 4, 1, serde_json::json!([]));
    y2016["nextDate"] = serde_json::json!("2018-03-10");
    let mut replies = vec![
        err_reply("history.span:all-month", ErrorCode::Internal, "span down"),
        reply(
            "history.sessions:latest",
            sessions_page_json(vec![], None, None, 1),
        ),
    ];
    replies.extend(empty_list_replies());
    replies.push(reply("history.span:day:year", y2018));
    replies.extend(empty_list_replies());
    replies.push(reply("history.span:day:year", y2016));
    replies.extend(empty_list_replies());

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018 settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        assert!(p.all_span.is_none());
        assert_eq!(p.step_target(-1), Some(HistoryWhen::Year(2016)));
        assert_eq!(p.step_target(1), None);
    });

    page.update(cx, |p, cx| p.step_when(-1, cx));
    wait_for(cx, "2016 settled", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.when), HistoryWhen::Year(2016));
    assert_eq!(page.read_with(cx, |p, _| p.step_target(-1)), None);
    assert_eq!(
        page.read_with(cx, |p, _| p.step_target(1)),
        Some(HistoryWhen::Year(2018))
    );
}

#[gpui::test]
fn month_steppers_use_span_adjacent_dates_and_day_hour_layers(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let artist = artist_what("Alder", Some(0x89));
    let mut mar = span_json(
        9,
        1,
        1,
        serde_json::json!([
            {
                "period": "2018-03-04T09",
                "plays": 4,
                "days": 1,
                "firstPlayedAtMs": 1_520_154_000_000_i64,
                "lastPlayedAtMs": 1_520_156_000_000_i64,
                "layers": [{ "series": 0, "plays": 4 }]
            },
            {
                "period": "2018-03-04T20",
                "plays": 5,
                "days": 1,
                "firstPlayedAtMs": 1_520_193_600_000_i64,
                "lastPlayedAtMs": 1_520_195_400_000_i64,
                "layers": [{ "series": 1, "plays": 5 }]
            }
        ]),
    );
    mar["previousDate"] = serde_json::json!("2016-11-20");
    mar["nextDate"] = serde_json::json!("2019-02-03");
    mar["series"] = serde_json::json!([
        { "name": "2016", "cohortYear": 2016, "plays": 4 },
        { "name": "2018", "cohortYear": 2018, "plays": 5 }
    ]);
    let mut replies = vec![
        err_reply("history.span:all-month", ErrorCode::Internal, "span down"),
        reply(
            "history.sessions:latest",
            sessions_page_json(vec![], None, None, 1),
        ),
    ];
    replies.extend(empty_list_replies());
    replies.push(reply("history.span:day_hour:month", mar));
    replies.push(reply(
        "history.span:day:year",
        span_json(9, 1, 1, serde_json::json!([])),
    ));
    replies.extend(empty_list_replies());
    // Artist at 2018-03: sends explicit `layers: "albums"` (never `artist_first_played_year`):
    replies.push(reply(
        "history.span:sub-month",
        month_span_json(9, 1, "2018-03", 1),
    ));
    replies.push(reply(
        "history.span:day_hour:month",
        span_json(4, 1, 1, serde_json::json!([])),
    ));
    replies.push(reply(
        "history.span:day:year",
        span_json(4, 1, 1, serde_json::json!([])),
    ));
    replies.push(reply(
        "history.albums",
        serde_json::json!({ "albums": [], "total": 0, "libraryRevision": 1 }),
    ));
    replies.push(reply(
        "history.songs",
        serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
    ));

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(900.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
    wait_for(cx, "2018-03 settled", |cx| is_idle(&page, cx));
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("history-day-2018-03-04").is_some());
    page.read_with(cx, |p, _| {
        assert!(p.all_span.is_none());
        assert_eq!(p.step_target(-1), Some(ym(2016, 11)));
        assert_eq!(p.step_target(1), Some(ym(2019, 2)));
    });

    page.update(cx, |p, cx| p.choose_what(artist.clone(), false, cx));
    wait_for(cx, "artist 2018-03 settled", |cx| is_idle(&page, cx));

    let calls = asked.lock().unwrap();
    let all_month = calls
        .iter()
        .find(|(m, p)| {
            m == "history.span" && p["by"] == "day_hour" && p["scope"].get("subject").is_none()
        })
        .unwrap();
    assert_eq!(all_month.1["layers"], "artist_first_played_year");
    let sub_month = calls
        .iter()
        .find(|(m, p)| {
            m == "history.span" && p["by"] == "day_hour" && p["scope"].get("subject").is_some()
        })
        .unwrap();
    assert_eq!(
        sub_month.1["layers"], "albums",
        "artist Month read must request explicit layers: albums"
    );
}

#[gpui::test]
fn pinned_header_clips_scrolled_content_across_scales(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let replies = vec![
        reply("history.span:month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(6, 20, 1)),
        reply("history.albums", rich_albums_json(6, 20, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply(
            "history.sessions:latest",
            sessions_page_json(vec![], None, None, 1),
        ),
    ];
    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(600.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial settled", |cx| is_idle(&page, cx));
    cx.refresh().unwrap();

    page.update(cx, |p, cx| {
        p.scroll.update(cx, |s, _| s.shift(260.));
    });
    cx.refresh().unwrap();

    for scale in [1.0f32, 1.25, 1.5, 2.0] {
        cx.simulate_scale_factor_change(scale);
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let header = cx.debug_bounds("history-header").unwrap();
        let clip = cx.debug_bounds("history-scrolled").unwrap();
        let gap_dp = (f32::from(clip.top()) - f32::from(header.bottom())) * scale;
        assert!(
            (-1e-3..=1. + 1e-3).contains(&gap_dp),
            "@{scale}x: clip top {:?} vs header bottom {:?} (diff {gap_dp:.3} dp)",
            clip.top(),
            header.bottom(),
        );

        cx.update(|window, _| {
            let scene = window.rendered_scene();
            let header_scaled = header.scale(scale);
            let header_bottom = header_scaled.bottom();
            let header_idx = scene
                .quads
                .iter()
                .position(|q| {
                    (q.bounds.origin.x - header_scaled.origin.x).0.abs() < 1.
                        && (q.bounds.origin.y - header_scaled.origin.y).0.abs() < 1.
                        && (q.bounds.size.width - header_scaled.size.width).0.abs() < 1.
                        && (q.bounds.size.height - header_scaled.size.height).0.abs() < 1.
                })
                .unwrap();

            let mut min_straddling_mask_top: Option<f32> = None;
            for q in scene.quads.iter().take(header_idx) {
                if q.bounds.size.width.0 >= header_scaled.size.width.0 - 1. {
                    continue;
                }
                let visible = q.bounds.intersect(&q.content_mask.bounds);
                assert!(
                    visible.is_empty() || visible.top().0 >= header_bottom.0 - 1e-3,
                    "@{scale}x: scrolled quad painted inside header: bounds={:?}, mask={:?}, \
                     header_bottom={header_bottom:?}",
                    q.bounds,
                    q.content_mask.bounds,
                );
                if !visible.is_empty()
                    && q.bounds.top() < header_bottom
                    && q.bounds.bottom().0 > header_bottom.0 + 2. * scale
                {
                    let top = q.content_mask.bounds.top().0;
                    min_straddling_mask_top =
                        Some(min_straddling_mask_top.map_or(top, |m| m.min(top)));
                }
            }
            assert!(
                min_straddling_mask_top.is_some(),
                "@{scale}x: expected a straddling scrolled quad"
            );
            let mask_top = min_straddling_mask_top.unwrap_or_default();
            let over_dp = mask_top - header_bottom.0;
            assert!(
                (-1e-3..=1. + 1e-3).contains(&over_dp),
                "@{scale}x: straddling quad clip mismatch ({over_dp:.2} dp): \
                 mask_top={mask_top}, header_bottom={header_bottom:?}",
            );
        });
    }
}

#[gpui::test]
fn switching_lens_reuses_visible_span_and_adopts_inflight_span(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_year_span, gate_year_span) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        // 1) AllTime MostPlayed: span succeeds, songs fails (so snapshot is NOT cached).
        reply("history.span:month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(2, 2, 1)),
        reply("history.albums", empty("albums")),
        err_reply("history.songs", ErrorCode::Internal, "songs busy"),
        // Switch to MostDays at AllTime -> MUST reuse visible span (0 new history.span calls!).
        reply("history.artists", rich_artists_json(2, 2, 1)),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // 2) Open Year(2018) with history.span gated in flight:
        GatedReply {
            method: "history.span:day",
            outcome: Ok(span_json(25, 8, 1, serde_json::json!([]))),
            gate: Some(gate_year_span),
        },
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Switch back to MostPlayed while 2018's span is still in flight ->
        // MUST adopt the in-flight span read (still only 1 span call for 2018!).
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time settled with failed songs", |cx| {
        is_idle(&page, cx)
    });
    assert!(
        page.read_with(cx, |p, _| p.cache.is_empty()),
        "incomplete snapshot must not be cached"
    );

    let before_lens = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.set_lens(HistoryLens::MostDays, cx));
    // Span stays ready immediately without blanking.
    assert!(page.read_with(cx, |p, _| {
        p.view.as_ref().and_then(|v| v.span_ready()).is_some()
    }));
    wait_for(cx, "all time MostDays settled", |cx| is_idle(&page, cx));
    assert_eq!(
        asked.lock().unwrap()[before_lens..]
            .iter()
            .filter(|(m, _)| m == "history.span")
            .count(),
        0,
        "switching lens must reuse visible span even when prior snapshot was uncached"
    );

    // Open Year(2018) (span gated), then switch lens while span is in flight.
    let before_year = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018 span in flight", |cx| {
        page.read_with(cx, |p, _| {
            p.reading_span.is_some() || p.year_river.is_reading()
        }) && asked.lock().unwrap()[before_year..]
            .iter()
            .any(|(m, _)| m == "history.span")
    });
    page.update(cx, |p, cx| p.set_lens(HistoryLens::MostPlayed, cx));
    let _ = rel_year_span.send(());
    wait_for(cx, "2018 adopted span settled", |cx| is_idle(&page, cx));
    assert_eq!(
        asked.lock().unwrap()[before_year..]
            .iter()
            .filter(|(m, _)| m == "history.span")
            .count(),
        1,
        "switching lens mid-load must adopt in-flight span instead of sending a second read"
    );
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .and_then(|v| v.span_ready())
            .map(|s| s.plays)),
        Some(25)
    );
}

#[gpui::test]
fn collapsing_list_cancels_inflight_expansion_read(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_expand, gate_expand) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        reply("history.span:month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(6, 20, 1)),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        GatedReply {
            method: "history.artists",
            outcome: Ok(rich_artists_json(20, 20, 1)),
            gate: Some(gate_expand),
        },
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
    assert!(page.read_with(cx, |p, _| {
        matches!(
            p.reading_lists.slot(ListKind::Artists),
            Some((_, ReadKind::Expand))
        )
    }));
    // Collapse while expansion is still in flight -> cancels expansion immediately.
    page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
    assert!(page.read_with(cx, |p, _| !p.expanded.artists
        && p.reading_lists.slot(ListKind::Artists).is_none()));
    let _ = rel_expand.send(());
    cx.run_until_parked();
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .artists
            .ready()
            .map(|s| s.items.len())),
        Some(6),
        "late answer from cancelled expansion must not replace collapsed list"
    );
}

#[gpui::test]
fn river_feed_cancel_clears_retrying_flag(cx: &mut gpui::TestAppContext) {
    let mut feed: RiverFeed<u32> = RiverFeed::default();
    feed.fail(7, "temporary".to_owned(), 100);
    assert!(!feed.problem_for(&7).unwrap().retrying);
    let (_epoch, notified) = feed.begin(&7);
    assert!(notified);
    assert!(feed.problem_for(&7).unwrap().retrying);
    let task = cx.spawn(async |_| {});
    feed.start(7, task);
    feed.cancel();
    assert!(!feed.is_reading());
    assert!(
        !feed.problem_for(&7).unwrap().retrying,
        "cancelling an in-flight retry must clear retrying so Try again stays clickable"
    );
}

#[gpui::test]
fn reload_keeps_subject_river_visible_until_refreshed(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_reload_span, gate_reload_span) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        // Initial AllTime load:
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Choose Artist 1 -> loads subject lifetime span (12 plays) + albums/songs:
        reply("history.span", month_span_json(12, 5, "2018-01", 1)),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Reload (load_all): subject lifetime span is gated; old river MUST stay visible:
        reply("history.span:all-month", two_year_gap_span_json(2)),
        GatedReply {
            method: "history.span:sub-month",
            outcome: Ok(month_span_json(15, 6, "2018-01", 2)),
            gate: Some(gate_reload_span),
        },
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

    let sub = HistorySubject::Artist {
        artist_id: Some(ritornel_contract::EntityId::from_bytes([1; 16])),
        key: None,
    };
    let artist = ChosenMusic::new(sub.clone(), "Artist 1".to_owned(), None, None);
    page.update(cx, |p, cx| {
        p.choose_what(HistoryWhat::Subject(Arc::new(artist)), false, cx);
    });
    wait_for(cx, "subject settled", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.calendar().is_some()));

    page.update(cx, |p, cx| p.load_all(cx));
    // While reload is in flight, both the subject river and its cached span stay visible:
    assert!(
        page.read_with(cx, |p, _| {
            p.calendar().is_some()
                && p.find_subject_span(&sub).is_some_and(|s| s.plays == 12)
                && p.view
                    .as_ref()
                    .and_then(|v| v.span_ready())
                    .is_some_and(|s| s.plays == 12)
        }),
        "reload must keep subject river and span visible until fresh data arrives"
    );

    let _ = rel_reload_span.send(());
    wait_for(cx, "reload settled", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .and_then(|v| v.span_ready())
            .map(|s| s.plays)),
        Some(15),
        "fresh subject span must replace stale data in place on arrival"
    );
}

#[gpui::test]
fn reload_keeps_month_strip_visible_until_refreshed(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_reload_year, gate_reload_year) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let day_bucket = |plays: u64, rev: u64| {
        span_json(
            plays,
            1,
            rev,
            serde_json::json!([{
                "period": "2018-03-04",
                "plays": plays,
                "days": 1,
                "layers": []
            }]),
        )
    };
    let replies = vec![
        // Initial AllTime:
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open Month(2018, 3): year span (12 plays) + month day_hour span + lists:
        reply("history.span:day:year", day_bucket(12, 1)),
        reply("history.span:day_hour:month", day_bucket(12, 1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Reload (load_all): year span is gated; old strip MUST remain populated:
        reply("history.span:all-month", two_year_gap_span_json(2)),
        GatedReply {
            method: "history.span:day:year",
            outcome: Ok(day_bucket(18, 2)),
            gate: Some(gate_reload_year),
        },
        reply("history.span:day_hour:month", day_bucket(18, 2)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

    let march = HistoryWhen::Month(2018, Month::new(3).unwrap());
    page.update(cx, |p, cx| p.choose_when(march, cx));
    wait_for(cx, "march settled", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .find_year_span(&HistoryWhat::All, 2018)
            .map(|s| s.plays)),
        Some(12)
    );

    page.update(cx, |p, cx| p.load_all(cx));
    // While year span reload is in flight, the cached year span stays available for the strip:
    assert_eq!(
        page.read_with(cx, |p, _| p
            .find_year_span(&HistoryWhat::All, 2018)
            .map(|s| s.plays)),
        Some(12),
        "reload must keep parent-year strip data visible until refreshed"
    );

    let _ = rel_reload_year.send(());
    wait_for(cx, "reload settled", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .find_year_span(&HistoryWhat::All, 2018)
            .map(|s| s.plays)),
        Some(18),
        "refreshed parent-year span must replace stale entry in place"
    );
}

#[gpui::test]
fn changing_order_at_month_reuses_visible_day_hour_span_and_adopts_inflight(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (rel_apr_span, gate_apr_span) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        // Initial AllTime:
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open Month(2018, 3): year span + day_hour span succeed, songs fails (uncached):
        reply("history.span", span_json(14, 3, 1, serde_json::json!([]))),
        reply("history.span", span_json(14, 3, 1, serde_json::json!([]))),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        err_reply("history.songs", ErrorCode::Internal, "songs down"),
        // Switch lens at Month(2018, 3) -> 0 new history.span calls!
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Step to Month(2018, 4): year span cached, day_hour span gated in flight:
        GatedReply {
            method: "history.span",
            outcome: Ok(span_json(21, 5, 1, serde_json::json!([]))),
            gate: Some(gate_apr_span),
        },
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Switch lens while April's day_hour span is in flight -> adopts it (0 extra spans):
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

    let march = HistoryWhen::Month(2018, Month::new(3).unwrap());
    page.update(cx, |p, cx| p.choose_when(march, cx));
    wait_for(cx, "march settled with failed songs", |cx| {
        is_idle(&page, cx)
    });
    assert!(page.read_with(cx, |p, _| {
        p.find_cached(&HistoryWhat::All, march, HistoryLens::MostPlayed)
            .is_none()
    }));

    let before_lens = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.set_lens(HistoryLens::MostDays, cx));
    wait_for(cx, "march MostDays settled", |cx| is_idle(&page, cx));
    assert_eq!(
        asked.lock().unwrap()[before_lens..]
            .iter()
            .filter(|(m, _)| m == "history.span")
            .count(),
        0,
        "switching lens at Month must reuse visible day_hour span even when uncached"
    );

    let april = HistoryWhen::Month(2018, Month::new(4).unwrap());
    let before_apr = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_when(april, cx));
    wait_for(cx, "april day_hour span in flight", |cx| {
        page.read_with(cx, |p, _| p.reading_span.is_some())
            && asked.lock().unwrap()[before_apr..]
                .iter()
                .any(|(m, _)| m == "history.span")
    });
    page.update(cx, |p, cx| p.set_lens(HistoryLens::MostPlayed, cx));
    let _ = rel_apr_span.send(());
    wait_for(cx, "april adopted span settled", |cx| is_idle(&page, cx));
    assert_eq!(
        asked.lock().unwrap()[before_apr..]
            .iter()
            .filter(|(m, _)| m == "history.span")
            .count(),
        1,
        "switching lens mid-load at Month must adopt in-flight day_hour span"
    );
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .and_then(|v| v.span_ready())
            .map(|s| s.plays)),
        Some(21)
    );
}

#[gpui::test]
fn day_header_facts_come_from_year_span_bucket_and_omit_when_missing_or_failed(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let first_ms = 1_457_085_600_000_i64;
    let last_ms = 1_457_125_200_000_i64;
    let partial_ses = test_session_json(
        vec![test_play_json(1, "2016-03-04", 10, 0, true, 1)],
        Some(0),
        Some(59),
    );
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Year span fails while session loads -> Day header facts MUST be None (no fallback):
        err_reply("history.span:day:year", ErrorCode::Internal, "span down"),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![partial_ses], None, None, 1),
        ),
        // Retry year span succeeds with authoritative bucket count + first/last instants:
        reply(
            "history.span:day:year",
            span_json(
                60,
                1,
                1,
                serde_json::json!([{
                    "period": "2016-03-04",
                    "plays": 60,
                    "days": 1,
                    "firstPlayedAtMs": first_ms,
                    "firstUtcOffsetMinutes": -300,
                    "lastPlayedAtMs": last_ms,
                    "lastUtcOffsetMinutes": 60,
                    "layers": []
                }]),
            ),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, vcx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    vcx.simulate_window_resize(vcx.window_handle(), size(px(1200.), px(700.)));
    link.update(vcx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(vcx, "initial", |cx| is_idle(&page, cx));

    let d = CalendarDate::parse_ymd("2016-03-04").unwrap();
    page.update(vcx, |p, cx| p.choose_when(HistoryWhen::Day(d), cx));
    wait_for(vcx, "day loaded with failed year span", |cx| {
        is_idle(&page, cx)
    });
    assert!(vcx.refresh().is_ok());
    assert_eq!(
        page.read_with(vcx, |p, _| p.day_bucket_in_year_span(&HistoryWhat::All, d)),
        None,
        "missing/failed year span must yield no day facts rather than guessing \
         from loaded plays"
    );
    assert!(views::render_day_facts(&HistoryWhat::All, d, None, false, 1200.).is_none());
    assert!(
        vcx.debug_bounds("history-day-facts-time").is_none(),
        "day header time range must not render while year span is missing"
    );

    page.update(vcx, |p, cx| p.retry_year_span(cx));
    wait_for(vcx, "year span retry settled", |cx| is_idle(&page, cx));
    assert!(vcx.refresh().is_ok());
    let facts = page
        .read_with(vcx, |p, _| p.day_bucket_in_year_span(&HistoryWhat::All, d))
        .unwrap();
    assert_eq!(facts.plays, 60);
    assert_eq!(facts.first_played_at_ms, Some(first_ms));
    assert_eq!(facts.first_utc_offset_minutes, Some(-300));
    assert_eq!(facts.last_played_at_ms, Some(last_ms));
    assert_eq!(facts.last_utc_offset_minutes, Some(60));
    let range = views::day_facts_time_range(facts, false).unwrap();
    assert!(
        range.contains('–'),
        "distinct first/last instants must render a start–end time range, got {range:?}"
    );
    // Pin mixed UTC-5 (-300) and UTC+1 (+60) offsets on Day header facts regardless of host TZ.
    assert_eq!(
        views::day_facts_time_range(
            DayBucketFacts {
                plays: 2,
                first_played_at_ms: Some(1_710_080_100_000),
                first_utc_offset_minutes: Some(-300),
                last_played_at_ms: Some(1_710_106_800_000),
                last_utc_offset_minutes: Some(60),
            },
            true,
        )
        .as_deref(),
        Some("9:15 am – 10:40 pm")
    );
    assert_eq!(
        views::day_facts_time_range(
            DayBucketFacts {
                plays: 60,
                first_played_at_ms: None,
                first_utc_offset_minutes: None,
                last_played_at_ms: None,
                last_utc_offset_minutes: None,
            },
            false,
        ),
        None
    );
    assert!(
        vcx.debug_bounds("history-day-facts-time").is_some(),
        "day header must render the time range element from the year span bucket"
    );
}

#[gpui::test]
fn day_strip_jump_cancels_older_edge_retry_and_clears_retrying_flag(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_retry, gate_retry) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let older_cur = serde_json::json!({
        "playedAtMs": 1_457_000_000_000_i64,
        "playId": play_id_of(10).to_string(),
    });
    let ses_d4 = dense_session(100, "2016-03-04", 10, 5);
    let ses_d5 = dense_session(200, "2016-03-05", 11, 5);
    let stale_d3 = dense_session(50, "2016-03-03", 9, 4);
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.span:day:year",
            span_json(
                10,
                2,
                1,
                serde_json::json!([
                    { "period": "2016-03-04", "plays": 5, "days": 1, "layers": [] },
                    { "period": "2016-03-05", "plays": 5, "days": 1, "layers": [] }
                ]),
            ),
        ),
        // Initial Day(2016-03-04) returns both Mar 4 and Mar 5 plus older cursor:
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses_d4, ses_d5], Some(older_cur), None, 1),
        ),
        // Automatic prefetch of older edge fails -> shows Try again:
        err_reply("history.sessions:before", ErrorCode::Internal, "older down"),
        // Manual retry of older edge is gated in flight:
        GatedReply {
            method: "history.sessions:before",
            outcome: Ok(sessions_page_json(vec![stale_d3], None, None, 1)),
            gate: Some(gate_retry),
        },
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "day loaded and older edge failed", |cx| {
        is_idle(&page, cx)
    });
    assert!(page.read_with(cx, |p, _| p.feed.older_read.has_problem()));

    // Click Try again -> retrying becomes true while older read is in flight:
    page.update(cx, |p, cx| p.retry_feed_edge(FeedDir::Older, cx));
    assert!(page.read_with(cx, |p, _| {
        let cur = p.feed.older_cursor().unwrap();
        p.feed.older_read.is_reading()
            && p.feed
                .older_read
                .problem_for(&cur)
                .is_some_and(|pr| pr.retrying)
    }));

    // Jump to loaded Mar 5 in the strip -> cancels older read AND clears retrying:
    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 5), cx));
    assert!(page.read_with(cx, |p, _| {
        let cur = p.feed.older_cursor().unwrap();
        !p.feed.older_read.is_reading()
            && p.feed
                .older_read
                .problem_for(&cur)
                .is_some_and(|pr| !pr.retrying)
    }));
    let _ = rel_retry.send(());
    cx.run_until_parked();
    assert_eq!(
        page.read_with(cx, |p, _| p.feed.total_plays()),
        10,
        "cancelled older edge answer must never be merged after in-window day jump"
    );
}

#[gpui::test]
fn reload_at_day_keeps_strip_and_steppers_intact_until_refreshed(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_year, gate_year) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let span_v = |rev: u64| {
        span_json(
            15,
            3,
            rev,
            serde_json::json!([
                { "period": "2016-03-03", "plays": 5, "days": 1, "layers": [] },
                { "period": "2016-03-04", "plays": 5, "days": 1, "layers": [] },
                { "period": "2016-03-05", "plays": 5, "days": 1, "layers": [] }
            ]),
        )
    };
    let ses = dense_session(100, "2016-03-04", 10, 5);
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply("history.span:day:year", span_v(1)),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses.clone()], None, None, 1),
        ),
        // Reload with year span gated: strip and day steppers MUST remain intact!
        reply("history.span:all-month", two_year_gap_span_json(2)),
        GatedReply {
            method: "history.span:day:year",
            outcome: Ok(span_v(2)),
            gate: Some(gate_year),
        },
        reply(
            "history.sessions:refresh",
            sessions_page_json(vec![ses], None, None, 2),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "day loaded", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.can_step(-1) && p.can_step(1)));

    page.update(cx, |p, cx| p.load_all(cx));
    assert!(
        page.read_with(cx, |p, _| {
            p.find_year_span(&HistoryWhat::All, 2016).is_some() && p.can_step(-1) && p.can_step(1)
        }),
        "reload at Day must keep #days strip data and steppers enabled until refreshed"
    );
    let _ = rel_year.send(());
    wait_for(cx, "reload settled", |cx| is_idle(&page, cx));
}

#[gpui::test]
fn removed_subject_at_day_shows_recovery_notice_without_strip_placeholder(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open Day for a removed artist -> year span returns NotFound:
        err_reply("history.span", ErrorCode::NotFound, "artist removed"),
        err_reply(
            "history.span:day:year",
            ErrorCode::NotFound,
            "artist removed",
        ),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![dense_session(1, "2016-03-04", 10, 2)], None, None, 1),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, cx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(700.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    let gone_artist = ChosenMusic::new(
        HistorySubject::Artist {
            artist_id: Some(ritornel_contract::EntityId::from_bytes([9; 16])),
            key: None,
        },
        "Gone Artist".to_owned(),
        None,
        None,
    );
    let visit = HistoryVisit {
        what: HistoryWhat::Subject(Arc::new(gone_artist)),
        when: ymd(2016, 3, 4),
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists::default(),
        top: 0.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&visit, cx));
    wait_for(cx, "not found settled", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert!(
        cx.debug_bounds("history-subject-gone").is_some(),
        "removed subject at Day must render Show all music recovery notice"
    );
    assert!(
        cx.debug_bounds("history-month-strip-placeholder").is_none(),
        "removed subject at Day must not render pinned strip placeholder"
    );
    assert!(page.read_with(cx, |p, _| p.feed.is_empty()));
}

#[gpui::test]
fn day_whose_only_plays_sit_in_capped_overnight_session_gap_seeks_and_lands_on_new_day(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    // 260-play overnight session: plays 1..=200 on 2016-03-04, plays 201..=260 on 2016-03-05.
    let mut plays = Vec::new();
    for i in 1..=200_u16 {
        plays.push(test_play_json(
            i,
            "2016-03-04",
            20 + u32::from(i / 60),
            u32::from(i % 60),
            i == 1,
            1,
        ));
    }
    for i in 201..=260_u16 {
        plays.push(test_play_json(
            i,
            "2016-03-05",
            u32::from((i - 201) / 60),
            u32::from((i - 201) % 60),
            false,
            1,
        ));
    }
    let capped_head = test_session_json(plays[..200].to_vec(), Some(0), Some(60));
    let trailing_mar5 = serde_json::json!({
        "sessionStartPlayId": play_id_of(1).to_string(),
        "playCount": 260,
        "omittedAfter": 0,
        "plays": plays[200..260],
        "libraryRevision": 1,
    });
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.span:day:year",
            span_json(
                260,
                2,
                1,
                serde_json::json!([
                    { "period": "2016-03-04", "plays": 200, "days": 1, "layers": [] },
                    { "period": "2016-03-05", "plays": 60, "days": 1, "layers": [] }
                ]),
            ),
        ),
        // Opening 2016-03-05 returns the capped Mar 4 overnight session with omittedAfter: 60:
        reply(
            "history.sessions:date",
            sessions_page_json(vec![capped_head], None, None, 1),
        ),
        // Automatic gap seek loads plays 201..=260 revealing 2016-03-05's midnight divider!
        reply("history.session", trailing_mar5),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    let mar5 = CalendarDate::parse_ymd("2016-03-05").unwrap();
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Day(mar5), cx));
    wait_for(cx, "overnight gap seek settled", |cx| is_idle(&page, cx));
    let top = page.read_with(cx, |p, cx| p.scroll.read(cx).top());
    let expected = page
        .read_with(cx, |p, _| p.feed.landing_offset_for_date(mar5))
        .unwrap();
    assert!((top - expected).abs() < 0.5);
    assert_eq!(
        page.read_with(cx, |p, _| p.feed.reading_state(top).0),
        Some(mar5),
        "reading state at landing must be 2016-03-05 so scrolling does not flip back to Mar 4"
    );
}

#[gpui::test]
fn around_play_landing_in_different_year_syncs_new_year_span(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let ses_2018 = dense_session(300, "2018-06-12", 14, 4);
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Initial restore asks for fallback year 2016, but aroundPlayId resolves in 2018:
        reply(
            "history.span:day:year:2016",
            span_json(1, 1, 1, serde_json::json!([])),
        ),
        reply(
            "history.sessions:around",
            sessions_page_json(vec![ses_2018], None, None, 1),
        ),
        // Landing in 2018 MUST sync 2018's year span!
        reply(
            "history.span:day:year:2018",
            span_json(
                4,
                1,
                1,
                serde_json::json!([{
                    "period": "2018-06-12",
                    "plays": 4,
                    "days": 1,
                    "layers": []
                }]),
            ),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    let visit = HistoryVisit {
        what: HistoryWhat::All,
        when: ymd(2016, 3, 4),
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists::default(),
        top: 0.,
        feed_anchor: Some(FeedAnchor {
            key: FeedAnchorKey::Play(play_id_of(301)),
            session_key: None,
            play_ms: None,
            offset: 0.,
        }),
    };
    page.update(cx, |p, cx| p.restore(&visit, cx));
    wait_for(cx, "landed in 2018 and synced 2018 span", |cx| {
        is_idle(&page, cx)
    });
    assert_eq!(page.read_with(cx, |p, _| p.when), ymd(2018, 6, 12));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .find_year_span(&HistoryWhat::All, 2018)
            .map(|s| s.plays)),
        Some(4),
        "landing in another year via aroundPlayId must sync the new year's daily span"
    );
}

#[gpui::test]
fn song_end_refresh_while_older_page_in_flight_or_failed_never_interleaves_older_below_newest(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (rel_older, gate_older) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let ses_older = test_session_json(
        vec![test_play_json(10, "2016-03-03", 10, 0, true, 1)],
        Some(0),
        Some(0),
    );
    let ses_today_v1 = test_session_json(
        vec![test_play_json(20, "2016-03-04", 10, 0, true, 1)],
        Some(0),
        Some(0),
    );
    let ses_today_v2 = test_session_json(
        vec![
            test_play_json(20, "2016-03-04", 10, 0, true, 2),
            test_play_json(21, "2016-03-04", 10, 4, false, 2),
        ],
        Some(0),
        Some(0),
    );
    let older_cur = serde_json::json!({
        "playedAtMs": 1_457_085_600_000_i64,
        "playId": play_id_of(20).to_string(),
    });
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.span:day:year",
            span_json(
                2,
                2,
                1,
                serde_json::json!([
                    { "period": "2016-03-03", "plays": 1, "days": 1, "layers": [] },
                    { "period": "2016-03-04", "plays": 1, "days": 1, "layers": [] }
                ]),
            ),
        ),
        // Initial Day landing at newest end (older cursor present -> prefetches older page):
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses_today_v1], Some(older_cur.clone()), None, 1),
        ),
        // Older page held in flight while a new song ends!
        GatedReply {
            method: "history.sessions:before",
            outcome: Ok(sessions_page_json(vec![ses_older.clone()], None, None, 1)),
            gate: Some(gate_older),
        },
        // Song ends -> Stats reload refreshes newest end (returns both sessions in order):
        reply("history.span:all-month", two_year_gap_span_json(2)),
        reply(
            "history.span:day:year",
            span_json(
                3,
                2,
                2,
                serde_json::json!([
                    { "period": "2016-03-03", "plays": 1, "days": 1, "layers": [] },
                    { "period": "2016-03-04", "plays": 2, "days": 1, "layers": [] }
                ]),
            ),
        ),
        reply(
            "history.sessions:refresh",
            sessions_page_json(vec![ses_older, ses_today_v2], None, None, 2),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "older edge read in flight", |cx| {
        page.read_with(cx, |p, _| p.feed.settled && p.feed.older_read.is_reading())
    });

    // Trigger Stats reload while older page is still in flight; then release stale older page.
    page.update(cx, |p, cx| p.load_all(cx));
    let _ = rel_older.send(());
    wait_for(cx, "refresh settled", |cx| is_idle(&page, cx));

    let keys: Vec<PlayId> = page.read_with(cx, |p, _| {
        p.feed
            .pages
            .iter()
            .flat_map(|pg| pg.sessions.iter())
            .map(|s| s.key)
            .collect()
    });
    assert_eq!(
        keys,
        vec![play_id_of(10), play_id_of(20)],
        "older session must sit strictly before newest session, never appended below it"
    );
    assert_eq!(
        page.read_with(cx, |p, _| p.feed.pages[0].sessions[1].session.plays.len()),
        2
    );
}

#[gpui::test]
fn metadata_reload_in_past_window_refreshes_all_loaded_days_via_multi_page_walk(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let mut p_mar3_old = test_play_json(10, "2016-03-03", 10, 0, true, 1);
    p_mar3_old["track"]["title"] = serde_json::json!("Old Mar 3 Title");
    let mut p_mar4_old = test_play_json(20, "2016-03-04", 10, 0, true, 1);
    p_mar4_old["track"]["title"] = serde_json::json!("Old Mar 4 Title");
    let mut p_mar3_new = p_mar3_old.clone();
    p_mar3_new["track"]["title"] = serde_json::json!("Renamed Mar 3 Title");
    let mut p_mar4_new = p_mar4_old.clone();
    p_mar4_new["track"]["title"] = serde_json::json!("Renamed Mar 4 Title");

    let ses_mar3_old = test_session_json(vec![p_mar3_old], Some(0), Some(0));
    let ses_mar4_old = test_session_json(vec![p_mar4_old], Some(0), Some(0));
    let ses_mar3_new = test_session_json(vec![p_mar3_new], Some(0), Some(0));
    let ses_mar4_new = test_session_json(vec![p_mar4_new], Some(0), Some(0));
    let cur_mar4 = serde_json::json!({
        "playedAtMs": 1_457_085_600_000_i64,
        "playId": play_id_of(20).to_string(),
    });
    let cur_newer = serde_json::json!({
        "playedAtMs": 1_457_200_000_000_i64,
        "playId": play_id_of(99).to_string(),
    });
    let year_v = |rev: u64| {
        span_json(
            2,
            2,
            rev,
            serde_json::json!([
                { "period": "2016-03-03", "plays": 1, "days": 1, "layers": [] },
                { "period": "2016-03-04", "plays": 1, "days": 1, "layers": [] }
            ]),
        )
    };
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open Day 2016-03-04 (past window with newer cursor); prefetches older Mar 3 page:
        reply("history.span:day:year", year_v(1)),
        reply(
            "history.sessions:date",
            sessions_page_json(
                vec![ses_mar4_old],
                Some(cur_mar4.clone()),
                Some(cur_newer.clone()),
                1,
            ),
        ),
        reply(
            "history.sessions:before",
            sessions_page_json(vec![ses_mar3_old], None, Some(cur_mar4.clone()), 1),
        ),
        // Metadata reload refreshes Mar 4 (around) AND walks before to refresh Mar 3 too:
        reply("history.span:all-month", two_year_gap_span_json(2)),
        reply("history.span:day:year", year_v(2)),
        reply(
            "history.sessions:around",
            sessions_page_json(
                vec![ses_mar4_new],
                Some(cur_mar4.clone()),
                Some(cur_newer),
                2,
            ),
        ),
        reply(
            "history.sessions:before",
            sessions_page_json(vec![ses_mar3_new], None, Some(cur_mar4), 2),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "both days loaded", |cx| {
        is_idle(&page, cx) && page.read_with(cx, |p, _| p.feed.total_plays() == 2)
    });

    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(
            ritornel_contract::LibraryEvent {
                catalog_revision: 0,
                library_revision: 2,
                changed: vec![LibraryChange::Metadata],
            },
        )));
    });
    cx.background_executor
        .advance_clock(SETTLE + Duration::from_millis(50));
    wait_for(cx, "metadata multi-page refresh settled", |cx| {
        is_idle(&page, cx)
    });

    let titles: Vec<String> = page.read_with(cx, |p, _| {
        p.feed
            .pages
            .iter()
            .flat_map(|pg| pg.sessions.iter())
            .flat_map(|s| s.session.plays.iter())
            .map(|pl| pl.play.play.track.title.clone().unwrap_or_default())
            .collect()
    });
    assert_eq!(
        titles,
        vec!["Renamed Mar 3 Title", "Renamed Mar 4 Title"],
        "metadata reload in a past window must refresh every loaded neighbouring day"
    );
}

#[gpui::test]
fn failed_refresh_retries_once_then_leaves_content_quietly(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let ses_v1 = test_session_json(
        vec![test_play_json(10, "2016-03-04", 10, 0, true, 1)],
        Some(0),
        Some(0),
    );
    let ses_v2 = test_session_json(
        vec![
            test_play_json(10, "2016-03-04", 10, 0, true, 2),
            test_play_json(11, "2016-03-04", 10, 4, false, 2),
        ],
        Some(0),
        Some(0),
    );
    let year_v = |plays: u64, rev: u64| {
        span_json(
            plays,
            1,
            rev,
            serde_json::json!([{
                "period": "2016-03-04",
                "plays": plays,
                "days": 1,
                "layers": []
            }]),
        )
    };
    let (spans_in, gate) = oneshot::channel();
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply("history.span:day:year", year_v(1, 1)),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses_v1], None, None, 1),
        ),
        // Reload 1: first refresh fails, automatic single retry succeeds -> updates to 2 plays!
        reply("history.span:all-month", two_year_gap_span_json(2)),
        reply("history.span:day:year", year_v(2, 2)),
        err_reply("history.sessions:refresh", ErrorCode::Internal, "transient"),
        reply(
            "history.sessions:refresh",
            sessions_page_json(vec![ses_v2], None, None, 2),
        ),
        // Reload 2: both attempts fail -> stops after 2 calls, keeps 2 plays, no error notice!
        reply("history.span:all-month", two_year_gap_span_json(3)),
        reply("history.span:day:year", year_v(2, 3)),
        GatedReply {
            gate: Some(gate),
            ..err_reply("history.sessions:refresh", ErrorCode::Internal, "down 1")
        },
        err_reply("history.sessions:refresh", ErrorCode::Internal, "down 2"),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    let notices: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let notices_log = Arc::clone(&notices);
    let _sub = cx.update(|cx| {
        cx.subscribe(&page, move |_, ev: &HistoryEvent, _| {
            if let HistoryEvent::Notice(msg) = ev {
                notices_log.lock().unwrap().push(*msg);
            }
        })
    });
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(cx, "day loaded", |cx| is_idle(&page, cx));

    // Reload 1: retries once and succeeds.
    let before1 = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.load_all(cx));
    wait_for(cx, "reload 1 settled", |cx| is_idle(&page, cx));
    assert_eq!(
        asked.lock().unwrap()[before1..]
            .iter()
            .filter(|(m, _)| m == "history.sessions")
            .count(),
        2
    );
    assert_eq!(page.read_with(cx, |p, _| p.feed.total_plays()), 2);

    // Reload 2: retries once then stops quietly, leaving 2 plays intact and no notice.
    let before2 = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.load_all(cx));
    // Any answer after the second failure would be a cue to try once more.
    wait_for(cx, "spans in", |cx| {
        page.read_with(cx, |p, _| {
            !p.all_river.is_reading() && !p.year_river.is_reading()
        })
    });
    let _ = spans_in.send(());
    wait_for(cx, "reload 2 settled", |cx| is_idle(&page, cx));
    assert_eq!(
        asked.lock().unwrap()[before2..]
            .iter()
            .filter(|(m, _)| m == "history.sessions")
            .count(),
        2
    );
    assert_eq!(page.read_with(cx, |p, _| p.feed.total_plays()), 2);
    assert!(
        page.read_with(cx, |p, _| !p.feed.initial.has_problem()
            && !p.feed.refresh_read.has_problem()),
        "failed refresh after retry must not leave an alarming error notice"
    );
    assert!(notices.lock().unwrap().is_empty());
}

#[gpui::test]
fn failed_seek_emits_notice_and_stays_where_reader_was(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let all_plays: Vec<Value> = (1..=25_u16)
        .map(|i| test_play_json(i, "2016-03-04", 10, u32::from(i), i == 1, 1))
        .collect();
    let first_15_v1 = test_session_json(all_plays[..15].to_vec(), Some(0), Some(10));
    let gap_10 = serde_json::json!({
        "sessionStartPlayId": play_id_of(1).to_string(),
        "playCount": 25,
        "omittedAfter": 0,
        "plays": all_plays[15..25],
        "libraryRevision": 1,
    });
    // Session grows to 26 plays -> refresh replaces it with first 15 + gap 11, then seek fails!
    let first_15_v2 = test_session_json(all_plays[..15].to_vec(), Some(0), Some(11));
    let year_v = |plays: u64, rev: u64| {
        span_json(
            plays,
            1,
            rev,
            serde_json::json!([{
                "period": "2016-03-04",
                "plays": plays,
                "days": 1,
                "layers": []
            }]),
        )
    };
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply("history.span:day:year", year_v(25, 1)),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![first_15_v1], None, None, 1),
        ),
        reply("history.session", gap_10),
        // Stats reload replaces session (count grew 25 -> 26), then seek RPC fails:
        reply("history.span:all-month", two_year_gap_span_json(2)),
        reply("history.span:day:year", year_v(26, 2)),
        reply(
            "history.sessions:refresh",
            sessions_page_json(vec![first_15_v2], None, None, 2),
        ),
        err_reply("history.session", ErrorCode::Internal, "gap down"),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let (page, vcx) = cx.add_window_view(|_, cx| shown_page(&link, cx));
    vcx.simulate_window_resize(vcx.window_handle(), size(px(1200.), px(400.)));
    let notices: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let notices_log = Arc::clone(&notices);
    let _sub = vcx.update(|_, cx| {
        cx.subscribe(&page, move |_, ev: &HistoryEvent, _| {
            if let HistoryEvent::Notice(msg) = ev {
                notices_log.lock().unwrap().push(*msg);
            }
        })
    });
    link.update(vcx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(vcx, "initial", |cx| is_idle(&page, cx));

    page.update(vcx, |p, cx| p.choose_when(ymd(2016, 3, 4), cx));
    wait_for(vcx, "day loaded", |cx| is_idle(&page, cx));
    let sk = page.read_with(vcx, |p, _| p.feed.pages[0].sessions[0].key);
    page.update(vcx, |p, cx| p.expand_session(sk, GapTarget::After, cx));
    wait_for(vcx, "expanded to 25", |cx| is_idle(&page, cx));

    // Scroll down to play 20 (well below top of day).
    let p20_top = page.read_with(vcx, |p, _| {
        p.feed
            .offset_of(&FeedAnchorKey::Play(play_id_of(20)))
            .unwrap()
            - 10.
    });
    let scroll = page.read_with(vcx, |p, _| p.scroll.clone());
    scroll.update(vcx, |s, cx| s.jump(p20_top - s.top(), 400., cx));
    assert!(scroll.read_with(vcx, |s, _| s.top()) > 200.);

    // Refresh replaces session and triggers seek for play 20, which fails:
    page.update(vcx, |p, cx| p.load_all(cx));
    wait_for(vcx, "failed post-refresh seek settled", |cx| {
        is_idle(&page, cx)
    });

    assert_eq!(
        notices.lock().unwrap().as_slice(),
        &[SEEK_FAILED_NOTICE],
        "failed seek must notify the listener that the play could not be reached"
    );
    assert!(
        scroll.read_with(vcx, |s, _| s.top()) > 100.,
        "failed post-refresh seek must stay near where the reader was instead of jumping to 0"
    );
}

#[gpui::test]
fn latest_plays_recovers_on_reload_and_stays_visible_while_refreshing(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (rel_refresh, gate_refresh) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let ses_v1 = dense_session(10, "2016-03-04", 10, 3);
    let ses_v2 = dense_session(20, "2016-03-05", 11, 4);
    let replies = vec![
        // Initial AllTime load: Latest plays FAILS!
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        err_reply("history.sessions:latest", ErrorCode::Internal, "rail down"),
        // Reload 1 -> MUST retry the failed rail and succeed with 3 plays!
        reply("history.span:all-month", tall_span_json(2)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.sessions:latest",
            sessions_page_json(vec![ses_v1], None, None, 2),
        ),
        // Reload 2 (gated) -> old rail stays visible while fresh rail is in flight!
        reply("history.span:all-month", tall_span_json(3)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        GatedReply {
            method: "history.sessions:latest",
            outcome: Ok(sessions_page_json(vec![ses_v2], None, None, 3)),
            gate: Some(gate_refresh),
        },
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial with failed rail", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.latest_problem().is_some()));

    // Reload 1 recovers the failed rail without manual click:
    page.update(cx, |p, cx| p.load_all(cx));
    wait_for(cx, "reload 1 recovered rail", |cx| is_idle(&page, cx));
    assert!(page.read_with(cx, |p, _| p.latest_problem().is_none()));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .latest_for_current()
            .map(|s| s.sessions[0].plays.len())),
        Some(3)
    );

    // Reload 2 keeps existing rail visible until refreshed data arrives:
    page.update(cx, |p, cx| p.load_all(cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .latest_for_current()
            .map(|s| s.sessions[0].plays.len())),
        Some(3),
        "reload must keep Latest plays rail visible while refreshing"
    );
    let _ = rel_refresh.send(());
    wait_for(cx, "reload 2 replaced rail", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p
            .latest_for_current()
            .map(|s| s.sessions[0].plays.len())),
        Some(4)
    );
}

#[gpui::test]
fn leaving_all_time_cancels_inflight_latest_plays_read(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_latest, gate_latest) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        GatedReply {
            method: "history.sessions:latest",
            outcome: Ok(sessions_page_json(
                vec![dense_session(1, "2016-03-04", 10, 2)],
                None,
                None,
                1,
            )),
            gate: Some(gate_latest),
        },
        // Year(2018) view:
        reply(
            "history.span:day:year",
            span_json(5, 1, 1, serde_json::json!([])),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "latest read in flight", |cx| {
        page.read_with(cx, |p, _| p.latest_reads.is_reading())
    });

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    assert!(
        page.read_with(cx, |p, _| !p.latest_reads.is_reading()),
        "leaving All time must cancel in-flight Latest plays read immediately"
    );
    let _ = rel_latest.send(());
    wait_for(cx, "year settled", |cx| is_idle(&page, cx));
    assert!(
        page.read_with(cx, |p, _| p.latest_for_current().is_none()),
        "late answer from cancelled Latest plays read must be dropped"
    );
}

#[gpui::test]
fn scoped_day_stats_reload_adds_trailing_and_middle_gap_as_other_music_and_artist_play(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let sub = HistorySubject::Artist {
        artist_id: Some(ritornel_contract::EntityId::from_bytes([7; 16])),
        key: None,
    };
    let artist = ChosenMusic::new(sub, "Alder".to_owned(), None, None);

    // 5 artist plays -> +6 other plays -> +3 artist plays (14 total plays in one session).
    let mk_artist = |i: u16, min: u32, start: bool| {
        let mut p = test_play_json(i, "2016-03-04", 10, min, start, 1);
        p["matched"] = Value::Bool(true);
        p
    };
    let p1_5: Vec<Value> = (1..=5_u16)
        .map(|i| mk_artist(i, u32::from(i), i == 1))
        .collect();
    let mut ses_v1 = test_session_json(p1_5.clone(), Some(0), Some(0));
    ses_v1["playCount"] = Value::from(5);
    ses_v1["matchedCount"] = Value::from(5);

    // Step 2: 6 plays of other music follow -> header 11 plays, 5 rows, "6 more plays" at end.
    let mut ses_v2 = test_session_json(p1_5.clone(), Some(0), Some(6));
    ses_v2["playCount"] = Value::from(11);
    ses_v2["matchedCount"] = Value::from(5);
    ses_v2["endedAtMs"] = Value::from(1_457_086_260_000_i64);

    // Step 3: artist returns (+3 plays) -> header 14 plays, 8 rows, "6 more plays" middle gap.
    let mut p12_14: Vec<Value> = (12..=14_u16)
        .map(|i| mk_artist(i, u32::from(i), false))
        .collect();
    p12_14[0]["omittedBefore"] = Value::from(6);
    let mut plays_v3 = p1_5;
    plays_v3.extend(p12_14);
    let mut ses_v3 = test_session_json(plays_v3, Some(0), Some(0));
    ses_v3["playCount"] = Value::from(14);
    ses_v3["matchedCount"] = Value::from(8);
    ses_v3["endedAtMs"] = Value::from(1_457_086_440_000_i64);

    let year_v = |plays: u64, rev: u64| {
        span_json(
            plays,
            1,
            rev,
            serde_json::json!([{
                "period": "2016-03-04",
                "plays": plays,
                "days": 1,
                "layers": []
            }]),
        )
    };
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Initial restore of chosen artist at Day 2016-03-04:
        reply("history.span:month", month_span_json(5, 1, "2016-03", 1)),
        reply("history.span:day:year", year_v(5, 1)),
        reply(
            "history.sessions:date",
            sessions_page_json(vec![ses_v1], None, None, 1),
        ),
        // Real Stats event #1 (6 plays of other music follow):
        reply("history.span:all-month", two_year_gap_span_json(2)),
        reply(
            "history.span:sub-month",
            month_span_json(5, 1, "2016-03", 2),
        ),
        reply("history.span:day:year", year_v(5, 2)),
        reply(
            "history.sessions:refresh",
            sessions_page_json(vec![ses_v2], None, None, 2),
        ),
        // Real Stats event #2 (artist comes back with 3 plays):
        reply("history.span:all-month", two_year_gap_span_json(3)),
        reply(
            "history.span:sub-month",
            month_span_json(8, 1, "2016-03", 3),
        ),
        reply("history.span:day:year", year_v(8, 3)),
        reply(
            "history.sessions:refresh",
            sessions_page_json(vec![ses_v3], None, None, 3),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));

    let visit = HistoryVisit {
        what: HistoryWhat::Subject(Arc::new(artist)),
        when: ymd(2016, 3, 4),
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists::default(),
        top: 0.,
        feed_anchor: None,
    };
    page.update(cx, |p, cx| p.restore(&visit, cx));
    wait_for(cx, "scoped day loaded", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.feed.total_plays()), 5);

    // Event 1: 6 plays of other music follow -> header 11 plays, 5 rows, "6 more plays" tail.
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(
            ritornel_contract::LibraryEvent {
                catalog_revision: 0,
                library_revision: 2,
                changed: vec![LibraryChange::Stats],
            },
        )));
    });
    cx.background_executor
        .advance_clock(SETTLE + Duration::from_millis(50));
    wait_for(cx, "stats reload 1 settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        let fs = &p.feed.pages[0].sessions[0];
        assert_eq!(fs.session.play_count, Some(11));
        assert_eq!(fs.session.plays.len(), 5);
        assert_eq!(fs.session.omitted_after, Some(6));
        assert!(p.feed.items.iter().any(|it| matches!(
            it,
            FeedItem::SessionHeader {
                count: Some(c),
                ..
            } if c == "11 plays"
        )));
        assert!(p.feed.items.iter().any(|it| matches!(
            it,
            FeedItem::MoreRow {
                target: GapTarget::After,
                omitted: Some(6),
                ..
            }
        )));
    });

    // Event 2: artist returns (+3 plays) -> header 14 plays, 8 rows, "6 more plays" middle gap.
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(
            ritornel_contract::LibraryEvent {
                catalog_revision: 0,
                library_revision: 3,
                changed: vec![LibraryChange::Stats],
            },
        )));
    });
    cx.background_executor
        .advance_clock(SETTLE + Duration::from_millis(50));
    wait_for(cx, "stats reload 2 settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        let fs = &p.feed.pages[0].sessions[0];
        assert_eq!(fs.session.play_count, Some(14));
        assert_eq!(fs.session.plays.len(), 8);
        assert_eq!(fs.session.omitted_after, Some(0));
        assert_eq!(fs.middle_gaps, vec![(play_id_of(12), Some(6))]);
        assert!(p.feed.items.iter().any(|it| matches!(
            it,
            FeedItem::SessionHeader {
                count: Some(c),
                ..
            } if c == "14 plays"
        )));
        assert!(p.feed.items.iter().any(|it| matches!(
            it,
            FeedItem::MoreRow {
                target: GapTarget::Middle {
                    left,
                    right,
                    ..
                },
                omitted: Some(6),
                ..
            } if *left == play_id_of(5) && *right == play_id_of(12)
        )));
    });
}

#[test]
fn lens_availability_and_clamp_follow_scope_rules() {
    assert_eq!(
        HistoryLens::for_when(HistoryWhen::AllTime, false),
        &[
            HistoryLens::MostPlayed,
            HistoryLens::MostDays,
            HistoryLens::GoneQuiet
        ]
    );
    assert_eq!(
        HistoryLens::for_when(HistoryWhen::Year(2024), false),
        &[
            HistoryLens::MostPlayed,
            HistoryLens::MostDays,
            HistoryLens::New,
            HistoryLens::CameBack,
            HistoryLens::OnlyThen
        ]
    );
    assert_eq!(
        HistoryLens::for_when(HistoryWhen::Year(2024), true),
        &[
            HistoryLens::MostPlayed,
            HistoryLens::MostDays,
            HistoryLens::New,
            HistoryLens::OnlyThen
        ]
    );
    let mar = ym(2024, 3);
    assert_eq!(
        HistoryLens::for_when(mar, false),
        &[
            HistoryLens::MostPlayed,
            HistoryLens::MostDays,
            HistoryLens::New,
            HistoryLens::CameBack,
            HistoryLens::OnlyThen
        ]
    );
    assert_eq!(
        HistoryLens::for_when(mar, true),
        &[
            HistoryLens::MostPlayed,
            HistoryLens::MostDays,
            HistoryLens::New,
            HistoryLens::OnlyThen
        ]
    );
    assert!(HistoryLens::for_when(ymd(2024, 3, 4), false).is_empty());

    assert!(HistoryLens::CameBack.available_for(HistoryWhen::Year(2024), false));
    assert!(!HistoryLens::CameBack.available_for(HistoryWhen::Year(2024), true));
    assert!(HistoryLens::CameBack.available_for(mar, false));
    assert!(!HistoryLens::CameBack.available_for(mar, true));
    assert!(HistoryLens::New.available_for(HistoryWhen::Year(2024), true));
    assert!(HistoryLens::OnlyThen.available_for(mar, true));

    assert_eq!(HistoryLens::New.clamp_for(mar), HistoryLens::New);
    assert_eq!(
        HistoryLens::New.clamp_for(HistoryWhen::Year(2024)),
        HistoryLens::New
    );
    assert_eq!(
        HistoryLens::New.clamp_for(HistoryWhen::AllTime),
        HistoryLens::MostPlayed
    );
    assert_eq!(
        HistoryLens::New.clamp_for(ymd(2024, 3, 4)),
        HistoryLens::MostPlayed
    );
    assert_eq!(
        HistoryLens::GoneQuiet.clamp_for(HistoryWhen::AllTime),
        HistoryLens::GoneQuiet
    );
    assert_eq!(
        HistoryLens::GoneQuiet.clamp_for(HistoryWhen::Year(2024)),
        HistoryLens::MostPlayed
    );
    assert_eq!(
        HistoryLens::MostDays.clamp_for(ymd(2024, 3, 4)),
        HistoryLens::MostPlayed
    );
}

fn heard_artists_with_dates(
    names: &[(&str, u64, &str, &str, Option<&str>)],
    total: u64,
    rev: u64,
) -> Value {
    let artists: Vec<HeardArtist> = names
        .iter()
        .enumerate()
        .map(|(i, &(name, plays, first, last, before))| HeardArtist {
            key: format!("k-{i}-{name}"),
            name: name.to_owned(),
            artist_id: None,
            subject: Some(HistorySubject::Artist {
                artist_id: None,
                key: Some(format!("k-{i}-{name}")),
            }),
            image_id: None,
            portrait: None,
            dominant_color: None,
            heard: Heard {
                plays,
                days: Some(4),
                first_played_date: Some(first.to_owned()),
                last_played_date: Some(last.to_owned()),
                lifetime_plays: Some(plays),
                lifetime_first_played_date: Some(first.to_owned()),
                lifetime_last_played_date: Some(last.to_owned()),
                last_played_before_scope: before.map(str::to_owned),
                ..Default::default()
            },
        })
        .collect();
    serde_json::to_value(HeardArtists {
        artists,
        total,
        library_revision: rev,
    })
    .unwrap()
}

#[gpui::test]
fn lenses_query_filters_drop_stale_answers_and_cache_per_lens(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let (rel_new_artists, gate_new_artists) = oneshot::channel();
    let replies = vec![
        // Initial AllTime (MostPlayed):
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(3, 18, 1)),
        reply("history.albums", rich_albums_json(2, 10, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // GoneQuiet at AllTime (span is reused from cache; only lists are read):
        reply(
            "history.artists",
            heard_artists_with_dates(&[("Old Band", 12, "2012-03-01", "2016-11-08", None)], 1, 1),
        ),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Open Year(2018) (MostPlayed):
        reply(
            "history.span:day:year",
            span_json(
                25,
                8,
                1,
                serde_json::json!([
                    {"period": "2018-03-04", "plays": 25, "days": 1, "layers": []}
                ]),
            ),
        ),
        reply("history.artists", rich_artists_json(3, 20, 1)),
        reply("history.albums", rich_albums_json(2, 12, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Switch to New at Year(2018): artists gated so it arrives AFTER CameBack:
        GatedReply {
            method: "history.artists",
            outcome: Ok(heard_artists_with_dates(
                &[("Fresh Act", 9, "2018-04-14", "2018-08-01", None)],
                1,
                1,
            )),
            gate: Some(gate_new_artists),
        },
        reply("history.albums", rich_albums_json(1, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Switch to CameBack at Year(2018) while New is still in flight:
        reply(
            "history.artists",
            heard_artists_with_dates(
                &[(
                    "Returning Act",
                    7,
                    "2018-05-02",
                    "2018-09-01",
                    Some("2015-01-10"),
                )],
                2,
                1,
            ),
        ),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Switch to OnlyThen at Year(2018):
        reply(
            "history.artists",
            heard_artists_with_dates(&[("Brief Act", 5, "2018-06-10", "2018-06-15", None)], 1, 1),
        ),
        reply("history.albums", rich_albums_json(0, 0, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time settled", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());

    // At AllTime: Gone quiet is offered; New / Came back / Only then are not.
    assert!(cx.debug_bounds("history-lens-quiet").is_some());
    assert!(cx.debug_bounds("history-lens-new").is_none());
    assert!(cx.debug_bounds("history-lens-back").is_none());
    assert!(cx.debug_bounds("history-lens-only").is_none());

    // Clicking GoneQuiet sends filter = "gone_quiet" and does not re-read history.span.
    let before_quiet = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.set_lens(HistoryLens::GoneQuiet, cx));
    wait_for(cx, "gone quiet settled", |cx| is_idle(&page, cx));
    {
        let calls = asked.lock().unwrap();
        assert_eq!(
            calls[before_quiet..]
                .iter()
                .filter(|(m, _)| m == "history.span")
                .count(),
            0,
            "toggling lens must reuse cached span instead of re-reading history.span"
        );
        let quiet_artists = calls[before_quiet..]
            .iter()
            .find(|(m, _)| m == "history.artists")
            .unwrap();
        assert_eq!(quiet_artists.1["filter"], "gone_quiet");
        assert_eq!(quiet_artists.1["order"], "plays");
    }
    assert_eq!(
        page.read_with(cx, |p, _| p.unfiltered_list_total(ListKind::Artists)),
        Some(18)
    );

    // Opening Year(2018) resets GoneQuiet -> MostPlayed and offers New / Came back / Only then.
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018 settled", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    assert_eq!(page.read_with(cx, |p, _| p.lens), HistoryLens::MostPlayed);
    assert!(cx.debug_bounds("history-lens-new").is_some());
    assert!(cx.debug_bounds("history-lens-back").is_some());
    assert!(cx.debug_bounds("history-lens-only").is_some());
    assert!(cx.debug_bounds("history-lens-quiet").is_none());

    // Switch to New (artists gated), then immediately switch to CameBack.
    page.update(cx, |p, cx| p.set_lens(HistoryLens::New, cx));
    wait_for(cx, "New artists parked on server", |cx| {
        page.read_with(cx, |p, _| p.reading_lists.slot(ListKind::Artists).is_some())
            && asked
                .lock()
                .unwrap()
                .iter()
                .any(|(m, p)| m == "history.artists" && p["filter"] == "new")
    });
    // Filtered lens placeholder must not borrow unfiltered MostPlayed total (20).
    assert_eq!(
        page.read_with(cx, |p, _| p.known_list_total(ListKind::Artists)),
        None
    );

    page.update(cx, |p, cx| p.set_lens(HistoryLens::CameBack, cx));
    let _ = rel_new_artists.send(());
    wait_for(cx, "CameBack settled", |cx| is_idle(&page, cx));
    page.read_with(cx, |p, _| {
        let v = p.view.as_ref().unwrap();
        assert_eq!(v.lens, HistoryLens::CameBack);
        let artists = v.artists.ready().unwrap();
        assert_eq!(artists.items.len(), 1);
        assert_eq!(artists.items[0].name, "Returning Act");
    });

    // Switch to OnlyThen, then back to cached CameBack -> zero new RPCs on cache hit.
    page.update(cx, |p, cx| p.set_lens(HistoryLens::OnlyThen, cx));
    wait_for(cx, "OnlyThen settled", |cx| is_idle(&page, cx));
    assert!(
        asked
            .lock()
            .unwrap()
            .iter()
            .any(|(m, p)| m == "history.artists" && p["filter"] == "came_back")
    );
    assert!(
        asked
            .lock()
            .unwrap()
            .iter()
            .any(|(m, p)| m == "history.artists" && p["filter"] == "only_then")
    );
    let before_cached_back = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.set_lens(HistoryLens::CameBack, cx));
    cx.run_until_parked();
    assert_eq!(
        asked.lock().unwrap().len(),
        before_cached_back,
        "returning to a cached lens must issue no new RPCs"
    );
}

#[gpui::test]
fn lens_server_invalid_refusal_shows_quiet_unavailable_without_error_or_retry(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(2, 2, 1)),
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Year(2018) MostPlayed:
        reply(
            "history.span:day:year",
            span_json(
                10,
                3,
                1,
                serde_json::json!([
                    {"period": "2018-03-04", "plays": 10, "days": 1, "layers": []}
                ]),
            ),
        ),
        reply("history.artists", rich_artists_json(2, 2, 1)),
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // New: server refuses artists with ErrorCode::Invalid:
        err_reply("history.artists", ErrorCode::Invalid, "not allowed"),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // OnlyThen: server fails artists with ErrorCode::Internal (retryable error):
        err_reply("history.artists", ErrorCode::Internal, "db failed"),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time settled", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018 settled", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.set_lens(HistoryLens::New, cx));
    wait_for(cx, "New settled with invalid refusal", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .artists
            .failed()
            .copied()),
        Some(ListError::NotAvailable)
    );
    assert!(
        cx.debug_bounds("history-list-unavailable-artists")
            .is_some(),
        "ErrorCode::Invalid must render quiet Not available here state"
    );
    assert!(
        cx.debug_bounds("history-list-error-artists").is_none(),
        "ErrorCode::Invalid must not render an error notice or retry"
    );

    page.update(cx, |p, cx| p.set_lens(HistoryLens::OnlyThen, cx));
    wait_for(cx, "OnlyThen settled with internal error", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-list-error-artists").is_some());
    assert!(
        cx.debug_bounds("history-list-unavailable-artists")
            .is_none()
    );
}

#[gpui::test]
fn lens_survives_restore_and_resets_when_unavailable_across_when_changes(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(2, 2, 1)),
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Year(2018) MostPlayed:
        reply(
            "history.span:day:year",
            span_json(
                25,
                8,
                1,
                serde_json::json!([
                    {"period": "2018-03-04", "plays": 25, "days": 1, "layers": []}
                ]),
            ),
        ),
        reply("history.artists", rich_artists_json(2, 2, 1)),
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Year(2018) New:
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // Month(2018, 3) keeps New:
        reply(
            "history.span:day_hour:month",
            span_json(
                25,
                1,
                1,
                serde_json::json!([
                    {"period": "2018-03-04", "plays": 25, "days": 1, "layers": []}
                ]),
            ),
        ),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // AllTime GoneQuiet:
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time settled", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018 settled", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.set_lens(HistoryLens::New, cx));
    wait_for(cx, "2018 New settled", |cx| is_idle(&page, cx));
    let year_new_visit = page.read_with(cx, |p, cx| p.visit(cx));
    assert_eq!(year_new_visit.lens, HistoryLens::New);

    // Moving Year -> Month keeps New.
    page.update(cx, |p, cx| p.choose_when(ym(2018, 3), cx));
    wait_for(cx, "March 2018 New settled", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.lens), HistoryLens::New);

    // Moving Month -> AllTime resets New -> MostPlayed.
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));
    wait_for(cx, "AllTime after Month settled", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.lens), HistoryLens::MostPlayed);

    // Restoring Year(2018) + New visit brings New back.
    page.update(cx, |p, cx| p.restore(&year_new_visit, cx));
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.lens), HistoryLens::New);

    // Restoring an impossible visit (AllTime + New) clamps to MostPlayed.
    let invalid_visit = HistoryVisit {
        when: HistoryWhen::AllTime,
        lens: HistoryLens::New,
        ..HistoryVisit::default()
    };
    page.update(cx, |p, cx| p.restore(&invalid_visit, cx));
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.lens), HistoryLens::MostPlayed);

    // AllTime + GoneQuiet survives restore and resets to MostPlayed when opening a Year.
    page.update(cx, |p, cx| p.set_lens(HistoryLens::GoneQuiet, cx));
    wait_for(cx, "AllTime GoneQuiet settled", |cx| is_idle(&page, cx));
    let quiet_visit = page.read_with(cx, |p, cx| p.visit(cx));
    assert_eq!(quiet_visit.lens, HistoryLens::GoneQuiet);
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.lens), HistoryLens::MostPlayed);
    page.update(cx, |p, cx| p.restore(&quiet_visit, cx));
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |p, _| p.lens), HistoryLens::GoneQuiet);
}

#[gpui::test]
fn song_neighbors_load_retry_click_years_below_and_image_habits(cx: &mut gpui::TestAppContext) {
    use ritornel_contract::NeighborSongs;
    use std::collections::HashMap;

    cx.executor().allow_parking();
    let img_a = Id::from_bytes([0xA1; 16]);
    let img_b = Id::from_bytes([0xB2; 16]);
    let img_missing = Id::from_bytes([0xC3; 16]);
    let mut routes = HashMap::new();
    routes.insert(img_a, ArtReply::Ok(test_jpeg([20, 110, 210])));
    routes.insert(img_b, ArtReply::Ok(test_jpeg([210, 90, 40])));
    routes.insert(img_missing, ArtReply::NotFound);
    let (art_addr, art_requests) = art_server(routes);

    let song_main = song_what("Harbor", 0x33);
    let next_history_only_sub = HistorySubject::Song {
        recording_id: None,
        artist_key: Some("stranger".into()),
        title_key: Some("afterglow".into()),
    };
    let prev_sub = HistorySubject::Song {
        recording_id: Some(Id::from_bytes([0x44; 16]).into()),
        artist_key: None,
        title_key: None,
    };
    let neighbor_song =
        |sub: HistorySubject, title: &str, artist: &str, img: Id, transitions: u64| NeighborSong {
            subject: sub,
            title: title.to_owned(),
            artist_name: artist.to_owned(),
            artist_subject: Some(HistorySubject::Artist {
                artist_id: None,
                key: Some(artist.to_lowercase()),
            }),
            image_id: Some(img.into()),
            dominant_color: None,
            transitions,
            days: transitions,
            first_transition_date: Some("2018-03-01".into()),
            last_transition_date: Some("2018-03-14".into()),
            lifetime_plays: Some(transitions * 3),
            lifetime_first_played_date: Some("2016-01-02".into()),
            lifetime_last_played_date: Some("2018-03-14".into()),
        };
    let next_songs_v1 = serde_json::to_value(NeighborSongs {
        songs: vec![neighbor_song(
            next_history_only_sub.clone(),
            "Afterglow",
            "Stranger",
            img_a,
            7,
        )],
        total: 1,
        library_revision: 1,
    })
    .unwrap();
    let next_songs_v2 = serde_json::to_value(NeighborSongs {
        songs: vec![neighbor_song(
            next_history_only_sub.clone(),
            "Afterglow",
            "Stranger",
            img_b,
            7,
        )],
        total: 1,
        library_revision: 2,
    })
    .unwrap();
    let prev_songs = serde_json::to_value(NeighborSongs {
        songs: vec![neighbor_song(
            prev_sub.clone(),
            "Overture",
            "Alder",
            img_missing,
            4,
        )],
        total: 1,
        library_revision: 1,
    })
    .unwrap();
    let song_span = month_span_json(18, 9, "2018-03", 1);
    let latest_ses = serde_json::json!({
        "sessionStartPlayId": play_id_of(50).to_string(),
        "startedAtMs": day_ms("2016-03-04", 18, 10),
        "endedAtMs": day_ms("2016-03-04", 18, 15),
        "playCount": 1,
        "omittedBefore": 0,
        "omittedAfter": 0,
        "plays": [
            scoped_play_json(50, "2016-03-04", (18, 10), true, true, Some(0), (false, false))
        ],
    });
    let latest_for_song = sessions_page_json(vec![latest_ses], None, None, 1);

    let replies = vec![
        // Initial All music + All time:
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply("history.sessions:latest", latest_for_song.clone()),
        // Song at All time: Played next fails first while Played before & Latest succeed:
        reply("history.span:sub-month", song_span.clone()),
        err_reply("history.neighbors:next", ErrorCode::Internal, "next down"),
        reply("history.neighbors:previous", prev_songs.clone()),
        reply("history.sessions:latest", latest_for_song.clone()),
        // Retry Played next succeeds with img_a:
        reply("history.neighbors:next", next_songs_v1),
        // LibraryChange::Metadata reload returns img_b for the same neighbor subject:
        reply("history.span:all-month", two_year_gap_span_json(2)),
        reply(
            "history.span:sub-month",
            month_span_json(18, 9, "2018-03", 2),
        ),
        reply("history.neighbors:next", next_songs_v2),
        reply("history.neighbors:previous", prev_songs),
        reply("history.sessions:latest", latest_for_song),
        // Clicking Afterglow opens that history-only song subject:
        reply(
            "history.span:sub-month",
            month_span_json(7, 5, "2018-03", 2),
        ),
        reply(
            "history.neighbors:next",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
        reply(
            "history.neighbors:previous",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 2 }),
        ),
    ];

    let (net, asked) = gated_hub(replies, None);
    let net = net.with_art(art_addr, vec![THUMB_PX]);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1280.), px(900.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time settled", |cx| is_idle(&page, cx));

    let before_song = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_what(song_main.clone(), false, cx));
    wait_for(cx, "song settled with next failure", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());

    // No lens bar on a Song page; Played next failed while Played before loaded.
    assert!(cx.debug_bounds("history-lens-bar").is_none());
    assert!(cx.debug_bounds("history-list-error-played-next").is_some());
    assert!(cx.debug_bounds("hist-played-before-0").is_some());
    assert!(cx.debug_bounds("history-latest-plays").is_some());
    {
        let calls = asked.lock().unwrap();
        assert!(
            !calls[before_song..].iter().any(|(m, _)| matches!(
                m.as_str(),
                "history.artists" | "history.albums" | "history.songs"
            )),
            "Song at AllTime must not call artists/albums/songs"
        );
    }

    // Retrying Played next issues ONLY history.neighbors (direction: next).
    let before_retry = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.retry_neighbor(NeighborDirection::Next, cx));
    wait_for(cx, "Played next retried", |cx| is_idle(&page, cx));
    assert!(cx.refresh().is_ok());
    {
        let calls = asked.lock().unwrap();
        let retry_calls: Vec<_> = calls[before_retry..]
            .iter()
            .map(|(m, p)| (m.as_str(), p["direction"].as_str()))
            .collect();
        assert_eq!(retry_calls, vec![("history.neighbors", Some("next"))]);
    }

    // Layout: Played next / Played before sit beside Latest plays, and Years sits BELOW both
    // spanning full content width (wider than either neighbor column).
    let next_box = cx.debug_bounds("hist-played-next-0").unwrap();
    let before_box = cx.debug_bounds("hist-played-before-0").unwrap();
    let latest_box = cx.debug_bounds("history-latest-plays").unwrap();
    let years_box = cx.debug_bounds("history-years-section").unwrap();
    assert!(
        f32::from(latest_box.origin.x) > f32::from(next_box.origin.x),
        "Latest plays must sit to the right of Played next"
    );
    assert!(
        f32::from(years_box.origin.y) >= f32::from(next_box.bottom())
            && f32::from(years_box.origin.y) >= f32::from(before_box.bottom()),
        "Years must sit below Played next and Played before"
    );
    assert!(
        f32::from(years_box.size.width) > f32::from(next_box.size.width) + 200.,
        "Years must span the full content width underneath both columns"
    );

    // Wait for image fetches: img_a succeeds, img_missing 404s cleanly with no retry storm.
    let missing_wire = ImageId::from(img_missing).to_string();
    wait_for(cx, "neighbor art fetched", |cx| {
        page.read_with(cx, |p, _| {
            p.thumbs.contains(img_a, THUMB_PX) && !p.thumbs.has_in_flight()
        }) && art_requests.lock().unwrap().contains(&missing_wire)
    });
    for _ in 0..3 {
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();
    }
    let before_box_after_404 = cx.debug_bounds("hist-played-before-0").unwrap();
    assert_eq!(before_box_after_404.size, before_box.size);
    let missing_hits = art_requests
        .lock()
        .unwrap()
        .iter()
        .filter(|id| *id == &missing_wire)
        .count();
    assert_eq!(missing_hits, 1, "404 neighbor art must not retry-storm");

    // LibraryChange::Metadata reload swaps image_id to img_b for the same subject ->
    // image cache keys by image_id, never sticking on img_a.
    link.update(cx, |_, cx| {
        cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
            library_revision: 2,
            catalog_revision: 2,
            changed: vec![LibraryChange::Metadata],
        })));
    });
    cx.background_executor.advance_clock(SETTLE);
    wait_for(cx, "metadata reload settled", |cx| {
        is_idle(&page, cx) && read_at(&page, cx) == 2
    });
    assert!(cx.refresh().is_ok());
    wait_for(cx, "new neighbor image_id fetched", |cx| {
        page.read_with(cx, |p, _| p.thumbs.contains(img_b, THUMB_PX))
    });

    // Clicking history-only Played next row switches what to that song's subject.
    let click_box = cx.debug_bounds("hist-played-next-0").unwrap();
    cx.simulate_click(click_box.center(), gpui::Modifiers::none());
    wait_for(cx, "switched to neighbor song", |cx| is_idle(&page, cx));
    assert_eq!(
        page.read_with(cx, |p, _| p.what.subject().cloned()),
        Some(next_history_only_sub)
    );
}

#[gpui::test]
fn invalid_response_scopes_unavailable_to_filtered_refresh_only(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let song_main = song_what("Harbor", 0x35);
    let replies = vec![
        // 1) Unfiltered AllTime MostPlayed: artists returns Invalid -> retryable error,
        // NOT quiet "Not available here.".
        reply("history.span:all-month", two_year_gap_span_json(1)),
        err_reply("history.artists", ErrorCode::Invalid, "bad cursor"),
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        // 2) Year(2018) MostPlayed -> switch to New (collapsed succeeds with total 12) ->
        // Expand artists returns Invalid -> must keep loaded collapsed rows!
        reply(
            "history.span:day:year",
            span_json(
                20,
                5,
                1,
                serde_json::json!([
                    {"period": "2018-03-04", "plays": 20, "days": 1, "layers": []}
                ]),
            ),
        ),
        reply("history.artists", rich_artists_json(6, 12, 1)),
        reply("history.albums", rich_albums_json(2, 2, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        reply("history.artists", rich_artists_json(6, 12, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply(
            "history.songs",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
        err_reply("history.artists", ErrorCode::Invalid, "limit rejected"),
        // 3) Song at AllTime: history.neighbors(next) returns Invalid -> retryable error,
        // NOT quiet "Not available here.".
        reply(
            "history.span:sub-month",
            month_span_json(12, 4, "2018-03", 1),
        ),
        err_reply("history.neighbors:next", ErrorCode::Invalid, "bad scope"),
        reply(
            "history.neighbors:previous",
            serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 }),
        ),
    ];

    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(800.)));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time settled with unfiltered Invalid", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .unwrap()
            .artists
            .failed()
            .copied()),
        Some(ListError::Failed),
        "unfiltered Invalid must map to retryable Failed, never NotAvailable"
    );
    assert!(cx.debug_bounds("history-list-error-artists").is_some());
    assert!(
        cx.debug_bounds("history-list-unavailable-artists")
            .is_none()
    );

    // Filtered New lens: collapsed load succeeds, then expanding receives Invalid ->
    // already-loaded rows must stay intact and toggle collapses back.
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::Year(2018), cx));
    wait_for(cx, "2018 settled", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.set_lens(HistoryLens::New, cx));
    wait_for(cx, "2018 New settled", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.toggle_expand(ListKind::Artists, cx));
    wait_for(cx, "2018 New expand Invalid settled", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());
    page.read_with(cx, |p, _| {
        assert!(!p.expanded.artists, "failed expand collapses toggle");
        let artists = p.view.as_ref().unwrap().artists.ready();
        assert_eq!(
            artists.map(|s| s.items.len()),
            Some(6),
            "Invalid on Expand must never overwrite already-loaded collapsed rows"
        );
    });
    assert!(
        cx.debug_bounds("history-list-unavailable-artists")
            .is_none()
    );

    // Song at AllTime: Invalid on history.neighbors must show retryable error.
    page.update(cx, |p, cx| p.choose_when(HistoryWhen::AllTime, cx));
    page.update(cx, |p, cx| p.choose_what(song_main, false, cx));
    wait_for(cx, "song neighbors Invalid settled", |cx| {
        is_idle(&page, cx)
    });
    assert!(cx.refresh().is_ok());
    assert!(cx.debug_bounds("history-list-error-played-next").is_some());
    assert!(
        cx.debug_bounds("history-list-unavailable-played-next")
            .is_none()
    );
}

#[gpui::test]
fn song_neighbors_cache_is_shared_across_lenses(cx: &mut gpui::TestAppContext) {
    use ritornel_contract::NeighborSongs;

    cx.executor().allow_parking();
    let song_main = song_what("Harbor", 0x36);
    let neighbor_next = serde_json::to_value(NeighborSongs {
        songs: vec![NeighborSong {
            subject: HistorySubject::Song {
                recording_id: None,
                artist_key: Some("alder".into()),
                title_key: Some("beacon".into()),
            },
            title: "Beacon".into(),
            artist_name: "Alder".into(),
            artist_subject: None,
            image_id: None,
            dominant_color: None,
            transitions: 5,
            days: 3,
            first_transition_date: Some("2018-03-01".into()),
            last_transition_date: Some("2018-03-10".into()),
            lifetime_plays: Some(9),
            lifetime_first_played_date: Some("2017-01-01".into()),
            lifetime_last_played_date: Some("2018-03-10".into()),
        }],
        total: 1,
        library_revision: 1,
    })
    .unwrap();
    let empty_songs = serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 });

    let replies = vec![
        // Initial AllTime MostPlayed:
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply("history.songs", empty_songs.clone()),
        // First Song visit under MostPlayed:
        reply(
            "history.span:sub-month",
            month_span_json(12, 4, "2018-03", 1),
        ),
        reply("history.neighbors:next", neighbor_next),
        reply("history.neighbors:previous", empty_songs.clone()),
        // Switch All music to GoneQuiet:
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply("history.songs", empty_songs),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time settled", |cx| is_idle(&page, cx));

    page.update(cx, |p, cx| p.choose_what(song_main.clone(), false, cx));
    wait_for(cx, "song under MostPlayed settled", |cx| is_idle(&page, cx));
    assert_eq!(
        asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "history.neighbors")
            .count(),
        2
    );

    // Return to All music, switch to GoneQuiet, then enter the same song again.
    page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
    wait_for(cx, "back to All music", |cx| is_idle(&page, cx));
    page.update(cx, |p, cx| p.set_lens(HistoryLens::GoneQuiet, cx));
    wait_for(cx, "GoneQuiet settled", |cx| is_idle(&page, cx));

    let before_reenter = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_what(song_main, false, cx));
    wait_for(cx, "song under GoneQuiet settled", |cx| is_idle(&page, cx));
    assert_eq!(page.read_with(cx, |p, _| p.lens), HistoryLens::GoneQuiet);
    assert_eq!(
        page.read_with(cx, |p, _| p
            .neighbors_for_current()
            .and_then(|n| n.next.ready())
            .map(|s| s.items.len())),
        Some(1),
        "cached neighbors must stay ready across lens changes"
    );
    assert_eq!(
        asked.lock().unwrap()[before_reenter..]
            .iter()
            .filter(|(m, _)| m == "history.neighbors")
            .count(),
        0,
        "re-entering the same song under a different lens must not re-read history.neighbors"
    );
}

#[gpui::test]
fn changing_lens_at_month_reuses_visible_day_hour_span_and_adopts_inflight(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let (rel_may_span, gate_may_span) = oneshot::channel();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open Month(2018, 4): year span + day_hour span succeed, songs fails (uncached):
        reply(
            "history.span:day:year",
            span_json(18, 4, 1, serde_json::json!([])),
        ),
        reply(
            "history.span:day_hour:month",
            span_json(18, 4, 1, serde_json::json!([])),
        ),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        err_reply("history.songs", ErrorCode::Internal, "songs down"),
        // Switch lens MostPlayed -> New at April -> 0 new history.span calls:
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Open Month(2018, 5): year span cached, day_hour span gated in flight:
        GatedReply {
            method: "history.span:day_hour:month",
            outcome: Ok(span_json(27, 6, 1, serde_json::json!([]))),
            gate: Some(gate_may_span),
        },
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        // Switch lens New -> CameBack while May's day_hour span is in flight -> adopts it:
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial settled", |cx| is_idle(&page, cx));

    let april = HistoryWhen::Month(2018, Month::new(4).unwrap());
    page.update(cx, |p, cx| p.choose_when(april, cx));
    wait_for(cx, "april settled with failed songs", |cx| {
        is_idle(&page, cx)
    });
    assert!(page.read_with(cx, |p, _| {
        p.find_cached(&HistoryWhat::All, april, HistoryLens::MostPlayed)
            .is_none()
    }));

    let before_lens = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.set_lens(HistoryLens::New, cx));
    wait_for(cx, "april New lens settled", |cx| is_idle(&page, cx));
    assert_eq!(
        asked.lock().unwrap()[before_lens..]
            .iter()
            .filter(|(m, _)| m == "history.span")
            .count(),
        0,
        "switching to filtered lens New at Month must reuse visible day_hour span"
    );
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .and_then(|v| v.span_ready())
            .map(|s| s.plays)),
        Some(18)
    );

    let may = HistoryWhen::Month(2018, Month::new(5).unwrap());
    let before_may = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_when(may, cx));
    wait_for(cx, "may day_hour span in flight", |cx| {
        page.read_with(cx, |p, _| p.reading_span_for(&HistoryWhat::All, may))
    });

    page.update(cx, |p, cx| p.set_lens(HistoryLens::CameBack, cx));
    let _ = rel_may_span.send(());
    wait_for(cx, "may CameBack settled", |cx| is_idle(&page, cx));
    assert_eq!(
        asked.lock().unwrap()[before_may..]
            .iter()
            .filter(|(m, _)| m == "history.span")
            .count(),
        1,
        "switching lens New -> CameBack while day_hour span is in flight must adopt it"
    );
    assert_eq!(
        page.read_with(cx, |p, _| p
            .view
            .as_ref()
            .and_then(|v| v.span_ready())
            .map(|s| s.plays)),
        Some(27)
    );
}

#[gpui::test]
fn incomplete_neighbors_snapshot_is_not_cached(cx: &mut gpui::TestAppContext) {
    use ritornel_contract::NeighborSongs;

    cx.executor().allow_parking();
    let song_main = song_what("Harbor", 0x37);
    let neighbor_next = serde_json::to_value(NeighborSongs {
        songs: vec![NeighborSong {
            subject: HistorySubject::Song {
                recording_id: None,
                artist_key: Some("alder".into()),
                title_key: Some("beacon".into()),
            },
            title: "Beacon".into(),
            artist_name: "Alder".into(),
            artist_subject: None,
            image_id: None,
            dominant_color: None,
            transitions: 5,
            days: 3,
            first_transition_date: Some("2018-03-01".into()),
            last_transition_date: Some("2018-03-10".into()),
            lifetime_plays: Some(9),
            lifetime_first_played_date: Some("2017-01-01".into()),
            lifetime_last_played_date: Some("2018-03-10".into()),
        }],
        total: 1,
        library_revision: 1,
    })
    .unwrap();
    let empty_songs = serde_json::json!({ "songs": [], "total": 0, "libraryRevision": 1 });
    let (rel_prev_fail, gate_prev_fail) = oneshot::channel();

    let replies = vec![
        // Initial AllTime:
        reply("history.span:all-month", two_year_gap_span_json(1)),
        reply("history.artists", rich_artists_json(1, 1, 1)),
        reply("history.albums", rich_albums_json(1, 1, 1)),
        reply("history.songs", empty_songs.clone()),
        // First Song visit: Next succeeds, Previous is gated then fails:
        reply(
            "history.span:sub-month",
            month_span_json(12, 4, "2018-03", 1),
        ),
        reply("history.neighbors:next", neighbor_next.clone()),
        GatedReply {
            method: "history.neighbors:previous",
            outcome: Err(RpcError::new(ErrorCode::Internal, "previous down")),
            gate: Some(gate_prev_fail),
        },
        // Re-entering after leaving must re-read both directions and cache on success:
        reply("history.neighbors:next", neighbor_next),
        reply("history.neighbors:previous", empty_songs),
    ];

    let (net, asked) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "all time settled", |cx| is_idle(&page, cx));

    // Enter song: Next lands while Previous is still in flight -> must NOT cache yet.
    page.update(cx, |p, cx| p.choose_what(song_main.clone(), false, cx));
    wait_for(cx, "Next landed while Previous still running", |cx| {
        page.read_with(cx, |p, _| {
            p.neighbors_for_current()
                .is_some_and(|n| n.next.ready().is_some())
                && p.neighbors_tasks
                    .slot(NeighborDirection::Previous)
                    .is_some()
        })
    });
    assert!(
        page.read_with(cx, |p, _| p.neighbors_cache.is_empty()),
        "partial neighbors snapshot with Previous still running must not be cached"
    );

    // Release Previous failure -> still incomplete, must NOT be cached.
    let _ = rel_prev_fail.send(());
    wait_for(cx, "Previous failed and settled", |cx| is_idle(&page, cx));
    assert!(
        page.read_with(cx, |p, _| p.neighbors_cache.is_empty()),
        "neighbors snapshot with failed Previous must not be cached"
    );

    // Leave to All music and return -> must re-read both directions.
    page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
    wait_for(cx, "back to All music", |cx| is_idle(&page, cx));

    let before_reenter = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_what(song_main.clone(), false, cx));
    wait_for(cx, "second song visit succeeded", |cx| is_idle(&page, cx));
    assert_eq!(
        asked.lock().unwrap()[before_reenter..]
            .iter()
            .filter(|(m, _)| m == "history.neighbors")
            .count(),
        2,
        "returning after an incomplete neighbors snapshot must re-read both directions"
    );
    assert_eq!(
        page.read_with(cx, |p, _| p.neighbors_cache.len()),
        1,
        "complete neighbors snapshot must now be cached"
    );

    // Leave and return once more -> now served from cache with 0 neighbor RPCs.
    page.update(cx, |p, cx| p.choose_what(HistoryWhat::All, false, cx));
    wait_for(cx, "back to All music again", |cx| is_idle(&page, cx));
    let before_cached = asked.lock().unwrap().len();
    page.update(cx, |p, cx| p.choose_what(song_main, false, cx));
    wait_for(cx, "cached song visit settled", |cx| is_idle(&page, cx));
    assert_eq!(
        asked.lock().unwrap()[before_cached..]
            .iter()
            .filter(|(m, _)| m == "history.neighbors")
            .count(),
        0,
        "complete cached neighbors snapshot must be reused without new RPCs"
    );
}

#[gpui::test]
fn failed_landing_keeps_where_it_was_to_land(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let empty = |k: &str| serde_json::json!({ k: [], "total": 0, "libraryRevision": 1 });
    let replies = vec![
        reply("history.span:all-month", tall_span_json(1)),
        reply("history.artists", empty("artists")),
        reply("history.albums", empty("albums")),
        reply("history.songs", empty("songs")),
        reply(
            "history.span:day:year",
            span_json(5, 1, 1, serde_json::json!([])),
        ),
        err_reply("history.sessions:around", ErrorCode::Internal, "down"),
    ];
    let (net, _) = gated_hub(replies, None);
    let link = cx.update(crate::link::unlinked);
    let page = gpui::AppContext::new(cx, |cx| shown_page(&link, cx));
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    wait_for(cx, "initial", |cx| is_idle(&page, cx));
    let visit_with_anchor = HistoryVisit {
        what: HistoryWhat::All,
        when: ymd(2016, 3, 4),
        lens: HistoryLens::MostPlayed,
        expanded: ExpandedLists::default(),
        top: 0.,
        feed_anchor: Some(FeedAnchor {
            key: FeedAnchorKey::Play(play_id_of(230)),
            session_key: Some(play_id_of(1)),
            play_ms: None,
            offset: 12.,
        }),
    };
    page.update(cx, |p, cx| p.restore(&visit_with_anchor, cx));
    wait_for(cx, "failed initial settled", |cx| is_idle(&page, cx));
    let place = page.read_with(cx, |p, cx| p.visit(cx).feed_anchor);
    assert_eq!(place, visit_with_anchor.feed_anchor);
}
