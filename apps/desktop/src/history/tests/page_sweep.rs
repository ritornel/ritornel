//! Drives a whole [`HistoryPage`] against a simulated hub: seeded random library
//! changes, answers in any order, moves between levels and music, list lenses
//! and expansions, scrolls, day clicks, gap opens and paging, checked against
//! what the hub holds.
//!
//! The hub computes an answer when the request arrives and holds it until the
//! sweep lets it go, so a seed replays the same way at any speed.

use std::fmt::Write as _;

use ritornel_contract::{HistoryNeighborsParams, HistorySessionParams};

use super::super::feed::MiddleSide;
use super::*;

/// Longest silence inside one session.
const SESSION_GAP_MIN: i64 = 30;
/// How much one answer holds.
#[derive(Clone, Copy)]
struct Limits {
    /// Sessions per `history.sessions` answer.
    sessions: usize,
    /// Leading plays sent for a session when no music is chosen.
    cap: usize,
    /// Plays per `history.session` answer.
    gap: usize,
    /// How far from a play the hub looks for where its session starts or ends.
    walk: usize,
}

/// What a real hub sends the page.
const REAL: Limits = Limits {
    sessions: feed::FEED_PAGE_SESSIONS as usize,
    cap: ritornel_contract::MAX_SESSION_PLAYS as usize,
    gap: ritornel_contract::MAX_PLAYS as usize,
    walk: ritornel_contract::MAX_SESSION_WALK as usize,
};
/// Small enough that a refresh of a short history walks, and gaps are common.
const SMALL: Limits = Limits {
    sessions: 3,
    cap: 4,
    gap: 24,
    walk: ritornel_contract::MAX_SESSION_WALK as usize,
};
const VIEWPORT: f32 = 400.;
const SEEDS: u64 = 60;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x517c_c1b7_2722_0a95)
    }

    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % n.max(1)
    }

    fn pick<T: Clone>(&mut self, items: &[T]) -> Option<T> {
        let at = self.below(items.len());
        items.get(at).cloned()
    }
}

#[derive(Clone)]
struct SimPlay {
    id: u16,
    /// Minutes since 2016-03-01 00:00 UTC.
    at: i64,
    matched: bool,
    retitled: u16,
}

impl SimPlay {
    fn play_id(&self) -> PlayId {
        play_id_of(self.id)
    }

    fn date(&self) -> String {
        match self.at / 1440 + 1 {
            day @ 1..=31 => format!("2016-03-{day:02}"),
            day => format!("2016-04-{:02}", day - 31),
        }
    }

    fn ms(&self) -> i64 {
        day_ms("2016-03-01", 0, 0) + self.at * 60_000
    }

    fn title(&self) -> String {
        format!("Track {} take {}", self.id, self.retitled)
    }

    fn cursor(&self) -> Value {
        cursor_of(self.id, self.ms())
    }

    fn order(&self) -> (i64, u16) {
        (self.at, self.id)
    }
}

type Session = Vec<SimPlay>;

/// The hub's listening history, sorted by time and then ID.
#[derive(Clone)]
struct Library {
    plays: Vec<SimPlay>,
    next_id: u16,
    revision: u64,
    limits: Limits,
}

impl Library {
    fn new(rng: &mut Rng) -> Self {
        let mut lib = Self {
            plays: Vec::new(),
            next_id: 1,
            revision: 1,
            limits: SMALL,
        };
        // From one month into the next.
        let mut at = 27 * 1440 + 600;
        let long = rng.below(12);
        for n in 0..12 {
            let spacing = if rng.below(3) == 0 { 20 } else { 3 };
            // One takes several answers to read whole.
            let more = if n == long { SMALL.gap * 2 } else { 0 };
            for _ in 0..rng.below(16) + 1 + more {
                lib.add(at, rng);
                at += spacing;
            }
            // Some neighbours sit close enough for one late play to join them.
            at += if rng.below(3) == 0 { 40 } else { 600 };
        }
        lib
    }

    /// Adds a play, unless there is one at that minute already.
    fn add(&mut self, at: i64, rng: &mut Rng) {
        if !self.plays.iter().any(|p| p.at == at) {
            self.add_beside(at, rng);
        }
    }

    fn add_beside(&mut self, at: i64, rng: &mut Rng) {
        let play = SimPlay {
            id: self.next_id,
            at,
            matched: rng.below(3) == 0,
            retitled: 0,
        };
        self.next_id += 1;
        let idx = self.plays.partition_point(|p| p.at <= at);
        self.plays.insert(idx, play);
    }

    fn sessions(&self) -> Vec<Session> {
        self.plays
            .chunk_by(|a, b| b.at - a.at <= SESSION_GAP_MIN)
            .map(<[SimPlay]>::to_vec)
            .collect()
    }

    /// One committed library change.
    fn change(&mut self, rng: &mut Rng) -> (LibraryChange, String) {
        self.revision += 1;
        let sessions = self.sessions();
        let n = sessions.len();
        let session = &sessions[rng.below(n)];
        let (first, last) = (session[0].at, session[session.len() - 1].at);
        let within = session[rng.below(session.len())].at;
        let kind = rng.below(15);
        match kind {
            // A song ends in the newest session.
            0..=2 => {
                let end = sessions[n - 1].last().unwrap().at;
                self.add(end + 3, rng);
            }
            3 => self.add(last + 3, rng),
            4 => self.add(first - 3, rng),
            // Late plays join two sessions.
            5 if n > 1 => {
                let i = rng.below(n - 1);
                let (mut at, to) = (sessions[i].last().unwrap().at, sessions[i + 1][0].at);
                while to - at > SESSION_GAP_MIN {
                    at += SESSION_GAP_MIN - 5;
                    self.add(at.min(to - 1), rng);
                }
            }
            // A session splits, or loses its middle.
            6 | 7 if session.len() > 2 => {
                let mid = session[session.len() / 2].at;
                self.plays.retain(|p| (p.at - mid).abs() > 15);
            }
            8 if self.plays.len() > 8 => {
                let gone = rng.below(self.plays.len());
                self.plays.remove(gone);
            }
            9 if n > 4 => self.plays.retain(|p| p.at < first || p.at > last),
            // One play more inside a session, or in the same minute as another.
            11 | 12 => self.add(within + 1, rng),
            13 => self.add_beside(within, rng),
            10 => {
                let end = sessions[n - 1].last().unwrap().at;
                self.add(end + 200, rng);
            }
            _ => {
                let i = rng.below(self.plays.len());
                self.plays[i].retitled += 1;
                return (
                    LibraryChange::Metadata,
                    format!("retitle {}", self.plays[i].id),
                );
            }
        }
        (LibraryChange::Stats, format!("change {kind}"))
    }

    /// Sessions `history.sessions` returns for this music.
    fn listed(&self, scoped: bool) -> Vec<Session> {
        let mut all = self.sessions();
        all.retain(|s| !scoped || s.iter().any(|p| p.matched));
        all
    }

    fn sessions_answer(&self, params: &HistorySessionsParams) -> Result<Value, ErrorCode> {
        let scope = params.scope.as_ref();
        let scoped = scope.is_some_and(|s| s.subject.is_some());
        let all = self.listed(scoped);
        let n = all.len();
        let page = self.limits.sessions;
        let at = |c: &ritornel_contract::PlayCursor| (c.played_at_ms.unwrap(), c.play_id);
        let key = |p: &SimPlay| (p.ms(), p.play_id());
        let (start, end) = if let Some(c) = &params.before {
            let end = all.partition_point(|s| key(s.last().unwrap()) < at(c));
            (end.saturating_sub(page), end)
        } else if let Some(c) = &params.after {
            let start = all.partition_point(|s| key(&s[0]) <= at(c));
            (start, (start + page).min(n))
        } else if let Some(around) = params.around_play_id {
            let at = all
                .iter()
                .position(|s| s.iter().any(|p| p.play_id() == around))
                .ok_or(ErrorCode::NotFound)?;
            let start = at.saturating_sub(page / 2);
            (start, (start + page).min(n))
        } else if let Some(date) = scope.and_then(|s| s.from_date.clone()) {
            let on = |s: &Session| s.iter().any(|p| (!scoped || p.matched) && p.date() == date);
            match all.iter().position(on) {
                Some(start) => {
                    let days = all[start..].iter().take_while(|s| on(s)).count();
                    (start, start + days.min(page))
                }
                None => {
                    // An empty day answers with cursors just past its neighbours.
                    let at = all.partition_point(|s| s[0].date() < date);
                    let beside = |p: &SimPlay, by: i64| cursor_of(p.id, p.ms() + by);
                    let older = at.checked_sub(1).map(|i| beside(all[i].last().unwrap(), 1));
                    let newer = all.get(at).map(|s| beside(&s[0], -1));
                    return Ok(sessions_page_json(Vec::new(), older, newer, self.revision));
                }
            }
        } else {
            (n.saturating_sub(page), n)
        };
        let shown = &all[start..end];
        let older = shown.first().filter(|_| start > 0).map(|s| s[0].cursor());
        let newer = shown
            .last()
            .filter(|_| end < n)
            .map(|s| s.last().unwrap().cursor());
        let json = |s| self.session_json(s, scoped, params.around_play_id);
        let sessions = shown.iter().map(json).collect();
        Ok(sessions_page_json(sessions, older, newer, self.revision))
    }

    fn session_json(&self, session: &Session, scoped: bool, around: Option<PlayId>) -> Value {
        let len = session.len();
        // Looked for from the play asked for, or else from the last.
        let around = session.iter().position(|p| Some(p.play_id()) == around);
        let from = around.unwrap_or(len - 1);
        let first = match from.checked_sub(self.limits.walk) {
            None | Some(0) => 0,
            Some(reached) => around.unwrap_or(reached),
        };
        let shown: Vec<usize> = if scoped {
            (0..len)
                .filter(|&i| {
                    let near = i.saturating_sub(1)..(i + 2).min(len);
                    session[near].iter().any(|p| p.matched)
                })
                .collect()
        } else {
            (first..len.min(first + self.limits.cap)).collect()
        };
        let mut previous = None;
        let plays: Vec<Value> = shown
            .iter()
            .map(|&i| {
                let mut play = Self::play_json(session, i, scoped);
                if let Some(prev) = previous.replace(i)
                    && i > prev + 1
                {
                    play["omittedBefore"] = Value::from(i - prev - 1);
                }
                play
            })
            .collect();
        let mut out = test_session_json(plays, Some(0), Some(0));
        out["sessionStartPlayId"] = Value::from(session[0].play_id().to_string());
        out["startedAtMs"] = Value::from(session[0].ms());
        out["endedAtMs"] = Value::from(session[len - 1].ms());
        out["startedDate"] = Value::from(session[0].date());
        out["playCount"] = Value::from(len);
        out["omittedBefore"] = Value::from(shown[0]);
        out["omittedAfter"] = Value::from(len - 1 - shown[shown.len() - 1]);
        if scoped {
            out["matchedCount"] = Value::from(session.iter().filter(|p| p.matched).count());
        }
        if first > 0 {
            for known in [
                "sessionStartPlayId",
                "startedAtMs",
                "startedDate",
                "playCount",
                "omittedBefore",
            ] {
                out.as_object_mut().unwrap().remove(known);
            }
        }
        out
    }

    fn play_json(session: &Session, i: usize, scoped: bool) -> Value {
        let p = &session[i];
        let minute = (p.at % 1440) as u32;
        let mut v = test_play_json(
            p.id,
            &p.date(),
            minute / 60,
            minute % 60,
            i == 0,
            session[0].id,
        );
        v["track"]["title"] = Value::from(p.title());
        v["position"] = Value::from(i);
        if scoped {
            v["matched"] = Value::from(p.matched);
        }
        v
    }

    fn session_answer(&self, params: &HistorySessionParams) -> Result<Value, ErrorCode> {
        // Opening a session starts from its first play and reads on.
        let after = params.before_play_id.is_none();
        let anchor = params.after_play_id.or(params.before_play_id);
        let anchor = anchor.or(params.play_id).unwrap();
        let find = |s: &Session, id: PlayId| s.iter().position(|p| p.play_id() == id);
        let sessions = self.sessions();
        let (session, at) = sessions
            .iter()
            .find_map(|s| Some((s, find(s, anchor)?)))
            .ok_or(ErrorCode::NotFound)?;
        let until = match params.until_play_id {
            Some(id) if !self.plays.iter().any(|p| p.play_id() == id) => {
                return Err(ErrorCode::NotFound);
            }
            Some(id) => find(session, id),
            None => None,
        };
        let len = session.len();
        let limit = self.limits.gap.min(params.limit.unwrap() as usize);
        let (start, end, left) = if params.play_id.is_some() {
            (0, limit.min(len), len - limit.min(len))
        } else if after {
            let stop = until.unwrap_or(len);
            let end = (at + 1 + limit).min(stop);
            (at + 1, end, stop - end)
        } else {
            let stop = until.map_or(0, |u| u + 1);
            let start = at.saturating_sub(limit).max(stop);
            (start, at, start - stop)
        };
        let scoped = params.subject.is_some();
        let plays: Vec<Value> = (start..end)
            .map(|i| Self::play_json(session, i, scoped))
            .collect();
        let mut out = serde_json::json!({
            "sessionStartPlayId": session[0].play_id().to_string(),
            "startedAtMs": session[0].ms(),
            "startedDate": session[0].date(),
            "omittedBefore": if after { start } else { left },
            "plays": plays,
            "libraryRevision": self.revision,
        });
        if at > self.limits.walk {
            for known in [
                "sessionStartPlayId",
                "startedAtMs",
                "startedDate",
                "omittedBefore",
            ] {
                out.as_object_mut().unwrap().remove(known);
            }
        }
        // Reading backwards, the hub says nothing of what follows.
        if after {
            out["omittedAfter"] = Value::from(left);
        }
        if left > 0 {
            let (key, edge) = if after {
                ("newerPlayId", end - 1)
            } else {
                ("olderPlayId", start)
            };
            out[key] = Value::from(session[edge].play_id().to_string());
        }
        Ok(out)
    }

    /// The plays a scope covers.
    fn scoped(&self, scope: &HistoryScope) -> Vec<&SimPlay> {
        let from = scope.from_date.clone().unwrap_or_default();
        let to = scope.to_date.clone().unwrap_or("9999".to_owned());
        let within = |p: &&SimPlay| (from.clone()..=to.clone()).contains(&p.date());
        let plays = self.plays.iter().filter(within);
        plays
            .filter(|p| scope.subject.is_none() || p.matched)
            .collect()
    }

    fn span_answer(&self, by: SpanGranularity, scope: &HistoryScope) -> Value {
        let plays = self.scoped(scope);
        let mut buckets: Vec<(String, u64)> = Vec::new();
        for p in &plays {
            let period = match by {
                SpanGranularity::Month => p.date()[..7].to_owned(),
                SpanGranularity::DayHour => format!("{}T{:02}", p.date(), p.at % 1440 / 60),
                _ => p.date(),
            };
            match buckets.last_mut().filter(|(last, _)| *last == period) {
                Some((_, plays)) => *plays += 1,
                None => buckets.push((period, 1)),
            }
        }
        let total = plays.len() as u64;
        let days = buckets.len() as u64;
        let buckets = buckets
            .into_iter()
            .map(|(period, plays)| {
                serde_json::json!({
                    "period": period, "plays": plays, "days": 1,
                    "layers": [{ "series": 0, "plays": plays }],
                })
            })
            .collect();
        let mut span = span_json(total, days, self.revision, buckets);
        // An all-music river with no layers would read as an empty history.
        span["series"] =
            serde_json::json!([{ "name": "2016", "cohortYear": 2016, "plays": total }]);
        span
    }

