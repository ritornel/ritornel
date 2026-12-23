//! A fake MusicBrainz on a loopback socket, for tests: recorded replies to
//! disc and release lookups, by ID, and what it was asked. A disc or
//! release it has no reply for is not found.

use std::sync::mpsc::SyncSender;

use ritornel_source::fake::Fake;
pub use ritornel_source::fake::Seen;

/// A fake MusicBrainz. Its thread serves until the test process ends.
#[derive(Debug)]
pub struct FakeMusicBrainz(Fake);

const JSON: [(&str, &str); 1] = [("Content-Type", "application/json")];

fn page_key(id: &str, offset: usize) -> String {
    format!("{id} at {offset}")
}

/// The keys of a lookup's path: its ID and offset, then its ID alone.
fn keys(path: &str) -> Vec<String> {
    let id = path
        .strip_prefix("discid/")
        .or_else(|| path.strip_prefix("release/"));
    let Some(id) = id else { return Vec::new() };
    let (id, query) = id.split_once('?').unwrap_or((id, ""));
    let offset = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("offset=")?.parse().ok());
    vec![page_key(id, offset.unwrap_or(0)), id.to_owned()]
}

impl FakeMusicBrainz {
    /// Starts serving, with no replies yet.
    pub fn start() -> Self {
        Self(Fake::start("/ws/2/", keys))
    }

    /// The root to point a client at.
    pub fn base_url(&self) -> String {
        self.0.base_url()
    }

    /// Answers a lookup of `id` with this status and JSON body from now on.
    pub fn reply(&self, id: &str, status: u16, body: &str) {
        self.0.reply(id.to_owned(), status, &JSON, body);
    }

    /// Answers a lookup of `id` with this status, content type and body from
    /// now on.
    pub fn reply_as(&self, id: &str, status: u16, content_type: &str, body: &str) {
        let headers = [("Content-Type", content_type)];
        self.0.reply(id.to_owned(), status, &headers, body);
    }

    /// Answers a lookup of `id` at `offset` with this status and JSON body
    /// from now on.
    pub fn reply_page(&self, id: &str, offset: usize, status: u16, body: &str) {
        self.reply_page_with(id, offset, status, &JSON, body);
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
        self.0.reply(page_key(id, offset), status, headers, body);
    }

    /// Refuses the next lookup of `id` at `offset` with this status and these
    /// headers.
    pub fn refuse_once(&self, id: &str, offset: usize, status: u16, headers: &[(&str, &str)]) {
        self.0.refuse_once(page_key(id, offset), status, headers);
    }

    /// Holds the next reply about `id` back until what this returns is
    /// dropped. The request is seen all the same.
    pub fn hold(&self, id: &str) -> SyncSender<()> {
        self.0.hold(id)
    }

    /// Every request answered so far, in order.
    pub fn seen(&self) -> Vec<Seen> {
        self.0.seen()
    }
}
