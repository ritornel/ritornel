//! A fake Discogs on a loopback socket, for tests: recorded replies about
//! releases, masters' editions and artists, and what it was asked. What it has no
//! reply for is not found.

use std::sync::mpsc::SyncSender;

use ritornel_source::fake::Fake;
pub use ritornel_source::fake::Seen;

/// A fake Discogs. Its thread serves until the test process ends.
#[derive(Debug)]
pub struct FakeDiscogs(Fake);

const JSON: [(&str, &str); 1] = [("Content-Type", "application/json")];

fn versions(master: u64, page: usize) -> String {
    format!("masters/{master}/versions?page={page}&per_page=100")
}

impl FakeDiscogs {
    /// Starts serving, with no replies yet.
    pub fn start() -> Self {
        Self(Fake::start("/", |path| vec![path.to_owned()]))
    }

    /// The root to point a client at.
    pub fn base_url(&self) -> String {
        self.0.base_url()
    }

    /// Answers a request for a release with this body from now on.
    pub fn release(&self, id: u64, body: &str) {
        self.0.reply(format!("releases/{id}"), 200, &JSON, body);
    }

    /// Answers a request for a release with this status and a body called this
    /// type from now on.
    pub fn release_as(&self, id: u64, status: u16, media_type: &str, body: &str) {
        let headers = [("Content-Type", media_type)];
        self.0
            .reply(format!("releases/{id}"), status, &headers, body);
    }

    /// Answers a request for an artist with this status and body from now on.
    pub fn artist(&self, id: u64, status: u16, body: &str) {
        self.0.reply(format!("artists/{id}"), status, &JSON, body);
    }

    /// Has this at a path of its own from now on, such as a picture.
    pub fn file(&self, path: &str, status: u16, body: &[u8]) {
        self.0.reply(path.to_owned(), status, &[], body);
    }

    /// Answers a request for a page of a master's editions with this body
    /// from now on.
    pub fn versions(&self, master: u64, page: usize, body: &str) {
        self.0.reply(versions(master, page), 200, &JSON, body);
    }

    /// Has no such master from now on.
    pub fn no_versions(&self, master: u64) {
        self.0
            .reply(versions(master, 1), 404, &JSON, r#"{"message":"No."}"#);
    }

    /// Holds the next reply with a page of a master's editions back until what
    /// this returns is dropped. The request is seen all the same.
    pub fn hold_versions(&self, master: u64, page: usize) -> SyncSender<()> {
        self.0.hold(&versions(master, page))
    }

    /// Answers a request for a release with this status and these headers
    /// from now on.
    pub fn refuse(&self, id: u64, status: u16, headers: &[(&str, &str)]) {
        let key = format!("releases/{id}");
        self.0.reply(key, status, headers, r#"{"message":"No."}"#);
    }

    /// Refuses the next request for a page of a master's editions with this
    /// status and these headers.
    pub fn refuse_versions_once(
        &self,
        master: u64,
        page: usize,
        status: u16,
        headers: &[(&str, &str)],
    ) {
        self.0.refuse_once(versions(master, page), status, headers);
    }

    /// Holds the next reply about a release back until what this returns is
    /// dropped. The request is seen all the same.
    pub fn hold(&self, id: u64) -> SyncSender<()> {
        self.0.hold(&format!("releases/{id}"))
    }

    /// Every request answered so far, in order.
    pub fn seen(&self) -> Vec<Seen> {
        self.0.seen()
    }
}