    /// A ranked list with one row for each `name` among `plays`.
    fn list_answer(
        &self,
        key: &str,
        limit: Option<u32>,
        names: impl Iterator<Item = String>,
    ) -> Value {
        let mut rows: Vec<(String, u64)> = Vec::new();
        for name in names {
            match rows.iter_mut().find(|(n, _)| *n == name) {
                Some((_, plays)) => *plays += 1,
                None => rows.push((name, 1)),
            }
        }
        let total = rows.len();
        rows.truncate(limit.unwrap() as usize);
        let rows: Vec<Value> = rows
            .into_iter()
            .map(|(name, plays)| {
                let subject = HistorySubject::Song {
                    recording_id: None,
                    artist_key: Some("alder".into()),
                    title_key: Some(name.clone()),
                };
                serde_json::json!({
                    "subject": subject, "artistKey": "alder", "key": name, "name": name,
                    "title": name, "artistName": "Alder", "albums": [], "plays": plays,
                    "transitions": plays, "days": 1,
                })
            })
            .collect();
        serde_json::json!({ key: rows, "total": total, "libraryRevision": self.revision })
    }

    fn answer(&self, method: &str, params: &Value) -> Result<Value, ErrorCode> {
        let params = params.clone();
        let heard = |key: &str, name: &dyn Fn(&SimPlay) -> String| {
            let params: HeardListParams = serde_json::from_value(params.clone()).unwrap();
            let plays = self.scoped(&params.scope.unwrap_or_default());
            self.list_answer(key, params.limit, plays.into_iter().map(name))
        };
        Ok(match method {
            "history.sessions" => {
                return self.sessions_answer(&serde_json::from_value(params).unwrap());
            }
            "history.session" => {
                return self.session_answer(&serde_json::from_value(params).unwrap());
            }
            "history.span" => {
                let params: HistorySpanParams = serde_json::from_value(params).unwrap();
                self.span_answer(params.by, &params.scope.unwrap_or_default())
            }
            "history.artists" => heard("artists", &|p| format!("Artist {}", p.id % 9)),
            "history.albums" => heard("albums", &SimPlay::date),
            "history.songs" => heard("songs", &SimPlay::title),
            "history.neighbors" => {
                let params: HistoryNeighborsParams = serde_json::from_value(params).unwrap();
                let next = params.direction == NeighborDirection::Next;
                let pairs = self.plays.windows(2).filter_map(|pair| {
                    let (song, other) = if next { (0, 1) } else { (1, 0) };
                    pair[song].matched.then(|| pair[other].title())
                });
                self.list_answer("songs", params.limit, pairs)
            }
            "history.search" => serde_json::json!({
                "artists": [], "albums": [], "songs": [],
                "totals": { "artists": 0, "albums": 0, "songs": 0 },
                "libraryRevision": self.revision,
            }),
            _ => return Err(ErrorCode::Internal),
        })
    }
}

/// A request whose answer the hub is holding.
struct Held {
    arrival: usize,
    method: String,
    params: Value,
    id: ritornel_contract::RequestId,
    outcome: Result<Value, ErrorCode>,
}

impl Held {
    fn has_cursor(&self) -> bool {
        ["before", "after"]
            .iter()
            .any(|k| self.params.get(k).is_some())
    }

    fn frame(self) -> String {
        let no_play = |code| RpcError::new(code, "no such play");
        Frame::Response(Response {
            id: Some(self.id),
            outcome: self.outcome.map_err(no_play),
        })
        .encode()
    }
}

struct SimHub {
    library: Library,
    arrivals: usize,
    held: Vec<Held>,
    /// Cursors its answers have given out: the parameter each is for, the music it
    /// was asked with, and the cursor. A new connection to the hub changes none.
    issued: Vec<(&'static str, Value, Value)>,
    /// A cursor the page sent that no answer gave it.
    refused: Option<Value>,
}

impl SimHub {
    /// Answers a request from the library as it is now, whenever that is sent.
    fn arrive(&mut self, req: ritornel_contract::Request) -> &mut Held {
        let params = req.params.unwrap_or(Value::Null);
        let subject = &params["scope"]["subject"];
        let sent = ["before", "after"].iter().find_map(|end| {
            let cursor = params.get(end)?;
            Some((*end, subject.clone(), cursor.clone()))
        });
        let refused = sent.filter(|sent| !self.issued.contains(sent));
        let outcome = match refused {
            Some((_, _, cursor)) => {
                self.refused = Some(cursor);
                Err(ErrorCode::Invalid)
            }
            None => self.library.answer(&req.method, &params),
        };
        self.arrivals += 1;
        self.held.push(Held {
            arrival: self.arrivals - 1,
            method: req.method,
            params,
            id: req.id,
            outcome,
        });
        self.held.last_mut().unwrap()
    }

    fn held(&mut self, arrival: usize) -> &mut Held {
        let held = self.held.iter_mut().find(|h| h.arrival == arrival);
        held.unwrap()
    }

    /// Lets an answer go. The page can ask for one thing twice in a step and
    /// wait only for the second, and nothing tells which came first, so any
    /// other request with this very answer has it too.
    fn release(&mut self, arrival: usize, fail: bool) -> Vec<String> {
        let at = self.held.iter().position(|h| h.arrival == arrival);
        let asked = self.held.remove(at.unwrap());
        if let Ok(answer) = &asked.outcome
            && !fail
        {
            let subject = &asked.params["scope"]["subject"];
            for (end, given) in [("before", "older"), ("after", "newer")] {
                if let Some(cursor) = answer.get(given) {
                    self.issued.push((end, subject.clone(), cursor.clone()));
                }
            }
        }
        let same = |h: &mut Held| {
            (&h.method, &h.params, &h.outcome) == (&asked.method, &asked.params, &asked.outcome)
        };
        let twins: Vec<Held> = self.held.extract_if(.., same).collect();
        let mut frames = Vec::new();
        for mut held in twins.into_iter().chain([asked]) {
            if fail {
                held.outcome = Err(ErrorCode::Internal);
            }
            frames.push(held.frame());
        }
        frames
    }
}

type Hub = Arc<Mutex<SimHub>>;

/// A connection to the hub.
struct Wire {
    /// Every call the page has out holds this.
    client: Arc<ritornel_client::Client>,
    answers: tokio::sync::mpsc::Sender<String>,
}

impl Wire {
    fn to(hub: &Hub) -> (Net, Self) {
        let (send, mut calls) = tokio::sync::mpsc::channel::<String>(256);
        let (answers, receive) = tokio::sync::mpsc::channel::<String>(256);
        let _guard = crate::net::rt().enter();
        // No answer is late: it comes when the sweep lets it go.
        let client = ritornel_client::Client::over_memory(send, receive).with_call_timeout(None);
        let client = Arc::new(client);
        let (hub, now) = (Arc::clone(hub), answers.clone());
        let sweep = std::thread::current();
        crate::net::rt().spawn(async move {
            while let Some(text) = calls.recv().await {
                let Ok(Frame::Request(req)) = Frame::decode(&text) else {
                    continue;
                };
                let search = req.method == "history.search";
                let frames = {
                    let mut hub = hub.lock().unwrap();
                    let arrival = hub.arrive(req).arrival;
                    search.then(|| hub.release(arrival, false))
                };
                sweep.unpark();
                for frame in frames.into_iter().flatten() {
                    let _ = now.send(frame).await;
                }
            }
        });
        let net = Net::test_session(Arc::clone(&client), ServerRole::Hub);
        (net, Self { client, answers })
    }

    /// Calls the page has out, those it no longer waits for included.
    fn calls(&self) -> usize {
        // The page's connection and this one hold the client besides.
        Arc::strong_count(&self.client) - 2
    }
}

/// One of the page's reads that is still out.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Read {
    Initial(u64),
    Refresh(u64),
    Older(u64),
    Newer(u64),
    Gap(PlayId, GapTarget),
    /// A river, list or rail: its epoch, and the rows a list read asks for.
    Part(&'static str, u64, u32),
}

/// A read that is out, and how to know the request it sent.
struct Live {
    read: Read,
    method: &'static str,
    field: &'static str,
    value: Value,
}

impl Live {
    fn sent(&self, held: &Held) -> bool {
        let sent = &held.params[self.field];
        // Nothing tells what a gap was asked from once its session is let go of.
        let gone = self.value.is_null() && !self.field.is_empty();
        let latest = reply_matches("history.sessions:latest", &held.method, &held.params);
        let rows = match self.read {
            Read::Gap(..) => feed::SESSION_EXPAND_LIMIT,
            Read::Part(_, _, rows) => rows,
            _ => 0,
        };
        latest == (self.read_name() == "latest")
            && (rows == 0 || held.params["limit"] == rows)
            && held.method.starts_with(self.method)
            && (self.field.is_empty() || *sent == self.value || sent["playId"] == self.value)
            && !gone
            && (self.read_name() != "all" || held.params["scope"].is_null())
            && (self.read_name() != "subject" || !held.params["scope"].is_null())
    }

    fn read_name(&self) -> &'static str {
        match self.read {
            Read::Part(name, _, _) => name,
            _ => "",
        }
    }
}

fn live_reads(page: &HistoryPage) -> Vec<Live> {
    let feed = &page.feed;
    let mut out = Vec::new();
    let mut live = |read, method, field, value: Value| {
        out.push(Live {
            read,
            method,
            field,
            value,
        });
    };
    let rivers = [
        (
            "all",
            page.all_river.reading.is_some(),
            page.all_river.epoch,
        ),
        (
            "subject",
            page.subject_river.reading.is_some(),
            page.subject_river.epoch,
        ),
        (
            "year",
            page.year_river.reading.is_some(),
            page.year_river.epoch,
        ),
        ("month", page.reading_span.is_some(), page.span_epoch),
    ];
    for (name, reading, epoch) in rivers {
        let by = match name {
            "year" => "day",
            "month" => "day_hour",
            _ => "month",
        };
        if reading {
            let read = Read::Part(name, epoch, 0);
            live(read, "history.span", "by", by.into());
        }
    }
    let rows = |kind: ReadKind| match kind {
        ReadKind::Refresh(limit) => limit,
        ReadKind::Expand => EXPANDED_LIMIT,
    };
    for kind in [ListKind::Artists, ListKind::Albums, ListKind::Songs] {
        if let Some((_, read)) = page.reading_lists.slot(kind) {
            let read = Read::Part(kind.method(), page.view_epoch, rows(*read));
            live(read, kind.method(), "", Value::Null);
        }
    }
    for dir in [NeighborDirection::Next, NeighborDirection::Previous] {
        if let Some((_, read)) = page.neighbors_tasks.slot(dir) {
            let name = if dir == NeighborDirection::Next {
                "next"
            } else {
                "before"
            };
            let read = Read::Part(name, page.neighbors_epoch, rows(*read));
            let sent = serde_json::json!(dir);
            live(read, "history.neighbors", "direction", sent);
        }
    }
    if page.latest_reads.is_reading() {
        let read = Read::Part("latest", page.latest_reads.epoch, 0);
        live(read, "history.sessions", "", Value::Null);
    }

    let edge = |c: Option<PlayId>| serde_json::json!(c);
    if feed.older_read.is_reading() {
        let at = edge(feed.older_cursor().map(|c| c.wire().play_id));
        let read = Read::Older(feed.older_read.epoch);
        live(read, "history.sessions", "before", at);
    }
    if feed.newer_read.is_reading() {
        let at = edge(feed.newer_cursor().map(|c| c.wire().play_id));
        let read = Read::Newer(feed.newer_read.epoch);
        live(read, "history.sessions", "after", at);
    }
    for ((key, target), _) in &feed.expand_tasks {
        let side = match target {
            GapTarget::Before
            | GapTarget::Middle {
                side: MiddleSide::BeforeRight,
                ..
            } => "beforePlayId",
            _ => "afterPlayId",
        };
        let anchor = feed.session(*key).and_then(|s| s.expand_anchor(*target));
        live(
            Read::Gap(*key, *target),
            "history.session",
            side,
            edge(anchor),
        );
    }
    // Last, since these take any session request the others have not claimed.
    if feed.initial.is_reading() {
        let read = Read::Initial(feed.initial.epoch);
        live(read, "history.session", "", Value::Null);
    }
    if feed.refresh_read.is_reading() {
        let read = Read::Refresh(feed.refresh_read.epoch);
        live(read, "history.session", "", Value::Null);
    }
    out
}

struct Sweep<'a> {
    rng: Rng,
    hub: Hub,
    wire: Wire,
    link: Entity<Link>,
    page: Entity<HistoryPage>,
    /// Where the keyboard goes when nothing on the page has it.
    home: FocusHandle,
    cx: &'a mut gpui::VisualTestContext,
    /// Reads still out, and when the hub got each one's request.
    out: Vec<(Read, usize)>,
    /// Requests the hub had when the page last settled.
    settled: usize,
    /// Changes the hub has committed and not yet announced.
    unannounced: Vec<(LibraryChange, u64)>,
    /// Whether an answer failed since the page was last held to the hub.
    failed: bool,
    /// What the page told the listener.
    notices: Arc<Mutex<Vec<&'static str>>>,
    /// What the reader was on after they last moved.
    reading: Option<FeedAnchor>,
    /// The stretches of play the reader has opened, by the plays at their ends. One
    /// answer opens as much of a gap as it holds.
    opened: Vec<(SimPlay, SimPlay)>,
    /// Gaps they asked for that are still being read, and what each hides.
    opening: Vec<(Read, Vec<SimPlay>)>,
    log: String,
}

