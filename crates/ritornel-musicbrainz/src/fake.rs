//! A fake MusicBrainz on a loopback socket, for tests: recorded replies to
//! disc and release lookups, by ID, and what it was asked.
//!
//! It is small on purpose: one request a connection, and only those
//! lookups. A disc or release it has no reply for is not found.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};

/// One request the fake answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    /// The path and query.
    pub path: String,
    /// The User-Agent it came with.
    pub user_agent: String,
}

/// A reply to give: its status, its header lines and its body.
#[derive(Debug, Clone)]
struct Recorded {
    status: u16,
    headers: String,
    body: String,
}

impl Recorded {
    fn new(status: u16, headers: &[(&str, &str)], body: &str) -> Self {
        Self {
            status,
            headers: headers
                .iter()
                .map(|(name, value)| format!("{name}: {value}\r\n"))
                .collect(),
            body: body.to_owned(),
        }
    }
}

#[derive(Debug, Default)]
struct State {
    /// The default reply about each ID.
    replies: HashMap<String, Recorded>,
    /// Offset-specific replies, consulted before `replies`.
    pages: HashMap<(String, usize), Recorded>,
    /// IDs whose next reply waits for the other end to be dropped.
    held: HashMap<String, Receiver<()>>,
    seen: Vec<Seen>,
}

/// A fake MusicBrainz. Its thread serves until the test process ends.
#[derive(Debug)]
pub struct FakeMusicBrainz {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FakeMusicBrainz {
    /// Starts serving, with no replies yet.
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let serving = Arc::clone(&state);
        std::thread::Builder::new()
            .name("fake-musicbrainz".to_owned())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    let state = Arc::clone(&serving);
                    std::thread::spawn(move || answer(stream, &state));
                }
            })
            .unwrap();
        Self { addr, state }
    }

    /// The root to point a client at.
    pub fn base_url(&self) -> String {
        format!("http://{}/ws/2/", self.addr)
    }

    /// Answers a lookup of `id` with this status and JSON body from now on.
    pub fn reply(&self, id: &str, status: u16, body: &str) {
        self.reply_as(id, status, "application/json", body);
    }

    /// Answers a lookup of `id` with this status, content type and body from
    /// now on.
    pub fn reply_as(&self, id: &str, status: u16, content_type: &str, body: &str) {
        lock(&self.state).replies.insert(
            id.to_owned(),
            Recorded::new(status, &[("Content-Type", content_type)], body),
        );
    }

    /// Answers a lookup of `disc_id` at `offset` with this status and JSON
    /// body from now on.
    pub fn reply_page(&self, disc_id: &str, offset: usize, status: u16, body: &str) {
        let json = [("Content-Type", "application/json")];
        self.reply_page_with(disc_id, offset, status, &json, body);
    }

    /// Answers a lookup of `id` at `offset` with this status, these headers
    /// and this body from now on. A release has only an offset of 0.
    pub fn reply_page_with(
        &self,
        id: &str,
        offset: usize,
        status: u16,
        headers: &[(&str, &str)],
        body: &str,
    ) {
        lock(&self.state).pages.insert(
            (id.to_owned(), offset),
            Recorded::new(status, headers, body),
        );
    }

    /// Holds the next reply about `id` back until what this returns is
    /// dropped. The request is seen all the same.
    pub fn hold(&self, id: &str) -> SyncSender<()> {
        let (release, held) = sync_channel(0);
        lock(&self.state).held.insert(id.to_owned(), held);
        release
    }

    /// Every request answered so far, in order.
    pub fn seen(&self) -> Vec<Seen> {
        lock(&self.state).seen.clone()
    }
}

fn answer(stream: TcpStream, state: &Mutex<State>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() {
        return;
    }
    let path = first
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let mut user_agent = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("user-agent")
        {
            user_agent = value.trim().to_owned();
        }
    }
    let asked = path
        .strip_prefix("/ws/2/discid/")
        .or_else(|| path.strip_prefix("/ws/2/release/"));
    let (id, offset) = match asked {
        Some(rest) => match rest.split_once('?') {
            Some((id, query)) => {
                let offset = query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("offset="))
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(0);
                (id, offset)
            }
            None => (rest, 0),
        },
        None => ("", 0),
    };
    let (reply, held) = {
        let mut state = lock(state);
        state.seen.push(Seen {
            path: path.clone(),
            user_agent,
        });
        let reply = state
            .pages
            .get(&(id.to_owned(), offset))
            .or_else(|| state.replies.get(id))
            .cloned()
            .unwrap_or_else(|| {
                let json = [("Content-Type", "application/json")];
                Recorded::new(404, &json, r#"{"error":"Not Found"}"#)
            });
        (reply, state.held.remove(id))
    };
    if let Some(held) = held {
        let _ = held.recv();
    }
    let Recorded {
        status,
        headers,
        body,
    } = reply;
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}
