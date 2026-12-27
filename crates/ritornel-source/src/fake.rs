//! A fake web service on a loopback socket, for tests: recorded replies,
//! and what it was asked.
//!
//! It is small on purpose: one request a connection. What it has no reply
//! for is not found.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "test code, which serves on threads of its own"
)]

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// One request the fake answered. `Debug` does not show what may be a credential.
#[derive(Clone, PartialEq, Eq)]
pub struct Seen {
    /// The path and query.
    pub path: String,
    /// The User-Agent it came with.
    pub user_agent: String,
    /// The Authorization it came with, or empty.
    pub authorization: String,
    /// The Accept-Encoding it came with, or empty.
    pub accept_encoding: String,
    /// Every header it came with, by its name in lower case.
    headers: Vec<(String, String)>,
}

impl Seen {
    /// What it came with in the header of this name, in lower case.
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut headers = self.headers.iter();
        headers.find_map(|(of, value)| (of == name).then_some(value.as_str()))
    }
}

impl fmt::Debug for Seen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Seen")
            .field("path", &self.path)
            .field("user_agent", &self.user_agent)
            .finish_non_exhaustive()
    }
}

/// A reply to give: its status, its header lines and its body.
#[derive(Clone)]
struct Recorded {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

#[derive(Default)]
struct State {
    replies: HashMap<String, Recorded>,
    /// Those to give first, once each.
    once: HashMap<String, VecDeque<Recorded>>,
    /// Keys whose next reply waits for the other end to be dropped.
    held: HashMap<String, Receiver<()>>,
    /// Keys whose next reply never has its body, and ends when the other end
    /// is dropped.
    cut: HashMap<String, Receiver<()>>,
    seen: Vec<Seen>,
}

/// A fake service. Its thread serves until the test process ends. `Debug`
/// shows its address, and nothing that it was sent.
pub struct Fake {
    addr: SocketAddr,
    root: &'static str,
    state: Arc<Mutex<State>>,
}

impl fmt::Debug for Fake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Fake").field(&self.base_url()).finish()
    }
}

impl Fake {
    /// Starts serving, with no replies yet. `root` is the path its base
    /// address has, such as `/ws/2/`. `keys` gives the keys that a path
    /// below it goes by, the first with a reply winning.
    pub fn start(root: &'static str, keys: fn(&str) -> Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let serving = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = Arc::clone(&serving);
                std::thread::spawn(move || answer(stream, root, keys, &state));
            }
        });
        Self { addr, root, state }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// The address to point a client at.
    pub fn base_url(&self) -> String {
        format!("http://{}{}", self.addr, self.root)
    }

    /// Answers what goes by `key` with this status, these headers and this
    /// body from now on.
    pub fn reply(
        &self,
        key: String,
        status: u16,
        headers: &[(&str, &str)],
        body: impl AsRef<[u8]>,
    ) {
        let reply = recorded(status, headers, body.as_ref());
        self.state().replies.insert(key, reply);
    }

    /// Answers the next request for what goes by `key` with this status and
    /// these headers, before any that follow and [`reply`](Self::reply).
    pub fn refuse_once(&self, key: String, status: u16, headers: &[(&str, &str)]) {
        let reply = recorded(status, headers, b"slow down");
        self.state().once.entry(key).or_default().push_back(reply);
    }

    /// Holds the next reply to what goes by `key` back until what this
    /// returns is dropped. The request is seen all the same.
    pub fn hold(&self, key: &str) -> SyncSender<()> {
        let (release, held) = sync_channel(0);
        self.state().held.insert(key.to_owned(), held);
        release
    }

    /// Sends the next reply to what goes by `key` without its body. The
    /// connection ends once what this returns is dropped.
    pub fn cut(&self, key: &str) -> SyncSender<()> {
        let (release, cut) = sync_channel(0);
        self.state().cut.insert(key.to_owned(), cut);
        release
    }

    /// Every request answered so far, in order.
    pub fn seen(&self) -> Vec<Seen> {
        self.state().seen.clone()
    }
}

fn recorded(status: u16, headers: &[(&str, &str)], body: &[u8]) -> Recorded {
    let headers = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"));
    Recorded {
        status,
        headers: headers.collect(),
        body: body.to_owned(),
    }
}

fn answer(stream: TcpStream, root: &str, keys: fn(&str) -> Vec<String>, state: &Mutex<State>) {
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    let Some(Ok(first)) = lines.next() else {
        return;
    };
    let path = first.split_whitespace().nth(1).unwrap_or_default();
    let mut seen = Seen {
        path: path.to_owned(),
        user_agent: String::new(),
        authorization: String::new(),
        accept_encoding: String::new(),
        headers: Vec::new(),
    };
    for line in lines.map_while(Result::ok) {
        let Some((name, value)) = line.split_once(':') else {
            break;
        };
        let (name, value) = (name.to_ascii_lowercase(), value.trim().to_owned());
        match name.as_str() {
            "user-agent" => seen.user_agent.clone_from(&value),
            "authorization" => seen.authorization.clone_from(&value),
            "accept-encoding" => seen.accept_encoding.clone_from(&value),
            _ => {}
        }
        seen.headers.push((name, value));
    }
    let keys = path.strip_prefix(root).map(keys).unwrap_or_default();
    let (reply, held, cut) = {
        let mut state = state.lock().unwrap();
        state.seen.push(seen);
        let once = keys
            .iter()
            .find_map(|key| state.once.get_mut(key)?.pop_front());
        let reply = once.or_else(|| keys.iter().find_map(|key| state.replies.get(key)).cloned());
        let held = keys.iter().find_map(|key| state.held.remove(key));
        let cut = keys.iter().find_map(|key| state.cut.remove(key));
        (reply, held, cut)
    };
    if let Some(held) = held {
        let _ = held.recv();
    }
    let Recorded {
        status,
        headers,
        body,
    } = reply.unwrap_or_else(|| Recorded {
        status: 404,
        headers: "Content-Type: application/json\r\n".to_owned(),
        body: br#"{"error":"Not Found"}"#.to_vec(),
    });
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if let Some(cut) = cut {
        let _ = cut.recv();
        return;
    }
    let _ = stream.write_all(&body);
}

/// Runs the other tasks until `done`, with the clock standing still. A
/// paused clock moves by itself once every task waits, and would run out a
/// request's timeout while the fake is still answering, so a test with one
/// waits for the network only here.
pub async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "never {what}");
        tokio::task::yield_now().await;
    }
}