impl Sweep<'_> {
    /// Runs one action, then waits for the hub to hold every read it began.
    fn act(&mut self, f: impl FnOnce(&mut HistoryPage, &mut Context<HistoryPage>)) {
        self.page.update(self.cx, f);
        self.settle();
    }

    fn settle(&mut self) {
        let (hub, wire) = (&self.hub, &self.wire);
        wait_for(self.cx, "the hub to hold every read", |_| {
            wire.calls() == hub.lock().unwrap().held.len()
        });
        let live = self.page.read_with(self.cx, |p, _| live_reads(p));
        let hub = hub.lock().unwrap();
        let known = std::mem::take(&mut self.out);
        // These are never begun again under one name. Any other read might have
        // been, so its latest request is the one it waits for.
        let once = |read: &Read| {
            use Read::{Initial, Newer, Older, Refresh};
            matches!(read, Initial(_) | Refresh(_) | Older(_) | Newer(_))
        };
        let mut claimed: Vec<usize> = Vec::new();
        for (read, arrival) in &known {
            if once(read) && live.iter().any(|l| l.read == *read) {
                claimed.push(*arrival);
            }
        }
        for read in &live {
            let had = known.iter().find(|(r, _)| *r == read.read && once(r));
            let arrival = had.map(|(_, arrival)| *arrival).unwrap_or_else(|| {
                let new = |h: &&Held| {
                    (!once(&read.read) || h.arrival >= self.settled)
                        && !claimed.contains(&h.arrival)
                        && read.sent(h)
                };
                // An edge read begun and dropped in this step has a cursor. A
                // refresh or landing begun in it has none.
                let held = || hub.held.iter().rev().filter(new);
                let first = held().find(|h| !h.has_cursor()).or_else(|| held().next());
                // A session trimmed since moves the edge its gap was asked from.
                let before = known.iter().find(|(r, _)| *r == read.read);
                let arrival = first.map(|h| h.arrival).or(before.map(|(_, a)| *a));
                assert!(arrival.is_some(), "nobody asked for {:?}", read.read);
                arrival.unwrap()
            });
            claimed.push(arrival);
            self.out.push((read.read, arrival));
        }
        self.settled = hub.arrivals;
        drop(hub);
        self.forget_unloaded();
    }

    fn scoped(&mut self) -> bool {
        self.page
            .read_with(self.cx, |p, _| p.what.subject().is_some())
    }

    fn when(&mut self) -> HistoryWhen {
        self.page.read_with(self.cx, |p, _| p.when)
    }

    fn feed<R>(&mut self, f: impl FnOnce(&DayFeed, f32) -> R) -> R {
        self.page
            .read_with(self.cx, |p, cx| f(&p.feed, p.scroll.read(cx).top()))
    }

    /// The reader moved on purpose: whatever they are on now is what must stay.
    fn moved(&mut self) {
        self.reading = self
            .feed(|feed, top| feed.settled.then(|| feed.capture_anchor(top)).flatten())
            .filter(|a| matches!(a.key, FeedAnchorKey::Play(_)));
    }

    /// The plays a gap on the page hides, by what the hub holds.
    fn hidden_in(&mut self, key: PlayId, target: GapTarget) -> Vec<SimPlay> {
        let shown: Vec<PlayId> = self.feed(|feed, _| {
            let plays = feed.session(key).map(|s| &s.session.plays);
            let ids = plays.into_iter().flatten().map(|p| p.play.play.play_id);
            ids.collect()
        });
        let sessions = self.hub.lock().unwrap().library.sessions();
        let at = |s: &Session, id: PlayId| s.iter().position(|p| p.play_id() == id);
        let (left, right) = match target {
            GapTarget::Before => (None, shown.first().copied()),
            GapTarget::After => (shown.last().copied(), None),
            GapTarget::Middle { left, right, .. } => (Some(left), Some(right)),
        };
        let beside = left.or(right).unwrap();
        let session = sessions.iter().find(|s| at(s, beside).is_some());
        let Some(session) = session else {
            return Vec::new();
        };
        let from = left.map_or(Some(0), |id| Some(at(session, id)? + 1));
        let to = right.map_or(Some(session.len()), |id| at(session, id));
        let plays = from.zip(to).and_then(|(from, to)| session.get(from..to));
        plays.unwrap_or_default().to_vec()
    }

    /// No gap near the reader hides what they opened. What takes more than one
    /// answer to read again comes as they scroll.
    fn opened_stays_open(&mut self) -> Result<(), String> {
        if self.opened.is_empty() {
            return Ok(());
        }
        let near = self.feed(|feed, top| {
            let rows = feed.items.iter().zip(&feed.offsets);
            let near = rows.filter(|(_, at)| (-VIEWPORT..2. * VIEWPORT).contains(&(**at - top)));
            let gap = |(item, _): (&FeedItem, _)| match *item {
                FeedItem::MoreRow {
                    session_key,
                    target,
                    ..
                } => Some((session_key, target)),
                _ => None,
            };
            near.filter_map(gap).collect::<Vec<_>>()
        });
        for (key, target) in near {
            let hidden = self.hidden_in(key, target);
            let limits = self.hub.lock().unwrap().library.limits;
            let held = self.feed(|feed, _| feed.session(key).unwrap().session.play_count);
            if held.is_none_or(|held| held as usize > limits.cap + limits.gap) {
                continue;
            }
            let opened = |p: &&SimPlay| {
                let within =
                    |(a, b): &(SimPlay, SimPlay)| a.order() <= p.order() && p.order() <= b.order();
                self.opened.iter().any(within)
            };
            if let Some(play) = hidden.iter().find(opened) {
                return Err(format!("{}, which the reader opened, is closed", play.id));
            }
        }
        Ok(())
    }

    /// Forgets what the reader opened in days the page has let go of.
    fn forget_unloaded(&mut self) {
        let settled = self.feed(|feed, _| feed.settled);
        if !settled {
            self.opening.clear();
        }
        if self.opened.is_empty() {
            return;
        }
        let loaded = self.feed(|feed, _| {
            let keys = feed.pages.iter().flat_map(|p| &p.sessions).map(|s| s.key);
            keys.filter(|_| feed.settled).collect::<Vec<_>>()
        });
        let hub = self.hub.lock().unwrap();
        let sessions = hub.library.sessions();
        let kept = |s: &&Session| s.iter().any(|p| loaded.contains(&p.play_id()));
        let kept: Vec<&Session> = sessions.iter().filter(kept).collect();
        self.opened.retain(|(a, b)| {
            let holds = |s: &&Session| {
                let (first, last) = (s[0].order(), s[s.len() - 1].order());
                first <= b.order() && a.order() <= last
            };
            kept.iter().any(holds)
        });
    }

    fn answer(&mut self) {
        if !self.out.is_empty() {
            let at = self.rng.below(self.out.len());
            self.answer_nth(at);
        }
    }

    /// The connection drops and comes back, to the same hub or, unless
    /// `restated`, to one that may not be. Neither says what changed meanwhile.
    fn reconnect(&mut self, restated: bool) {
        let _ = write!(self.log, " reconnect {restated};");
        self.link.update(self.cx, |_, cx| cx.emit(LinkEvent::Away));
        self.hub.lock().unwrap().held.clear();
        self.unannounced.clear();
        let (net, wire) = Wire::to(&self.hub);
        self.wire = wire;
        let net = Arc::new(net);
        let back = if restated {
            LinkEvent::Restated(net)
        } else {
            LinkEvent::Connected(net)
        };
        self.link.update(self.cx, |_, cx| cx.emit(back));
        self.settle();
        self.follow();
    }

    /// The hub breaks down over a read.
    fn fail_nth(&mut self, at: usize) {
        self.log.push_str(" fail:");
        self.deliver(at, true);
    }

    fn answer_nth(&mut self, at: usize) {
        self.deliver(at, false);
    }

    fn deliver(&mut self, at: usize, fail: bool) {
        let (read, arrival) = self.out[at];
        let _ = write!(self.log, " answer {read:?};");
        for frame in self.hub.lock().unwrap().release(arrival, fail) {
            self.wire.answers.try_send(frame).unwrap();
        }
        let (hub, page, settled) = (&self.hub, &self.page, self.settled);
        let what = format!("the page to take an answer:{}", self.log);
        wait_for(self.cx, &what, |cx| {
            let live = page.read_with(cx, |p, _| live_reads(p));
            let Some(live) = live.iter().find(|live| live.read == read) else {
                return true;
            };
            // Or to have begun the same one again.
            let hub = hub.lock().unwrap();
            let mut new = hub.held.iter().filter(|h| h.arrival >= settled);
            new.any(|h| live.sent(h))
        });
        self.settle();
        self.follow();
        if let Some(at) = self
            .opening
            .iter()
            .position(|(opening, _)| *opening == read)
        {
            let (_, hidden) = self.opening.swap_remove(at);
            let shown = self.shown();
            let mut brought = hidden.iter().filter(|p| shown.contains(&p.play_id()));
            if let Some(first) = brought.next() {
                let last = brought.next_back().unwrap_or(first);
                self.opened.push((first.clone(), last.clone()));
            }
        }
    }

    /// Takes what is on screen now as what the reader is on, if the page kept
    /// their play where it was, or as near as an end of the scroll allows and
    /// within a loading row's height of it. If not, the play is left for
    /// `reading_kept`.
    fn follow(&mut self) {
        let Some(reading) = self.reading.clone() else {
            return;
        };
        let max = self
            .page
            .read_with(self.cx, |p, cx| p.scroll.read(cx).max());
        let now = self.feed(|feed, top| {
            let wanted = feed.offset_of(&reading.key)? - reading.offset;
            let forced = (top - wanted.clamp(0., max)).abs() < 1.;
            let near = (top - wanted).abs() <= FeedItem::EdgeTopLoading.height(false);
            (forced && near).then(|| feed.capture_anchor(top))?
        });
        if now.is_some() {
            self.reading = now;
        }
    }

    fn change(&mut self) {
        let mut hub = self.hub.lock().unwrap();
        let (change, what) = hub.library.change(&mut self.rng);
        self.unannounced.push((change, hub.library.revision));
        let _ = write!(self.log, " {what};");
    }

    fn announce(&mut self) {
        let Some((_, revision)) = self.unannounced.last().cloned() else {
            return;
        };
        self.log.push_str(" announce;");
        let changed = self.unannounced.drain(..).map(|(c, _)| c).collect();
        self.link.update(self.cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Library(LibraryEvent {
                library_revision: revision,
                catalog_revision: 1,
                changed,
            })));
        });
        self.cx.run_until_parked();
        self.cx.background_executor.advance_clock(SETTLE);
        self.settle();
        self.follow();
    }

    fn scroll(&mut self) {
        let by = (self.rng.below(1600) as f32) - 800.;
        let _ = write!(self.log, " scroll {by};");
        let before = self.feed(|_, top| top);
        self.act(|p, cx| {
            p.scroll.update(cx, |s, cx| s.jump(by, VIEWPORT, cx));
        });
        if self.feed(|_, top| top) != before {
            self.moved();
        }
    }

    fn click_day(&mut self) {
        let days: Vec<CalendarDate> = {
            let hub = self.hub.lock().unwrap();
            let days = hub.library.plays.iter().map(SimPlay::date);
            days.filter_map(|d| CalendarDate::parse_ymd(&d)).collect()
        };
        let day = self.rng.pick(&days).unwrap();
        self.go(HistoryWhen::Day(day));
    }

    fn go(&mut self, when: HistoryWhen) {
        if self.when() == when {
            return;
        }
        let _ = write!(self.log, " go {when:?};");
        self.act(|p, cx| p.choose_when(when, cx));
        self.moved();
    }

    fn change_level(&mut self) {
        match self.rng.below(5) {
            0 => self.go(HistoryWhen::AllTime),
            1 => self.go(HistoryWhen::Year(2016)),
            2 => {
                let month = 3 + self.rng.below(2) as u32;
                self.go(HistoryWhen::month(2016, month).unwrap());
            }
            _ => self.click_day(),
        }
    }

    fn change_music(&mut self) {
        let what = match self.rng.below(4) {
            0 => HistoryWhat::All,
            1 => artist_what("Alder", Some(0x11)),
            2 => album_what("Tidewater", 0x22),
            _ => song_what("Harbor", 0x33),
        };
        let _ = write!(self.log, " music {:?};", what.kind());
        let before = self.page.read_with(self.cx, |p, _| p.what.clone());
        let same = before == what;
        self.act(|p, cx| p.choose_what(what, false, cx));
        if !same {
            self.moved();
        }
    }

    fn change_lists(&mut self) {
        let lens = if self.rng.below(2) == 0 {
            HistoryLens::MostPlayed
        } else {
            HistoryLens::MostDays
        };
        let kind = [ListKind::Artists, ListKind::Albums, ListKind::Songs][self.rng.below(3)];
        let what = self.page.read_with(self.cx, |p, _| p.what.kind());
        match self.rng.below(4) {
            0 => {
                self.log.push_str(" lens;");
                self.act(|p, cx| p.set_lens(lens, cx));
            }
            1 => {
                self.log.push_str(" neighbours;");
                self.act(|p, cx| p.toggle_expand_neighbor(NeighborDirection::Next, cx));
            }
            _ if what.heard_kinds().contains(&kind) => {
                let _ = write!(self.log, " expand {};", kind.method());
                self.act(|p, cx| p.toggle_expand(kind, cx));
            }
            _ => {}
        }
    }

    /// Another tab is shown for a while, and changes are heard meanwhile. The
    /// shell keeps where the page was, and puts it back there.
    fn look_away(&mut self) {
        self.log.push_str(" away:");
        let visit = self.page.read_with(self.cx, |p, cx| p.visit(cx));
        // What comes while nobody looks is not what they were reading.
        let reading = self.reading.clone();
        self.act(|p, cx| p.seen(false, cx));
        self.change();
        if self.rng.below(2) == 0 {
            self.announce();
            self.answer();
        }
        self.reading = reading;
        self.return_to(&visit);
    }

    fn leave_and_return(&mut self) {
        let visit = self.page.read_with(self.cx, |p, cx| p.visit(cx));
        self.act(|p, cx| p.seen(false, cx));
        self.return_to(&visit);
    }

    fn return_to(&mut self, visit: &HistoryVisit) {
        self.log.push_str(" back;");
        self.act(|p, cx| {
            p.restore(visit, cx);
            p.seen(true, cx);
        });
        self.follow();
    }

    fn open_gap(&mut self) {
        let gaps = self.feed(|feed, _| {
            let gap = |item: &FeedItem| match *item {
                FeedItem::MoreRow {
                    session_key,
                    target,
                    loading: false,
                    ..
                } => Some((session_key, target)),
                _ => None,
            };
            feed.items.iter().filter_map(gap).collect::<Vec<_>>()
        });
        let Some((key, target)) = self.rng.pick(&gaps) else {
            return;
        };
        let _ = write!(self.log, " open {target:?};");
        let hidden = self.hidden_in(key, target);
        self.act(|p, cx| p.open_gap(key, target, cx));
        let read = Read::Gap(key, target);
        self.opening.retain(|(opening, _)| *opening != read);
        self.opening.push((read, hidden));
        self.moved();
        // Usually read on into what the gap held.
        if self.rng.below(3) > 0 {
            while self.out.iter().any(|(r, _)| *r == Read::Gap(key, target)) {
                self.answer();
            }
            let inside = self.feed(|feed, top| {
                let session = feed.session(key)?;
                let mid = session.session.plays.len() / 2;
                let id = session.session.plays.get(mid)?.play.play.play_id;
                Some(feed.offset_of(&FeedAnchorKey::Play(id))? - top)
            });
            if let Some(by) = inside {
                self.act(|p, cx| p.scroll.update(cx, |s, cx| s.jump(by, VIEWPORT, cx)));
                self.moved();
            }
        }
    }

    fn page_edge(&mut self) {
        let dir = if self.rng.below(3) == 0 {
            FeedDir::Newer
        } else {
            FeedDir::Older
        };
        let _ = write!(self.log, " page {dir:?};");
        self.act(|p, cx| p.retry_feed_edge(dir, cx));
        self.moved();
    }

    fn step(&mut self) -> Result<(), String> {
        let _ = write!(self.log, "\n  ");
        self.told();
        let day = matches!(self.when(), HistoryWhen::Day(_));
        match self.rng.below(25) {
            0 | 1 => self.fail()?,
            0..=8 => self.answer(),
            9 | 10 => self.change(),
            11..=13 => {
                self.change();
                self.announce();
            }
            14 => self.change_level(),
            15 => self.change_music(),
            16 => self.look_away(),
            17 if self.rng.below(2) == 0 => {
                if self.rng.below(2) == 0 {
                    self.change();
                }
                let restated = self.rng.below(3) > 0;
                self.reconnect(restated);
            }
            _ if !day => match self.rng.below(4) {
                0 => self.change_level(),
                1 => self.hold_one_back()?,
                _ => self.change_lists(),
            },
            17..=19 => self.scroll(),
            20 => self.click_day(),
            21..=23 => self.open_gap(),
            _ => self.page_edge(),
        }
        self.nothing_doubled()?;
        // Often enough to catch a fault near its cause, rarely enough that
        // changes still land on reads in flight.
        if self.rng.below(6) == 0 {
            self.drain()?;
        }
        Ok(())
    }

    /// One read of the level is still out as a second change is announced. It comes,
    /// from before that one, and the reader goes on before it is read again.
    fn hold_one_back(&mut self) -> Result<(), String> {
        self.change();
        self.announce();
        let parts = self.out.iter().filter_map(|(read, _)| match read {
            Read::Part(name, ..) => Some(*name),
            _ => None,
        });
        let parts: Vec<&str> = parts.collect();
        let Some(held) = self.rng.pick(&parts) else {
            return Ok(());
        };
        let _ = write!(self.log, " hold {held}:");
        let other =
            |(read, _): &(Read, usize)| !matches!(read, Read::Part(name, ..) if *name == held);
        for _ in 0..2 {
            while let Some(at) = self.out.iter().position(other) {
                self.answer_nth(at);
            }
            self.change();
            self.announce();
        }
        while let Some(at) = self.out.iter().position(other) {
            self.answer_nth(at);
        }
        if !self.out.is_empty() {
            self.answer_nth(0);
        }
        if self.rng.below(2) == 0 {
            self.other_lens();
        } else {
            self.change_level();
        }
        self.drain()
    }

    fn other_lens(&mut self) {
        self.log.push_str(" other lens;");
        self.act(|p, cx| {
            let other = match p.lens {
                HistoryLens::MostPlayed => HistoryLens::MostDays,
                _ => HistoryLens::MostPlayed,
            };
            p.set_lens(other, cx);
        });
    }

    /// The hub breaks down over one read, or over a Day refresh and its retry: its
    /// first read, or one of those that bring the reader back to their play.
    fn fail(&mut self) -> Result<(), String> {
        self.failed = true;
        let how = self.rng.below(4);
        let day = self.feed(|feed, _| feed.settled && !feed.pages.is_empty());
        if how == 0 || !day {
            if !self.out.is_empty() {
                let at = self.rng.below(self.out.len());
                self.fail_nth(at);
            }
            return Ok(());
        }
        if !self.refreshing() {
            self.change();
            self.announce();
        }
        // With nothing else out, no other answer is a cue to try again. Sometimes
        // one span is left to be that cue.
        let other = |(read, _): &(Read, usize)| !matches!(read, Read::Refresh(_));
        let spans = self.out.iter().map(|(read, _)| *read);
        let spans: Vec<Read> = spans
            .filter(|read| matches!(read, Read::Part(..)))
            .collect();
        let cue = self.rng.pick(&spans).filter(|_| self.rng.below(2) == 0);
        while let Some(at) = self
            .out
            .iter()
            .position(|out| other(out) && Some(out.0) != cue)
        {
            self.answer_nth(at);
        }
        while how > 1 && self.refreshing() && !self.closing() {
            self.answer_refresh();
        }
        if how == 3
            && self.refreshing()
            && let Some(FeedAnchorKey::Play(play)) = self.reading.clone().map(|a| a.key)
        {
            // A session grown since is not the one being looked in: it is read
            // again, around the play.
            self.play_added_after(play);
            while self.refreshing() && !self.reading_around() {
                self.answer_refresh();
            }
        }
        if self.refreshing() {
            self.fail_refresh();
            // A look-up is not tried a second time at once, as a page is.
            if self.refreshing() {
                self.fail_refresh();
            }
            if !self.feed(|feed, _| feed.refresh_due) {
                return Err("a refresh that failed is taken for complete".into());
            }
            let cue = self.out.iter().position(|(read, _)| Some(*read) == cue);
            if let Some(at) = cue {
                self.answer_nth(at);
                if !self.refreshing() {
                    return Err("a good answer brought no other try".into());
                }
            }
        }
        while !self.out.is_empty() {
            self.answer();
        }
        self.nothing_forgotten()
    }

    /// Announces and answers everything, then holds the page to the hub.
    fn drain(&mut self) -> Result<(), String> {
        self.log.push_str(" drain:");
        self.announce();
        for _ in 0..200 {
            if self.out.is_empty() && matches!(self.when(), HistoryWhen::Day(_)) {
                self.nothing_forgotten()?;
            }
            if !self.out.is_empty() {
                self.answer();
            } else if std::mem::take(&mut self.failed) {
                // What failed is tried again when the tab is next shown.
                self.leave_and_return();
            } else {
                self.matches_hub()?;
                self.opened_stays_open()?;
                self.reading_kept()?;
                self.moved();
                return Ok(());
            }
            self.nothing_doubled()?;
        }
        Err("the page never stopped reading".into())
    }

    /// With nothing left to answer, the Day scroll shows every change announced and
    /// the reader is on their play, or the page still means to see to it. It can
    /// also have told them that the play could not be reached.
    fn nothing_forgotten(&mut self) -> Result<(), String> {
        let due = self.page.read_with(self.cx, |p, _| {
            p.reload_due || p.feed.refresh_due || p.feed.initial.has_problem()
        });
        if due || !self.feed(|feed, _| feed.settled) {
            return Ok(());
        }
        let displaced = self.feed(|feed, _| feed.displaced.is_some());
        if displaced && self.notices.lock().unwrap().is_empty() {
            return Err("the page gave up on the play being read".into());
        }
        if self.unannounced.is_empty() {
            self.day_matches_hub()
                .map_err(|fault| format!("given up: {fault}"))?;
        }
        Ok(())
    }

    fn nothing_doubled(&mut self) -> Result<(), String> {
        if let Some(cursor) = &self.hub.lock().unwrap().refused {
            return Err(format!("the hub never gave out {cursor}"));
        }
        let mut last = None;
        for id in self.shown() {
            let at = {
                let hub = self.hub.lock().unwrap();
                hub.library.plays.iter().position(|p| p.play_id() == id)
            };
            if at.is_some() && at <= last {
                return Err(format!("play {id:?} is doubled or out of order"));
            }
            last = at.or(last);
        }
        Ok(())
    }

    fn shown(&mut self) -> Vec<PlayId> {
        self.feed(|feed, _| {
            let plays = feed.pages.iter().flat_map(|p| &p.sessions);
            plays
                .flat_map(|s| &s.session.plays)
                .map(|p| p.play.play.play_id)
                .collect()
        })
    }

    /// Everything shown is what the hub would answer now.
    fn matches_hub(&mut self) -> Result<(), String> {
        {
            let hub = self.hub.lock().unwrap();
            let matches = |p: &HistoryPage| {
                view_matches(p, &hub.library)?;
                kept_matches(p, &hub.library)
            };
            self.page.read_with(self.cx, |p, _| matches(p))?;
        }
        self.day_matches_hub()
    }

    fn day_matches_hub(&mut self) -> Result<(), String> {
        let scoped = self.scoped();
        let hub = self.hub.lock().unwrap();
        self.page.read_with(self.cx, |p, _| {
            if !matches!(p.when, HistoryWhen::Day(_)) {
                return Ok(());
            }
            let all = hub.library.listed(scoped);
            feed_matches(&p.feed, &all, scoped).map_err(|fault| {
                let sessions = |page: &feed::FeedPage| -> Vec<PlayId> {
                    page.sessions.iter().map(|s| s.key).collect()
                };
                let pages: Vec<Vec<PlayId>> = p.feed.pages.iter().map(sessions).collect();
                let starts: Vec<PlayId> = all.iter().map(|s| s[0].play_id()).collect();
                format!("{fault}\n  page {pages:?}\n  hub {starts:?}")
            })
        })
    }

    fn reading_kept(&mut self) -> Result<(), String> {
        let Some(anchor) = self.reading.take() else {
            return Ok(());
        };
        let FeedAnchorKey::Play(id) = anchor.key else {
            return Ok(());
        };
        let scoped = self.scoped();
        let listed = self.hub.lock().unwrap().library.listed(scoped);
        if !listed.iter().flatten().any(|p| p.play_id() == id) {
            return Ok(());
        }
        self.feed(|feed, top| match feed.offset_of(&anchor.key) {
            None => Err(format!("the play being read, {id:?}, is gone")),
            Some(y) if (y - top - anchor.offset).abs() < 1. => Ok(()),
            Some(y) => Err(format!(
                "the play being read, {id:?}, moved from {} to {}",
                anchor.offset,
                y - top
            )),
        })
    }
}

/// The spans, lists and rail the page shows at its level, against the answers
/// the hub would give for them now.
fn view_matches(page: &HistoryPage, library: &Library) -> Result<(), String> {
    let now = |method: &str, params: Value| library.answer(method, &params).unwrap();
    let subject = page.what.subject();
    let span = |by: SpanGranularity, scope: Option<HistoryScope>| -> HistorySpan {
        let params = serde_json::json!({ "by": by, "scope": scope });
        serde_json::from_value(now("history.span", params)).unwrap()
    };
    let same_span = |name: &str, shown: Option<&HistorySpan>, truth: HistorySpan| {
        let shown = shown.ok_or_else(|| format!("no {name} span is shown"))?;
        if (shown.plays, &shown.buckets) == (truth.plays, &truth.buckets) {
            Ok(())
        } else {
            Err(format!(
                "the {name} span shows {} of {} plays",
                shown.plays, truth.plays
            ))
        }
    };
    let when = page.when;
    let all_time = HistoryWhen::AllTime;
    let all = page.all_span.as_ref().map(|s| &s.span);
    same_span("all-music", all, span(SpanGranularity::Month, None))?;
    if let Some(subject) = subject {
        let shown = page.subject_calendar.as_ref().map(|c| &*c.span);
        let scope = all_time.scope(Some(subject));
        same_span("subject", shown, span(SpanGranularity::Month, scope))?;
    }
    if let Some(year) = when.year() {
        let shown = page.find_year_span(&page.what, year);
        let scope = HistoryWhen::Year(year).scope(subject);
        same_span("year", shown.as_deref(), span(SpanGranularity::Day, scope))?;
    }
    if matches!(when, HistoryWhen::Day(_)) {
        return Ok(());
    }
    let view = page.view.as_ref().ok_or("no view")?;
    if !view.matches(&page.what, when, page.lens) {
        return Err("the view is another level's".into());
    }
    snapshot_matches(view, |kind| page.expanded.limit(kind), library)?;
    if when != all_time {
        return Ok(());
    }
    let scope = all_time.scope(subject);
    let params = serde_json::json!({ "limit": LATEST_SESSIONS, "scope": scope });
    let latest: HistorySessions = serde_json::from_value(now("history.sessions", params)).unwrap();
    if page.latest_for_current().map(|l| l.sessions.clone()) != Some(latest.sessions) {
        return Err("the latest plays are stale".into());
    }
    if let Some(song) = page.current_neighbor_song() {
        let shown = page.neighbors_for_current().ok_or("no neighbours")?;
        for dir in [NeighborDirection::Next, NeighborDirection::Previous] {
            let slice = shown.slot(dir).ready();
            let had = slice.map_or(0, |s| s.loaded_limit);
            let params = serde_json::json!({
                "direction": dir, "limit": page.expanded.limit_neighbor(dir).max(had),
                "scope": all_time.scope(Some(&song)),
            });
            let truth: ritornel_contract::NeighborSongs =
                serde_json::from_value(now("history.neighbors", params)).unwrap();
            if slice.map(|s| &s.items) != Some(&truth.songs) {
                return Err(format!("{dir:?} neighbours are stale"));
            }
        }
    }
    Ok(())
}

/// The span and lists of one view, against the answers the hub would give now.
fn snapshot_matches(
    view: &ViewSnapshot,
    limit: impl Fn(ListKind) -> u32,
    library: &Library,
) -> Result<(), String> {
    let now = |method: &str, params: Value| library.answer(method, &params).unwrap();
    let (when, scope) = (view.when, view.when.scope(view.what.subject()));
    let by = match when {
        HistoryWhen::AllTime => SpanGranularity::Month,
        HistoryWhen::Year(_) => SpanGranularity::Day,
        _ => SpanGranularity::DayHour,
    };
    let params = serde_json::json!({ "by": by, "scope": scope });
    let truth: HistorySpan = serde_json::from_value(now("history.span", params)).unwrap();
    let shown = view.span_ready().map(|span| (span.plays, &span.buckets));
    if shown != Some((truth.plays, &truth.buckets)) {
        let shown = shown.map(|(plays, _)| plays);
        let plays = truth.plays;
        return Err(format!(
            "the view at {when:?} shows {shown:?} of {plays} plays"
        ));
    }
    for &kind in view.what.kind().heard_kinds() {
        // A list collapsed again keeps the longer one it had.
        let had = view.list_meta(kind).map_or(0, |(_, limit)| limit);
        let params = serde_json::json!({ "limit": limit(kind).max(had), "scope": scope });
        let truth = now(kind.method(), params);
        let same = match kind {
            ListKind::Artists => {
                let truth: HeardArtists = serde_json::from_value(truth).unwrap();
                let shown = view.artists.ready();
                shown.is_some_and(|s| (&s.items, s.total) == (&truth.artists, truth.total))
            }
            ListKind::Albums => {
                let truth: HeardAlbums = serde_json::from_value(truth).unwrap();
                let shown = view.albums.ready();
                shown.is_some_and(|s| (&s.items, s.total) == (&truth.albums, truth.total))
            }
            ListKind::Songs => {
                let truth: ritornel_contract::HeardSongs = serde_json::from_value(truth).unwrap();
                let shown = view.songs.ready();
                shown.is_some_and(|s| (&s.items, s.total) == (&truth.songs, truth.total))
            }
        };
        if !same {
            return Err(format!("{} is stale at {when:?}", kind.method()));
        }
    }
    Ok(())
}

/// What the page keeps to show again without asking, against the answers the hub
/// would give for it now: other levels and lenses, neighbours, and every span and
/// rail it takes to be current.
fn kept_matches(page: &HistoryPage, library: &Library) -> Result<(), String> {
    let now = |method: &str, params: Value| library.answer(method, &params).unwrap();
    for view in &page.cache {
        snapshot_matches(view, |_| 0, library)
            .map_err(|fault| format!("kept for {:?}: {fault}", view.lens))?;
    }
    let span_is = |span: &HistorySpan, by: SpanGranularity, scope: Option<HistoryScope>| {
        let params = serde_json::json!({ "by": by, "scope": scope });
        let truth: HistorySpan = serde_json::from_value(now("history.span", params)).unwrap();
        (span.plays, &span.buckets) == (truth.plays, &truth.buckets)
    };
    let current = |generation: &u64| *generation == page.reload_gen;
    for (key, span, _) in page.year_spans.iter().filter(|(_, _, g)| current(g)) {
        let scope = HistoryWhen::Year(key.year).scope(key.subject.as_ref());
        if !span_is(span, SpanGranularity::Day, scope) {
            return Err(format!("the span kept for {} is stale", key.year));
        }
    }
    for (subject, span, _) in page.subject_spans.iter().filter(|(_, _, g)| current(g)) {
        let scope = HistoryWhen::AllTime.scope(Some(subject));
        if !span_is(span, SpanGranularity::Month, scope) {
            return Err("a span kept for other music is stale".into());
        }
    }
    for (what, latest, _) in page.latest_cache.iter().filter(|(_, _, g)| current(g)) {
        let scope = HistoryWhen::AllTime.scope(what.subject());
        let params = serde_json::json!({ "limit": LATEST_SESSIONS, "scope": scope });
        let truth: HistorySessions =
            serde_json::from_value(now("history.sessions", params)).unwrap();
        if latest.sessions != truth.sessions {
            return Err("the latest plays kept are stale".into());
        }
    }
    for kept in &page.neighbors_cache {
        for dir in [NeighborDirection::Next, NeighborDirection::Previous] {
            let slice = kept.slot(dir).ready().unwrap();
            let params = serde_json::json!({
                "direction": dir, "limit": slice.loaded_limit,
                "scope": HistoryWhen::AllTime.scope(Some(&kept.subject)),
            });
            let truth: ritornel_contract::NeighborSongs =
                serde_json::from_value(now("history.neighbors", params)).unwrap();
            if slice.items != truth.songs {
                return Err(format!("the {dir:?} neighbours kept are stale"));
            }
        }
    }
    Ok(())
}

/// Every loaded session is the hub's, with nothing missing between them, and
/// every play is on the page or counted in a gap.
fn feed_matches(feed: &DayFeed, all: &[Session], scoped: bool) -> Result<(), String> {
    let loaded: Vec<&FeedSession> = feed.pages.iter().flat_map(|p| &p.sessions).collect();
    let Some(first) = loaded.first() else {
        return if feed.empty_day.is_some() || all.is_empty() {
            Ok(())
        } else {
            Err("nothing is loaded".into())
        };
    };
    let start = all
        .iter()
        .position(|s| s[0].play_id() == first.key)
        .ok_or_else(|| format!("session {:?} is no longer one", first.key))?;
    if feed.older_cursor().is_none() && start > 0 {
        return Err(format!("{start} sessions hidden before the first"));
    }
    let end = start + loaded.len();
    if feed.newer_cursor().is_none() && end != all.len() {
        return Err(format!("{end} of {} sessions up to the newest", all.len()));
    }
    for (fs, truth) in loaded.iter().zip(&all[start..]) {
        session_matches(fs, truth, scoped)?;
    }
    if end > all.len() {
        return Err("more sessions than the hub has".into());
    }
    Ok(())
}

fn session_matches(fs: &FeedSession, truth: &Session, scoped: bool) -> Result<(), String> {
    let key = fs.key;
    if truth[0].play_id() != key {
        return Err(format!("{key:?} stands where {} starts", truth[0].id));
    }
    if fs.session.play_count != Some(truth.len() as u64) {
        return Err(format!("{key:?} counts {:?}", fs.session.play_count));
    }
    let matched = scoped.then(|| truth.iter().filter(|p| p.matched).count() as u64);
    if fs.session.matched_count != matched {
        let shown = fs.session.matched_count;
        return Err(format!("{key:?} counts {shown:?} matches of {matched:?}"));
    }
    let times = (fs.session.started_at_ms, fs.session.ended_at_ms);
    if times != (Some(truth[0].ms()), truth.last().map(SimPlay::ms)) {
        return Err(format!("{key:?} runs over {times:?}"));
    }
    let mut at = fs.session.omitted_before.unwrap_or(0) as usize;
    for (row, play) in fs.session.plays.iter().enumerate() {
        if let Some(gap) = fs.middle_gap_at(row) {
            at += gap.unwrap_or(0) as usize;
        }
        let p = &play.play.play;
        let expected = truth.get(at).filter(|t| t.play_id() == p.play_id);
        if expected.is_none_or(|t| p.track.title.as_deref() != Some(t.title().as_str())) {
            return Err(format!("{key:?} row {row} is stale: {:?}", p.track.title));
        }
        if play.matched != scoped.then_some(truth[at].matched) {
            return Err(format!("{key:?} row {row} is matched {:?}", play.matched));
        }
        at += 1;
    }
    at += fs.session.omitted_after.unwrap_or(0) as usize;
    if at != truth.len() {
        return Err(format!("{key:?} accounts for {at} of {}", truth.len()));
    }
    Ok(())
}

/// Opens the page on the newest day of `library`, with music chosen if `scoped`.
fn open_page(
    library: Library,
    rng: Rng,
    scoped: bool,
    small_window: bool,
    cx: &mut gpui::TestAppContext,
) -> Sweep<'_> {
    cx.executor().allow_parking();
    let newest = library.plays.last().unwrap().date();
    let day = CalendarDate::parse_ymd(&newest).unwrap();
    let hub: Hub = Arc::new(Mutex::new(SimHub {
        library,
        arrivals: 0,
        held: Vec::new(),
        issued: Vec::new(),
        refused: None,
    }));
    let (net, wire) = Wire::to(&hub);
    let link = cx.update(crate::link::unlinked);
    let followed = link.clone();
    let home = cx.update(|cx| cx.focus_handle());
    let focus = home.clone();
    let (page, cx) = cx.add_window_view(move |_, cx| shown_page(&followed, cx).with_home(focus));
    cx.simulate_window_resize(cx.window_handle(), size(px(1200.), px(VIEWPORT)));
    let notices = Arc::new(Mutex::new(Vec::new()));
    let told = Arc::clone(&notices);
    cx.update(|_, cx| {
        let heard = move |_, event: &HistoryEvent, _: &mut gpui::App| {
            if let HistoryEvent::Notice(words) = event {
                told.lock().unwrap().push(*words);
            }
        };
        cx.subscribe(&page, heard).detach();
    });
    link.update(cx, |_, cx| cx.emit(LinkEvent::Connected(Arc::new(net))));
    let mut sweep = Sweep {
        rng,
        hub,
        wire,
        link,
        page,
        home,
        cx,
        out: Vec::new(),
        settled: 0,
        unannounced: Vec::new(),
        failed: false,
        notices,
        reading: None,
        opened: Vec::new(),
        opening: Vec::new(),
        log: String::new(),
    };
    sweep.settle();
    if small_window {
        sweep.act(|p, _| {
            p.feed.max_pages = 4;
            p.feed.trim_guard = PREFETCH_MARGIN + 300.;
        });
    }
    sweep.act(|p, cx| p.choose_when(HistoryWhen::Day(day), cx));
    if scoped {
        let artist = artist_what("Alder", Some(0x11));
        sweep.act(|p, cx| p.choose_what(artist, false, cx));
    }
    sweep
}

fn sweep(seed: u64, cx: &mut gpui::TestAppContext) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let library = Library::new(&mut rng);
    // Some seeds keep a window small enough to evict pages.
    let mut sweep = open_page(
        library,
        rng,
        seed.is_multiple_of(2),
        seed.is_multiple_of(3),
        cx,
    );
    let mut result = sweep.drain();
    for _ in 0..40 {
        result = result.and_then(|()| sweep.step());
    }
    result
        .and_then(|()| sweep.drain())
        .map_err(|fault| format!("seed {seed}: {fault}\n{}", sweep.log))
}

/// Sweeps every fourth seed from `first`, so the four tests share the seeds.
fn sweep_from(first: u64, cx: &mut gpui::TestAppContext) {
    let seeds = (first..SEEDS).step_by(4);
    let faults: Vec<String> = seeds.filter_map(|seed| sweep(seed, cx).err()).collect();
    assert!(
        faults.is_empty(),
        "{} seeds failed:\n{}",
        faults.len(),
        faults.join("\n")
    );
}

#[gpui::test]
fn page_matches_hub_and_keeps_reading_position_0(cx: &mut gpui::TestAppContext) {
    sweep_from(0, cx);
}

#[gpui::test]
fn page_matches_hub_and_keeps_reading_position_1(cx: &mut gpui::TestAppContext) {
    sweep_from(1, cx);
}

#[gpui::test]
fn page_matches_hub_and_keeps_reading_position_2(cx: &mut gpui::TestAppContext) {
    sweep_from(2, cx);
}

#[gpui::test]
fn page_matches_hub_and_keeps_reading_position_3(cx: &mut gpui::TestAppContext) {
    sweep_from(3, cx);
}

/// Twenty earlier days of one short session each, and today's long one, whose
/// second and last plays alone are by the chosen artist.
fn twenty_days_and_today() -> Library {
    let mut library = Library {
        plays: Vec::new(),
        next_id: 1,
        revision: 1,
        limits: SMALL,
    };
    let mut add = |at: i64, matched: bool| {
        library.plays.push(SimPlay {
            id: library.next_id,
            at,
            matched,
            retitled: 0,
        });
        library.next_id += 1;
    };
    for day in 0..20 {
        for song in 0..3 {
            add(day * 1440 + 600 + song * 3, song == 1);
        }
    }
    for song in 0..40 {
        add(20 * 1440 + 600 + song * 3, song == 1 || song == 39);
    }
    library
}

/// The page with every day loaded and the reader on a play deep inside a gap
/// they opened in today's session.
fn reading_inside_a_gap(scoped: bool, cx: &mut gpui::TestAppContext) -> (Sweep<'_>, PlayId) {
    let mut page = open_page(twenty_days_and_today(), Rng::new(1), scoped, false, cx);
    page.drain().unwrap();
    for _ in 0..8 {
        page.act(|p, cx| p.retry_feed_edge(FeedDir::Older, cx));
        page.drain().unwrap();
    }
    let (key, gap) = page.feed(|feed, _| {
        assert!(feed.older_cursor().is_none(), "every day is loaded");
        let more = feed.items.iter().find_map(|item| match *item {
            FeedItem::MoreRow {
                session_key,
                target,
                ..
            } => Some((session_key, target)),
            _ => None,
        });
        more.unwrap()
    });
    page.act(|p, cx| p.open_gap(key, gap, cx));
    page.drain().unwrap();
    let play = page.feed(|feed, _| feed.session(key).unwrap().session.plays[8].clone());
    let play = play.play.play.play_id;
    page.read_at(play);
    page.drain().unwrap();
    (page, play)
}

impl Sweep<'_> {
    /// The reader scrolls until `play` is the first on screen.
    fn read_at(&mut self, play: PlayId) {
        let by = self.feed(|feed, top| feed.offset_of(&FeedAnchorKey::Play(play)).unwrap() - top);
        self.act(|p, cx| p.scroll.update(cx, |s, cx| s.jump(by, VIEWPORT, cx)));
        self.moved();
        assert_eq!(self.on_screen(), Some(play));
    }

    fn on_screen(&mut self) -> Option<PlayId> {
        match self.feed(|feed, top| feed.capture_anchor(top))?.key {
            FeedAnchorKey::Play(play) => Some(play),
            _ => None,
        }
    }

    fn shows(&mut self, play: PlayId) -> bool {
        self.shown().contains(&play)
    }

    /// A song ends in today's session. Returns its play.
    fn song_ends(&mut self) -> PlayId {
        let mut hub = self.hub.lock().unwrap();
        let library = &mut hub.library;
        library.revision += 1;
        let at = library.plays.last().unwrap().at + 3;
        library.add(at, &mut Rng::new(1));
        let added = library.plays.last().unwrap().play_id();
        self.unannounced
            .push((LibraryChange::Stats, library.revision));
        added
    }

    /// A play is added to the session `play` is in, soon after it.
    fn play_added_after(&mut self, play: PlayId) {
        let library = &mut self.hub.lock().unwrap().library;
        library.revision += 1;
        let Some(read) = library.plays.iter().find(|p| p.play_id() == play) else {
            return;
        };
        let read = read.at;
        let taken = |at: &i64| library.plays.iter().any(|p| p.at == *at);
        let free = (read..).find(|at| !taken(at)).unwrap();
        library.add(free, &mut Rng::new(1));
        self.unannounced
            .push((LibraryChange::Stats, library.revision));
    }

    /// The hub refuses the refresh's next read.
    fn fail_refresh(&mut self) {
        let refresh = |(read, _): &(Read, usize)| matches!(read, Read::Refresh(_));
        let at = self.out.iter().position(refresh).unwrap();
        self.fail_nth(at);
    }

    /// Lets the refresh's next answer through, whatever else is out.
    fn answer_refresh(&mut self) {
        let refresh = |(read, _): &(Read, usize)| matches!(read, Read::Refresh(_));
        let at = self.out.iter().position(refresh).unwrap();
        self.answer_nth(at);
    }

    /// Takes the reader, mid-refresh, to a play that refresh is about to hide, and
    /// lets it. Returns that play.
    fn displace(&mut self) -> PlayId {
        self.song_ends();
        self.announce();
        // The two reads that look up where the reader was.
        self.answer_refresh();
        self.answer_refresh();
        let deeper = self.feed(|feed, _| {
            let mut sessions = feed.pages.iter().flat_map(|p| &p.sessions);
            let long = sessions.find(|s| s.session.plays.len() > 35).unwrap();
            long.session.plays[35].play.play.play_id
        });
        self.read_at(deeper);
        self.answer_refresh();
        assert!(!self.shows(deeper) && self.refreshing());
        deeper
    }

    /// Whether the refresh is reading the sessions around a play it displaced.
    fn reading_around(&mut self) -> bool {
        let refresh = |(read, _): &&(Read, usize)| matches!(read, Read::Refresh(_));
        let Some((_, arrival)) = self.out.iter().find(refresh) else {
            return false;
        };
        let around = !self.hub.lock().unwrap().held(*arrival).params["aroundPlayId"].is_null();
        around && self.feed(|feed, _| feed.displaced.is_some())
    }

    /// Whether the refresh is down to looking up the play it displaced.
    fn closing(&mut self) -> bool {
        let refresh = |(read, _): &&(Read, usize)| matches!(read, Read::Refresh(_));
        let Some((_, arrival)) = self.out.iter().find(refresh) else {
            return false;
        };
        self.hub.lock().unwrap().held(*arrival).method == "history.session"
    }

    fn refreshing(&mut self) -> bool {
        self.feed(|feed, _| feed.refresh_read.is_reading())
    }
}

#[gpui::test]
fn refresh_of_many_reads_returns_to_play_it_hid(cx: &mut gpui::TestAppContext) {
    for scoped in [false, true] {
        let (mut page, play) = reading_inside_a_gap(scoped, cx);
        page.song_ends();
        page.announce();
        let mut reads = 0;
        while page.refreshing() {
            page.answer_refresh();
            reads += 1;
            assert_eq!(page.on_screen(), Some(play), "after {reads} answers");
        }
        assert!(reads > 5, "{reads} reads");
        page.drain().unwrap();
        assert_eq!(page.on_screen(), Some(play));
    }
}

#[gpui::test]
fn gap_opened_nearby_is_open_after_a_refresh(cx: &mut gpui::TestAppContext) {
    for scoped in [false, true] {
        let (mut page, inside) = reading_inside_a_gap(scoped, cx);
        // Reading today's first play, which the refresh does not hide.
        let first = page.feed(|feed, _| {
            let mut sessions = feed.pages.iter().flat_map(|p| &p.sessions);
            let today = sessions.find(|s| {
                s.session
                    .plays
                    .iter()
                    .any(|p| p.play.play.play_id == inside)
            });
            today.unwrap().session.plays[0].play.play.play_id
        });
        page.read_at(first);
        page.drain().unwrap();
        page.song_ends();
        page.announce();
        while page.shows(inside) {
            page.answer_refresh();
        }
        page.drain().unwrap();
        assert!(page.shows(inside));
        assert_eq!(page.on_screen(), Some(first));
    }
}

#[gpui::test]
fn opened_gap_a_new_match_divides_stays_open(cx: &mut gpui::TestAppContext) {
    // Forty plays, of which the second and the last are by the chosen artist.
    let mut library = real_days(&[(0..40).map(|n| n * 2).collect()]);
    for id in [2, 40] {
        library.plays[id - 1].matched = true;
    }
    let mut page = open_page(library, Rng::new(1), true, false, cx);
    page.drain().unwrap();
    let gap = page.feed(|feed, _| {
        let gap = |item: &FeedItem| match *item {
            FeedItem::MoreRow { target, .. } => Some(target),
            _ => None,
        };
        feed.items.iter().find_map(gap).unwrap()
    });
    page.act(|p, cx| p.open_gap(play_id_of(1), gap, cx));
    page.drain().unwrap();
    page.read_at(play_id_of(1));
    page.after(|library| {
        library.add(600 + 41, &mut Rng::new(1));
        let added = library.plays.iter_mut().find(|p| p.id == 41);
        added.unwrap().matched = true;
    });
    assert_eq!(page.on_screen(), Some(play_id_of(1)));
    assert!((1..=41).all(|id| page.shows(play_id_of(id))));
}

#[gpui::test]
fn opened_gap_stays_open_when_its_session_joins_an_earlier_one(cx: &mut gpui::TestAppContext) {
    // Three plays, and twenty more forty minutes later, of which four show.
    let minutes = (0..3).chain(42..62).collect();
    let mut library = real_days(&[minutes]);
    library.limits = SMALL;
    let mut page = open_page(library, Rng::new(1), false, false, cx);
    page.drain().unwrap();
    page.act(|p, cx| p.open_gap(play_id_of(4), GapTarget::After, cx));
    page.drain().unwrap();
    page.read_at(play_id_of(1));
    page.after(|library| library.add(600 + 20, &mut Rng::new(1)));
    assert_eq!(page.on_screen(), Some(play_id_of(1)));
    assert!((1..=24).all(|id| page.shows(play_id_of(id))));
}

#[gpui::test]
fn opened_gap_stays_open_on_both_sides_of_a_page_boundary(cx: &mut gpui::TestAppContext) {
    // Three sessions fill a page. The first splits in what the reader opened, and
    // its first half is on the page before.
    let minutes = (0..20).map(|n| n * 20).chain([500, 600]).collect();
    let mut library = real_days(&[minutes]);
    library.limits = SMALL;
    let mut page = open_page(library, Rng::new(1), false, false, cx);
    page.drain().unwrap();
    page.act(|p, cx| p.open_gap(play_id_of(1), GapTarget::After, cx));
    page.drain().unwrap();
    page.read_at(play_id_of(11));
    page.after(|library| library.plays.retain(|p| p.id != 10));
    assert_eq!(page.on_screen(), Some(play_id_of(11)));
    assert!((1..=20).all(|id| id == 10 || page.shows(play_id_of(id))));
}

#[gpui::test]
fn opened_gap_fills_again_when_its_day_is_clicked(cx: &mut gpui::TestAppContext) {
    let mut library = real_days(&[(0..40).collect(), (0..100).collect()]);
    for play in &mut library.plays {
        play.matched = play.id == 2 || play.id >= 40;
    }
    let mut page = open_page(library, Rng::new(1), true, false, cx);
    page.drain().unwrap();
    let gap = GapTarget::Middle {
        left: play_id_of(3),
        right: play_id_of(39),
        side: MiddleSide::AfterLeft,
    };
    page.act(|p, cx| p.open_gap(play_id_of(1), gap, cx));
    page.drain().unwrap();
    assert!(page.shows(play_id_of(20)));
    // Too far away to be filled by the refresh.
    page.read_at(play_id_of(130));
    page.song_ends();
    page.announce();
    page.drain().unwrap();
    assert!(!page.shows(play_id_of(20)));
    page.go(ymd(2016, 3, 1));
    page.drain().unwrap();
    assert!(page.shows(play_id_of(20)));
}

/// One session a day, of the plays given as minutes from 10:00, on a hub that
/// sends what a real one does.
fn real_days(days: &[Vec<i64>]) -> Library {
    let mut library = Library {
        plays: Vec::new(),
        next_id: 1,
        revision: 1,
        limits: REAL,
    };
    for (day, minutes) in (0..).zip(days) {
        for minute in minutes {
            library.plays.push(SimPlay {
                id: library.next_id,
                at: day * 1440 + 600 + minute,
                matched: false,
                retitled: 0,
            });
            library.next_id += 1;
        }
    }
    library
}

impl Sweep<'_> {
    /// Commits and announces one change, and answers every read it causes.
    fn after(&mut self, change: impl FnOnce(&mut Library)) {
        self.commit(change);
        self.drain().unwrap();
    }

    fn commit(&mut self, change: impl FnOnce(&mut Library)) {
        let library = &mut self.hub.lock().unwrap().library;
        change(library);
        library.revision += 1;
        self.unannounced
            .push((LibraryChange::Stats, library.revision));
    }

    fn told(&mut self) -> Vec<&'static str> {
        std::mem::take(&mut *self.notices.lock().unwrap())
    }
}

/// A day of fifteen sessions, a full page, the first of ten plays twenty minutes
/// apart, with the reader on its second play.
fn reading_first_of_a_full_page(cx: &mut gpui::TestAppContext) -> Sweep<'_> {
    let mut minutes: Vec<i64> = (0..10).map(|n| n * 20).collect();
    minutes.extend((0..14).map(|n| 240 + n * 40));
    let mut page = open_page(real_days(&[minutes]), Rng::new(1), false, false, cx);
    page.drain().unwrap();
    page.read_at(play_id_of(2));
    page
}

#[gpui::test]
fn splitting_the_first_session_of_a_page_keeps_play_being_read(cx: &mut gpui::TestAppContext) {
    let mut page = reading_first_of_a_full_page(cx);
    page.after(|library| library.plays.retain(|p| p.id != 6));
    assert_eq!(page.on_screen(), Some(play_id_of(2)));
}

/// A session of 3,400 plays a minute apart with the reader on the 3,300th, far
/// past what any few answers from its start would reach.
fn reading_deep_in_a_long_session(cx: &mut gpui::TestAppContext) -> Sweep<'_> {
    let library = real_days(&[(0..3400).collect()]);
    let mut page = open_page(library, Rng::new(1), false, false, cx);
    page.drain().unwrap();
    while !page.shows(play_id_of(3300)) {
        let key = play_id_of(1);
        page.act(|p, cx| p.open_gap(key, GapTarget::After, cx));
        page.drain().unwrap();
    }
    page.read_at(play_id_of(3300));
    page
}

#[gpui::test]
fn play_deep_in_a_long_session_is_kept(cx: &mut gpui::TestAppContext) {
    let mut page = reading_deep_in_a_long_session(cx);
    page.after(|library| library.add(600 + 3400, &mut Rng::new(1)));
    assert_eq!(page.on_screen(), Some(play_id_of(3300)));
    assert_eq!(page.told(), Vec::<&str>::new());
}

#[gpui::test]
fn play_is_kept_in_a_session_whose_start_is_out_of_reach(cx: &mut gpui::TestAppContext) {
    // As one of over 4,096 plays is: the hub says nothing of where it starts.
    let mut library = real_days(&[(0..100).collect()]);
    library.limits = Limits { walk: 30, ..SMALL };
    let mut page = open_page(library, Rng::new(1), false, false, cx);
    let settle = |page: &mut Sweep<'_>| {
        while !page.out.is_empty() {
            page.answer();
        }
    };
    settle(&mut page);
    let (key, start) = page.feed(|feed, _| {
        let session = &feed.pages[0].sessions[0];
        (session.key, session.session.session_start_play_id)
    });
    assert_eq!((key, start), (play_id_of(70), None));
    page.act(|p, cx| p.open_gap(key, GapTarget::After, cx));
    settle(&mut page);
    page.read_at(play_id_of(85));
    let mark = page.hub.lock().unwrap().arrivals;
    page.song_ends();
    page.announce();
    settle(&mut page);
    assert_eq!(page.on_screen(), Some(play_id_of(85)));
    assert_eq!(page.told(), Vec::<&str>::new());
    // Two spans, the page, the two that find the play, and the gap before them.
    // Not another page around it, as if its session were not loaded.
    assert_eq!(page.hub.lock().unwrap().arrivals - mark, 6);
}

#[gpui::test]
fn removed_play_being_read_gives_way_to_its_nearest_neighbour(cx: &mut gpui::TestAppContext) {
    let mut page = reading_deep_in_a_long_session(cx);
    page.after(|library| library.plays.retain(|p| p.id != 3300));
    assert_eq!(page.on_screen(), Some(play_id_of(3301)));
    // The next two go together with it, so the one before is nearest.
    page.after(|library| library.plays.retain(|p| !(3301..3304).contains(&p.id)));
    assert_eq!(page.on_screen(), Some(play_id_of(3299)));
    assert_eq!(page.told(), Vec::<&str>::new());

    let mut page = reading_first_of_a_full_page(cx);
    page.after(|library| library.plays.retain(|p| p.id != 6 && p.id != 2));
    assert_eq!(page.on_screen(), Some(play_id_of(3)));
    assert_eq!(page.told(), Vec::<&str>::new());
}

#[gpui::test]
fn going_back_lands_on_a_play_deep_in_its_session(cx: &mut gpui::TestAppContext) {
    for scoped in [false, true] {
        let (mut page, play) = reading_inside_a_gap(scoped, cx);
        let visit = page.page.read_with(page.cx, |p, cx| p.visit(cx));
        page.go(HistoryWhen::month(2016, 3).unwrap());
        page.drain().unwrap();
        page.act(|p, cx| p.restore(&visit, cx));
        page.drain().unwrap();
        assert_eq!(page.on_screen(), Some(play));
        assert_eq!(page.told(), Vec::<&str>::new());
    }
}

#[gpui::test]
fn going_back_to_a_play_whose_session_is_changing_finds_it(cx: &mut gpui::TestAppContext) {
    // The change lands before each of the reads going back takes.
    for before in 0..3 {
        let (mut page, play) = reading_inside_a_gap(false, cx);
        let visit = page.page.read_with(page.cx, |p, cx| p.visit(cx));
        page.go(HistoryWhen::month(2016, 3).unwrap());
        page.drain().unwrap();
        page.act(|p, cx| p.restore(&visit, cx));
        for read in 0..3 {
            if read == before {
                page.play_added_after(play);
            }
            let initial = |(read, _): &(Read, usize)| matches!(read, Read::Initial(_));
            let at = page.out.iter().position(initial).unwrap();
            page.answer_nth(at);
        }
        page.drain().unwrap();
        assert_eq!(page.on_screen(), Some(play), "changed before read {before}");
        assert_eq!(page.told(), Vec::<&str>::new());
    }
}

#[gpui::test]
fn returning_after_a_change_keeps_an_empty_day(cx: &mut gpui::TestAppContext) {
    // Nothing was played on the second, between two days with a session each.
    let library = real_days(&[vec![0], vec![], (0..30).map(|n| n * 2).collect()]);
    let mut page = open_page(library, Rng::new(1), false, false, cx);
    let empty = ymd(2016, 3, 2);
    page.go(empty);
    page.drain().unwrap();
    let on = |page: &mut Sweep<'_>| {
        let at = page
            .page
            .read_with(page.cx, |p, cx| p.visit(cx).feed_anchor);
        (page.when(), at)
    };
    let before = on(&mut page);
    assert_eq!(before.0, empty);
    let visit = page.page.read_with(page.cx, |p, cx| p.visit(cx));
    page.act(|p, cx| p.seen(false, cx));
    page.song_ends();
    page.announce();
    page.return_to(&visit);
    page.drain().unwrap();
    assert_eq!(on(&mut page), before);
}

#[gpui::test]
fn connection_lost_while_landing_on_a_play_is_picked_up_again(cx: &mut gpui::TestAppContext) {
    let (mut page, play) = reading_inside_a_gap(false, cx);
    let visit = page.page.read_with(page.cx, |p, cx| p.visit(cx));
    page.act(|p, cx| {
        p.feed.reset();
        p.restore(&visit, cx);
    });
    while page.feed(|feed, _| feed.pages.is_empty()) {
        page.answer();
    }
    assert!(page.feed(|feed, _| !feed.settled && feed.initial.is_reading()));
    page.reconnect(false);
    page.drain().unwrap();
    assert_eq!(page.on_screen(), Some(play));
}

#[gpui::test]
fn clearing_music_inside_a_gap_stays_on_the_play(cx: &mut gpui::TestAppContext) {
    let (mut page, _) = reading_inside_a_gap(true, cx);
    let line = |page: &mut Sweep<'_>| page.feed(|feed, top| feed.nearest_play_anchor(top));
    let (before, play) = line(&mut page).unwrap();
    page.act(|p, cx| p.choose_what(HistoryWhat::All, false, cx));
    page.drain().unwrap();
    let (after, still) = line(&mut page).unwrap();
    assert_eq!((still, after.offset), (play, before.offset));
}

#[gpui::test]
fn late_play_in_a_past_window_is_shown_in_place(cx: &mut gpui::TestAppContext) {
    let mut page = open_page(twenty_days_and_today(), Rng::new(1), false, false, cx);
    page.drain().unwrap();
    page.go(ymd(2016, 3, 4));
    page.drain().unwrap();
    assert!(page.feed(|feed, _| feed.newer_cursor().is_some()));
    let reading = page.shown()[1];
    page.read_at(reading);
    let mut late = None;
    page.after(|library| {
        library.add(3 * 1440 + 612, &mut Rng::new(1));
        late = library
            .plays
            .iter()
            .find(|p| p.at == 3 * 1440 + 612)
            .cloned();
    });
    assert!(page.shows(late.unwrap().play_id()));
    assert_eq!(page.on_screen(), Some(reading));
}

#[gpui::test]
fn play_swapped_inside_an_opened_gap_is_swapped_on_screen(cx: &mut gpui::TestAppContext) {
    // The gap holds the last fifty of 250 plays, ending as it did before.
    let library = real_days(&[(0..250).map(|n| n * 2).collect()]);
    let mut page = open_page(library, Rng::new(1), false, false, cx);
    page.drain().unwrap();
    page.act(|p, cx| p.open_gap(play_id_of(1), GapTarget::After, cx));
    page.drain().unwrap();
    page.read_at(play_id_of(212));
    page.after(|library| {
        library.plays.retain(|p| p.id != 216);
        library.add(600 + 215 * 2 + 1, &mut Rng::new(1));
    });
    assert!(!page.shows(play_id_of(216)) && page.shows(play_id_of(251)));
    assert_eq!(page.on_screen(), Some(play_id_of(212)));
}

#[gpui::test]
fn refresh_reads_more_only_for_a_play_or_gap_it_would_hide(cx: &mut gpui::TestAppContext) {
    // Four hundred plays, of which an answer holds the first two hundred.
    let cases = [
        ("nothing opened", false, 50, 3),
        ("a gap opened far below", true, 50, 3),
        ("a gap opened just below", true, 195, 4),
        ("reading inside the gap", true, 250, 5),
    ];
    for (case, opened, reading, reads) in cases {
        let library = real_days(&[(0..400).collect()]);
        let mut page = open_page(library, Rng::new(1), false, false, cx);
        page.drain().unwrap();
        if opened {
            page.act(|p, cx| p.open_gap(play_id_of(1), GapTarget::After, cx));
            page.drain().unwrap();
        }
        page.read_at(play_id_of(reading));
        let mark = page.hub.lock().unwrap().arrivals;
        page.after(|library| library.add(600 + 5000, &mut Rng::new(1)));
        let asked = page.hub.lock().unwrap().arrivals - mark;
        assert_eq!(asked, reads, "{case}");
        assert_eq!(page.on_screen(), Some(play_id_of(reading)), "{case}");
    }
}

#[gpui::test]
fn change_a_failed_refresh_left_owed_is_shown_at_the_next_chance(cx: &mut gpui::TestAppContext) {
    type Chance = fn(&mut Sweep<'_>);
    let chances: [(&str, Chance); 3] = [
        ("the tab is shown again", |page| {
            page.act(|p, cx| p.seen(false, cx));
            page.act(|p, cx| p.seen(true, cx));
        }),
        ("a loaded day is clicked", |page| {
            page.act(|p, cx| p.choose_when(ymd(2016, 3, 19), cx));
        }),
        ("another read is answered", |page| {
            let key = play_id_of(61);
            page.act(|p, cx| p.open_gap(key, GapTarget::After, cx));
            page.answer();
        }),
    ];
    for (chance, take) in chances {
        let mut page = open_page(twenty_days_and_today(), Rng::new(1), false, false, cx);
        page.drain().unwrap();
        page.song_ends();
        page.announce();
        // The spans answer first, so nothing but the refresh is out to fail.
        while page.out.len() > 1 {
            let spans = |(read, _): &(Read, usize)| matches!(read, Read::Part(..));
            let at = page.out.iter().position(spans).unwrap();
            page.answer_nth(at);
        }
        for _ in 0..2 {
            page.fail_refresh();
        }
        let counted = |page: &mut Sweep<'_>| {
            page.feed(|feed, _| feed.session(play_id_of(61)).unwrap().session.play_count)
        };
        assert!(page.out.is_empty() && counted(&mut page) == Some(40));
        take(&mut page);
        while !page.out.is_empty() {
            page.answer();
        }
        assert_eq!(counted(&mut page), Some(41), "when {chance}");
    }
}

#[gpui::test]
fn every_read_of_a_level_that_failed_is_read_again_on_return(cx: &mut gpui::TestAppContext) {
    let year = HistoryWhen::Year(2016);
    let month = HistoryWhen::month(2016, 3).unwrap();
    let song = song_what("Harbor", 0x33);
    let levels = [
        (year, HistoryWhat::All, vec!["year", "history.albums"]),
        (month, HistoryWhat::All, vec!["month"]),
        (month, HistoryWhat::All, vec!["year", "history.songs"]),
        (HistoryWhen::AllTime, song.clone(), vec!["next"]),
        (HistoryWhen::AllTime, song, vec!["subject", "before"]),
        (
            HistoryWhen::AllTime,
            HistoryWhat::All,
            vec!["all", "latest"],
        ),
    ];
    for (when, what, failing) in levels {
        // With what did not fail still being read, and with nothing left out.
        for answered in [false, true] {
            let mut page = open_page(twenty_days_and_today(), Rng::new(1), false, false, cx);
            page.go(when);
            let what = what.clone();
            page.act(|p, cx| p.choose_what(what, false, cx));
            page.drain().unwrap();
            page.song_ends();
            page.announce();
            for part in &failing {
                let is_part = |read: &Read| matches!(read, Read::Part(name, ..) if name == part);
                let at = page.out.iter().position(|(read, _)| is_part(read));
                let at = at.unwrap();
                page.fail_nth(at);
            }
            while answered && !page.out.is_empty() {
                page.answer();
            }
            page.leave_and_return();
            let fault = page.drain().err();
            assert_eq!(fault, None, "{failing:?} failed at {when:?}");
        }
    }
}

#[gpui::test]
fn gap_and_edge_that_failed_are_read_again_on_return(cx: &mut gpui::TestAppContext) {
    let mut page = open_page(
        real_days(&[(0..400).collect()]),
        Rng::new(1),
        false,
        false,
        cx,
    );
    page.drain().unwrap();
    page.read_at(play_id_of(195));
    page.act(|p, cx| p.open_gap(play_id_of(1), GapTarget::After, cx));
    page.fail_nth(0);
    assert!(page.out.is_empty() && !page.shows(play_id_of(201)));
    page.leave_and_return();
    page.drain().unwrap();
    assert!(page.shows(play_id_of(201)));
    assert_eq!(page.on_screen(), Some(play_id_of(195)));

    let mut page = open_page(twenty_days_and_today(), Rng::new(1), false, false, cx);
    let older = |(read, _): &(Read, usize)| matches!(read, Read::Older(_));
    while !page.out.iter().any(older) {
        page.answer();
    }
    let at = page.out.iter().position(older).unwrap();
    page.fail_nth(at);
    while !page.out.is_empty() {
        page.answer();
    }
    let days = page.shown().len();
    page.leave_and_return();
    page.drain().unwrap();
    assert!(page.shown().len() > days);
}

#[gpui::test]
fn reader_off_their_play_is_brought_back_after_the_read_for_it_fails(
    cx: &mut gpui::TestAppContext,
) {
    type Chance = fn(&mut Sweep<'_>);
    let chances: [(&str, Chance); 4] = [
        // Both spans are still out when the read fails.
        ("the spans are answered", |_| {}),
        ("the tab is shown again", |page| {
            page.act(|p, cx| p.seen(false, cx));
            page.act(|p, cx| p.seen(true, cx));
        }),
        ("a loaded day is clicked", |page| {
            // Clicking takes the reader to its first play, and they go on from there.
            page.act(|p, cx| p.choose_when(ymd(2016, 3, 2), cx));
        }),
        ("another change is announced", |page| {
            page.song_ends();
            page.announce();
        }),
    ];
    for (at, (chance, take)) in chances.into_iter().enumerate() {
        // A full page over two days. Its first session splits, and what comes
        // before the split is no longer on the newest page.
        let mut minutes: Vec<i64> = (0..10).map(|n| n * 20).collect();
        minutes.extend((0..13).map(|n| 240 + n * 40));
        let days = [minutes, vec![0]];
        let mut page = open_page(real_days(&days), Rng::new(1), false, false, cx);
        page.drain().unwrap();
        page.read_at(play_id_of(2));
        page.commit(|library| library.plays.retain(|p| p.id != 6));
        page.announce();
        if at > 0 {
            while page.out.len() > 1 {
                let spans = |(read, _): &(Read, usize)| matches!(read, Read::Part(..));
                let span = page.out.iter().position(spans).unwrap();
                page.answer_nth(span);
            }
        }
        while !page.reading_around() {
            page.answer_refresh();
        }
        page.fail_refresh();
        page.fail_refresh();
        assert!(!page.shows(play_id_of(2)) && !page.refreshing());
        assert_eq!(page.told(), [SEEK_FAILED_NOTICE]);
        take(&mut page);
        while !page.out.is_empty() {
            page.answer();
        }
        let on = if at == 2 { 24 } else { 2 };
        assert_eq!(page.on_screen(), Some(play_id_of(on)), "when {chance}");
    }
}

#[gpui::test]
fn changes_faster_than_answers_still_let_a_level_draw(cx: &mut gpui::TestAppContext) {
    let mut page = open_page(twenty_days_and_today(), Rng::new(1), false, false, cx);
    page.drain().unwrap();
    page.go(HistoryWhen::month(2016, 3).unwrap());
    let mark = page.hub.lock().unwrap().arrivals;
    let ready = |page: &mut Sweep<'_>| {
        page.page.read_with(page.cx, |p, _| {
            let view = p.view.as_ref();
            view.is_some_and(|v| v.is_complete())
        })
    };
    // A scan announces another change before each answer comes.
    for _ in 0..12 {
        page.song_ends();
        page.announce();
        page.answer();
    }
    assert!(
        ready(&mut page),
        "the lists are drawn while changes keep coming"
    );
    let asked = page.hub.lock().unwrap().arrivals - mark;
    assert!(asked <= 20, "{asked} reads for twelve answers");
    page.drain().unwrap();
}

#[gpui::test]
fn latest_plays_that_failed_are_read_again_on_going_back(cx: &mut gpui::TestAppContext) {
    let mut page = open_page(twenty_days_and_today(), Rng::new(1), false, false, cx);
    page.go(HistoryWhen::AllTime);
    let latest = |(read, _): &(Read, usize)| matches!(read, Read::Part("latest", ..));
    let at = page.out.iter().position(latest).unwrap();
    page.fail_nth(at);
    page.go(HistoryWhen::month(2016, 3).unwrap());
    page.go(HistoryWhen::AllTime);
    page.drain().unwrap();
}

impl Sweep<'_> {
    /// Answers everything but `held`, and whatever those answers lead to.
    fn answer_all_but(&mut self, held: &str) {
        let part = |read: &Read| matches!(read, Read::Part(name, ..) if *name == held);
        while let Some(at) = self.out.iter().position(|(read, _)| !part(read)) {
            self.answer_nth(at);
        }
        let out: Vec<_> = self.out.iter().map(|(read, _)| part(read)).collect();
        assert_eq!(out, [true], "only the {held} read is out");
    }
}

/// The reader is at `when` as a second change is announced, while the `span` read
/// for the first is still out. It comes, from before the second, and its
/// replacement is asked for. Then they go elsewhere, and come back once everything
/// is in.
fn leaves_an_outdated_span_and_returns(
    (when, what): (HistoryWhen, HistoryWhat),
    span: &str,
    elsewhere: impl Fn(&mut Sweep<'_>),
    back: impl Fn(&mut Sweep<'_>),
    cx: &mut gpui::TestAppContext,
) {
    let mut library = real_days(&[(0..3).collect()]);
    library.plays.iter_mut().for_each(|p| p.matched = true);
    let mut page = open_page(library, Rng::new(1), false, false, cx);
    page.go(when);
    let chosen = what.clone();
    page.act(|p, cx| p.choose_what(chosen, false, cx));
    page.drain().unwrap();
    for minute in [3, 4] {
        page.commit(|library| {
            library.add(600 + minute, &mut Rng::new(1));
            library.plays.last_mut().unwrap().matched = true;
        });
        page.announce();
        page.answer_all_but(span);
    }
    page.answer_nth(0);
    let part = |read: &Read| matches!(read, Read::Part(name, ..) if *name == span);
    assert!(
        page.out.iter().any(|(read, _)| part(read)),
        "read once more"
    );
    elsewhere(&mut page);
    while !page.out.is_empty() {
        page.answer();
    }
    back(&mut page);
    while !page.out.is_empty() {
        page.answer();
    }
    let shown = page.page.read_with(page.cx, |p, _| {
        let view = p.view.as_ref().unwrap();
        (p.when, p.what.clone(), view.span_ready().unwrap().plays)
    });
    assert_eq!(shown, (when, what, 5));
    page.drain().unwrap();
}

impl Sweep<'_> {
    fn choose_lens(&mut self, lens: HistoryLens) {
        self.act(|p, cx| p.set_lens(lens, cx));
    }
}

#[gpui::test]
fn outdated_year_span_does_not_come_back_with_a_lens(cx: &mut gpui::TestAppContext) {
    let at = (HistoryWhen::Year(2016), HistoryWhat::All);
    let elsewhere = |page: &mut Sweep<'_>| page.choose_lens(HistoryLens::MostDays);
    let back = |page: &mut Sweep<'_>| page.choose_lens(HistoryLens::MostPlayed);
    leaves_an_outdated_span_and_returns(at, "year", elsewhere, back, cx);
}

#[gpui::test]
fn outdated_year_span_does_not_come_back_from_a_month(cx: &mut gpui::TestAppContext) {
    let at = (HistoryWhen::Year(2016), HistoryWhat::All);
    let elsewhere = |page: &mut Sweep<'_>| page.go(HistoryWhen::month(2016, 3).unwrap());
    let back = |page: &mut Sweep<'_>| page.go(HistoryWhen::Year(2016));
    leaves_an_outdated_span_and_returns(at, "year", elsewhere, back, cx);
}

#[gpui::test]
fn outdated_all_time_span_does_not_come_back_with_a_lens(cx: &mut gpui::TestAppContext) {
    let at = (HistoryWhen::AllTime, HistoryWhat::All);
    let elsewhere = |page: &mut Sweep<'_>| page.choose_lens(HistoryLens::MostDays);
    let back = |page: &mut Sweep<'_>| page.choose_lens(HistoryLens::MostPlayed);
    leaves_an_outdated_span_and_returns(at, "all", elsewhere, back, cx);
}

#[gpui::test]
fn outdated_all_time_span_does_not_come_back_from_a_year(cx: &mut gpui::TestAppContext) {
    let artist = artist_what("Alder", Some(0x11));
    for (what, span) in [(HistoryWhat::All, "all"), (artist, "subject")] {
        let at = (HistoryWhen::AllTime, what);
        let elsewhere = |page: &mut Sweep<'_>| page.go(HistoryWhen::Year(2016));
        let back = |page: &mut Sweep<'_>| page.go(HistoryWhen::AllTime);
        leaves_an_outdated_span_and_returns(at, span, elsewhere, back, cx);
    }
}

#[gpui::test]
fn all_time_span_from_before_a_failed_read_does_not_come_back(cx: &mut gpui::TestAppContext) {
    let mut page = open_page(
        real_days(&[(0..3).collect()]),
        Rng::new(1),
        false,
        false,
        cx,
    );
    page.go(HistoryWhen::AllTime);
    page.drain().unwrap();
    page.song_ends();
    page.announce();
    page.answer_all_but("all");
    page.fail_nth(0);
    // Both lenses are read while only the old span is there to show.
    for lens in [HistoryLens::MostDays, HistoryLens::MostPlayed] {
        page.choose_lens(lens);
        while !page.out.is_empty() {
            page.answer();
        }
    }
    page.leave_and_return();
    page.drain().unwrap();
    page.choose_lens(HistoryLens::MostDays);
    page.drain().unwrap();
}

#[gpui::test]
fn part_the_hub_does_not_answer_holds_back_no_other(cx: &mut gpui::TestAppContext) {
    let library = real_days(&[(0..4).collect()]);
    let mut page = open_page(library, Rng::new(1), false, false, cx);
    page.drain().unwrap();
    page.song_ends();
    page.announce();
    page.answer_all_but("all");
    for _ in 0..49 {
        page.song_ends();
        page.announce();
        page.answer_all_but("all");
    }
    assert_eq!(page.shown().len(), 54);
    // Nor does the year's span hold back a level that draws from it.
    page.go(HistoryWhen::Year(2016));
    page.answer_all_but("all");
    page.drain().unwrap();
    for _ in 0..2 {
        page.song_ends();
        page.announce();
        page.answer_all_but("year");
    }
    let songs = page.page.read_with(page.cx, |p, _| {
        let view = p.view.as_ref().unwrap();
        view.songs.ready().unwrap().total
    });
    assert_eq!(songs, 56);
    page.drain().unwrap();
}

#[gpui::test]
fn change_waiting_for_reads_the_reader_leaves_is_shown(cx: &mut gpui::TestAppContext) {
    let mut page = open_page(twenty_days_and_today(), Rng::new(1), false, false, cx);
    page.drain().unwrap();
    page.act(|p, cx| p.retry_feed_edge(FeedDir::Older, cx));
    assert!(page.feed(|feed, _| feed.older_read.is_reading()));
    page.song_ends();
    page.announce();
    // This day is loaded, so going there drops that read and asks for nothing.
    page.go(ymd(2016, 3, 20));
    page.drain().unwrap();
}

#[gpui::test]
fn play_looked_up_before_a_second_change_is_looked_up_again(cx: &mut gpui::TestAppContext) {
    let (mut page, play) = reading_inside_a_gap(false, cx);
    page.play_added_after(play);
    page.announce();
    // The two reads that find the play, then a session one play longer.
    page.answer_refresh();
    page.play_added_after(play);
    page.answer_refresh();
    while page.refreshing() {
        page.answer_refresh();
    }
    assert_eq!(page.on_screen(), Some(play));
    page.drain().unwrap();
    assert_eq!(page.on_screen(), Some(play));
}

#[gpui::test]
fn scroll_between_refresh_answers_is_kept(cx: &mut gpui::TestAppContext) {
    let (mut page, _) = reading_inside_a_gap(true, cx);
    page.displace();
    let elsewhere = page.shown()[4];
    page.read_at(elsewhere);
    page.drain().unwrap();
    assert_eq!(page.on_screen(), Some(elsewhere));
}

#[gpui::test]
fn scroll_there_and_back_between_refresh_answers_is_kept(cx: &mut gpui::TestAppContext) {
    let (mut page, _) = reading_inside_a_gap(true, cx);
    let displaced = page.displace();
    for by in [-300., 300.] {
        page.act(|p, cx| p.scroll.update(cx, |s, cx| s.jump(by, VIEWPORT, cx)));
    }
    page.moved();
    page.drain().unwrap();
    assert_ne!(page.on_screen(), Some(displaced));
}

#[gpui::test]
fn scroll_during_closing_lookup_is_kept(cx: &mut gpui::TestAppContext) {
    let (mut page, _) = reading_inside_a_gap(true, cx);
    page.displace();
    while !page.closing() {
        page.answer_refresh();
    }
    let elsewhere = page.shown()[4];
    page.read_at(elsewhere);
    page.drain().unwrap();
    assert_eq!(page.on_screen(), Some(elsewhere));
}

#[gpui::test]
fn scroll_during_closing_lookup_outlasts_another_song_ending(cx: &mut gpui::TestAppContext) {
    let (mut page, _) = reading_inside_a_gap(true, cx);
    page.displace();
    while !page.closing() {
        page.answer_refresh();
    }
    let elsewhere = page.shown()[4];
    page.read_at(elsewhere);
    page.song_ends();
    page.announce();
    page.drain().unwrap();
    assert_eq!(page.on_screen(), Some(elsewhere));
}

#[gpui::test]
fn second_song_ending_mid_refresh_still_returns_to_play(cx: &mut gpui::TestAppContext) {
    let (mut page, _) = reading_inside_a_gap(true, cx);
    let displaced = page.displace();
    page.song_ends();
    page.announce();
    page.drain().unwrap();
    assert_eq!(page.on_screen(), Some(displaced));
}

#[gpui::test]
fn clicking_loaded_day_mid_refresh_still_shows_new_play(cx: &mut gpui::TestAppContext) {
    let (mut page, _) = reading_inside_a_gap(true, cx);
    let added = page.song_ends();
    page.announce();
    assert!(page.refreshing());
    let day = ymd(2016, 3, 10);
    page.act(|p, cx| p.choose_when(day, cx));
    page.moved();
    while !page.out.is_empty() {
        page.answer();
    }
    assert!(page.shows(added), "without another library change");
    page.drain().unwrap();
    assert_eq!(page.page.read_with(page.cx, |p, _| p.when), day);
}

impl Sweep<'_> {
    /// A play the reader has on screen gets another title. Nothing else about it
    /// or its session changes.
    fn retitle(&mut self, play: PlayId) {
        let library = &mut self.hub.lock().unwrap().library;
        library.revision += 1;
        let mut plays = library.plays.iter_mut();
        plays.find(|p| p.play_id() == play).unwrap().retitled += 1;
        self.unannounced
            .push((LibraryChange::Metadata, library.revision));
    }

    fn title(&mut self, play: PlayId) -> Option<String> {
        self.feed(|feed, _| {
            let mut sessions = feed.pages.iter().flat_map(|p| &p.sessions);
            let found = sessions.find_map(|s| {
                let mut plays = s.session.plays.iter();
                plays.find(|p| p.play.play.play_id == play)
            });
            found?.play.play.track.title.clone()
        })
    }
}

#[gpui::test]
fn retitle_inside_an_opened_gap_is_shown_though_a_song_ends_meanwhile(
    cx: &mut gpui::TestAppContext,
) {
    let (mut page, play) = reading_inside_a_gap(false, cx);
    let before = page.title(play).unwrap();
    page.retitle(play);
    page.announce();
    // A new session today, so the one with the open gap is otherwise unchanged.
    page.after(|library| library.add(20 * 1440 + 1200, &mut Rng::new(1)));
    assert_ne!(page.title(play), Some(before));
    assert_eq!(page.on_screen(), Some(play));
}

#[gpui::test]
fn change_not_shown_when_the_tab_is_left_is_shown_on_return(cx: &mut gpui::TestAppContext) {
    // Heard while hidden, with nothing being read or an earlier change still
    // being, and heard just before, waiting for that one.
    for (reading, before_leaving) in [(false, false), (true, false), (true, true)] {
        let (mut page, play) = reading_inside_a_gap(false, cx);
        let before = page.title(play).unwrap();
        if reading {
            page.song_ends();
            page.announce();
        }
        if before_leaving {
            // The spans being read were counted before this one.
            page.song_ends();
            page.retitle(play);
            page.announce();
        }
        let visit = page.page.read_with(page.cx, |p, cx| p.visit(cx));
        page.act(|p, cx| p.seen(false, cx));
        if !before_leaving {
            page.retitle(play);
            page.announce();
        }
        while !page.out.is_empty() {
            page.answer();
        }
        page.return_to(&visit);
        page.drain().unwrap();
        assert_ne!(page.title(play), Some(before));
        assert_eq!(page.on_screen(), Some(play));
    }
}

#[gpui::test]
fn page_read_ahead_of_an_announcement_does_not_swallow_it(cx: &mut gpui::TestAppContext) {
    let mut page = open_page(twenty_days_and_today(), Rng::new(1), false, false, cx);
    page.drain().unwrap();
    let added = page.song_ends();
    page.act(|p, cx| p.retry_feed_edge(FeedDir::Older, cx));
    while !page.out.is_empty() {
        page.answer();
    }
    page.drain().unwrap();
    let counted = page.feed(|feed, _| {
        let last = feed.pages.back()?.sessions.last()?;
        last.session.play_count
    });
    assert_eq!(counted, Some(41), "{added:?} is counted");
}

#[gpui::test]
fn list_read_ahead_of_an_announcement_does_not_swallow_it(cx: &mut gpui::TestAppContext) {
    let levels = [
        HistoryWhen::AllTime,
        HistoryWhen::Year(2016),
        HistoryWhen::month(2016, 3).unwrap(),
    ];
    for when in levels {
        let mut page = open_page(twenty_days_and_today(), Rng::new(1), false, false, cx);
        page.go(when);
        page.drain().unwrap();
        page.song_ends();
        page.act(|p, cx| p.toggle_expand(ListKind::Songs, cx));
        while !page.out.is_empty() {
            page.answer();
        }
        assert!(page.matches_hub().is_err(), "only the songs are new yet");
        page.drain().unwrap();
    }
}

#[gpui::test]
fn change_heard_at_day_is_shown_back_at_month(cx: &mut gpui::TestAppContext) {
    let mut page = open_page(twenty_days_and_today(), Rng::new(1), false, false, cx);
    let day = page.when();
    let month = HistoryWhen::month(2016, 3).unwrap();
    page.go(month);
    page.drain().unwrap();
    page.go(day);
    page.song_ends();
    page.drain().unwrap();
    page.go(month);
    page.drain().unwrap();
}

#[gpui::test]
fn gap_opened_as_sessions_join_shows_no_play_twice(cx: &mut gpui::TestAppContext) {
    let mut library = twenty_days_and_today();
    library.plays.truncate(60);
    for (i, at) in (0..6).chain(20..26).enumerate() {
        library.plays.push(SimPlay {
            id: 100 + i as u16,
            at: 20 * 1440 + 600 + at * 3,
            matched: false,
            retitled: 0,
        });
    }
    library.next_id = 200;
    let mut page = open_page(library, Rng::new(1), false, false, cx);
    page.drain().unwrap();
    let first = play_id_of(100);
    page.hub
        .lock()
        .unwrap()
        .library
        .add(20 * 1440 + 640, &mut Rng::new(1));
    page.act(|p, cx| p.open_gap(first, GapTarget::After, cx));
    while !page.out.is_empty() {
        page.answer();
    }
    page.nothing_doubled().unwrap();
}

#[gpui::test]
fn older_hub_is_asked_nothing_and_finder_lets_go(cx: &mut gpui::TestAppContext) {
    let views = [
        (HistoryWhen::AllTime, HistoryWhat::All),
        (HistoryWhen::AllTime, song_what("Harbor", 0x33)),
        (HistoryWhen::Year(2016), artist_what("Alder", Some(0x11))),
        (HistoryWhen::month(2016, 3).unwrap(), HistoryWhat::All),
        (ymd(2016, 3, 21), HistoryWhat::All),
    ];
    for (when, what) in views {
        for search_sent in [false, true] {
            let mut page = open_page(twenty_days_and_today(), Rng::new(1), false, false, cx);
            page.act(|p, cx| p.choose_when(when, cx));
            let what = what.clone();
            page.act(|p, cx| p.choose_what(what, false, cx));
            // Leaves a refresh out at Day, and a search at every level.
            page.song_ends();
            page.announce();
            page.page.update_in(page.cx, |p, window, cx| {
                p.finder.open(window, cx);
                p.finder_typed("alder".to_owned(), window, cx);
            });
            if search_sent {
                page.cx.background_executor.advance_clock(SETTLE);
                page.cx.run_until_parked();
            }
            let typing = |page: &mut Sweep<'_>| {
                let view = page.page.clone();
                page.cx
                    .update(|window, cx| view.read(cx).typing(window, cx))
            };
            assert!(typing(&mut page));

            let older = descriptor_with_contract(ServerRole::Hub, 19, None);
            let (net, asked) = gated_hub(Vec::new(), Some(older));
            let idle = Arc::strong_count(&net.client);
            let net = Arc::new(net);
            let emit = |page: &mut Sweep<'_>, event: LinkEvent| {
                page.link.update(page.cx, |_, cx| cx.emit(event));
                page.cx.background_executor.advance_clock(SETTLE);
                page.cx.run_until_parked();
            };
            emit(&mut page, LinkEvent::Away);
            emit(&mut page, LinkEvent::Connected(Arc::clone(&net)));
            assert!(
                !typing(&mut page),
                "{when:?}: nothing hidden takes the keys"
            );
            let home = page.home.clone();
            page.page.update_in(page.cx, |p, window, cx| {
                assert!(!p.finder.is_open());
                let field = window.focused(cx);
                assert_eq!(field, Some(home), "{when:?}");
            });

            emit(&mut page, LinkEvent::Restated(Arc::clone(&net)));
            let change = LibraryEvent {
                library_revision: 99,
                catalog_revision: 1,
                changed: vec![LibraryChange::Stats],
            };
            emit(&mut page, LinkEvent::Server(Event::Library(change)));
            page.page.update(page.cx, |p, cx| {
                p.seen(false, cx);
                p.seen(true, cx);
                p.scroll.update(cx, |s, cx| s.jump(300., VIEWPORT, cx));
            });
            page.cx.run_until_parked();
            assert_eq!(*asked.lock().unwrap(), [], "{when:?}");
            assert_eq!(Arc::strong_count(&net.client), idle, "{when:?}");
        }
    }
}

#[gpui::test]
fn older_page_asked_for_before_the_first_session_split_hides_nothing(
    cx: &mut gpui::TestAppContext,
) {
    let mut library = twenty_days_and_today();
    library.plays.clear();
    for id in 0..210 {
        let (day, song) = (i64::from(id / 10), i64::from(id % 10));
        library.plays.push(SimPlay {
            id: id + 1,
            at: day * 1440 + 600 + song * 20,
            matched: false,
            retitled: 0,
        });
    }
    library.next_id = 300;
    let mut page = open_page(library, Rng::new(1), false, false, cx);
    page.drain().unwrap();
    let (first, loaded) = page.feed(|feed, _| {
        let sessions = feed.pages.iter().flat_map(|p| &p.sessions);
        (feed.pages[0].sessions[0].key, sessions.count())
    });
    // The first loaded session splits, and enough new ones end the last of the
    // refresh's answers between its halves.
    {
        let mut hub = page.hub.lock().unwrap();
        let library = &mut hub.library;
        let at = library.plays.iter().position(|p| p.play_id() == first);
        library.plays.remove(at.unwrap() + 5);
        let newer = SMALL.sessions - loaded % SMALL.sessions;
        for n in 1..=newer as i64 {
            library.add(20 * 1440 + 800 + n * 100, &mut Rng::new(1));
        }
        library.revision += 1;
        let revision = library.revision;
        page.unannounced.push((LibraryChange::Stats, revision));
    }
    page.announce();
    page.act(|p, cx| p.retry_feed_edge(FeedDir::Older, cx));
    assert!(page.feed(|feed, _| feed.older_read.is_reading()));
    while page.refreshing() {
        page.answer_refresh();
    }
    page.drain().unwrap();
}
