//! A fake MusicBrainz on a loopback socket, for tests: recorded replies to
//! disc, release, album and artist lookups by ID, searches by name and what it
//! was asked. Without a reply, a lookup finds no such ID and a search finds nothing.

use std::collections::BTreeMap;
use std::sync::mpsc::SyncSender;

use ritornel_source::fake::Fake;
pub use ritornel_source::fake::Seen;
use serde_json::{Value, json};

use crate::{RELEASE_INCLUDES, RIP_RELEASE_INCLUDES};

/// A fake MusicBrainz. Its thread serves until the test process ends.
#[derive(Debug)]
pub struct FakeMusicBrainz(Fake);

const JSON: [(&str, &str); 1] = [("Content-Type", "application/json")];

fn page_key(id: &str, offset: usize) -> String {
    format!("{id} at {offset}")
}

/// The key of a release lookup that asks for all that the reader needs.
fn whole_key(id: &str) -> String {
    format!("{id} whole")
}

/// The key of a search, whatever for.
const SEARCH: &str = "search";

/// The key of a request for the releases of this release group, at any offset.
fn album_key(id: &str) -> String {
    format!("{id} editions")
}

/// The key of a rip release-details lookup.
fn details_key(id: &str) -> String {
    format!("{id} details")
}

/// The keys of a request's path: for a lookup, that of a release asked for
/// whole or rip details, its ID and offset, then its ID alone.
fn keys(path: &str) -> Vec<String> {
    if let Some(query) = path.strip_prefix("release?") {
        let pairs = query.split('&').filter_map(|pair| pair.split_once('='));
        let pairs: BTreeMap<_, _> = pairs.collect();
        if pairs.contains_key("query") {
            return vec![SEARCH.to_owned()];
        }
        let Some(album) = pairs.get("release-group").map(|id| album_key(id)) else {
            return Vec::new();
        };
        let offset = pairs.get("offset").and_then(|offset| offset.parse().ok());
        return vec![page_key(&album, offset.unwrap_or(0)), album];
    }
    let id = path
        .strip_prefix("discid/")
        .or_else(|| path.strip_prefix("release/"))
        .or_else(|| path.strip_prefix("artist/"));
    let Some(id) = id else { return Vec::new() };
    let (id, query) = id.split_once('?').unwrap_or((id, ""));
    let value = |name: &str| {
        let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
        pairs.find_map(|(key, value)| (key == name).then_some(value))
    };
    let offset = value("offset").and_then(|offset| offset.parse().ok());
    let included: Vec<_> = value("inc").unwrap_or_default().split('+').collect();
    let mut needed = RELEASE_INCLUDES.split('+');
    let whole = needed.all(|inclusion| included.contains(&inclusion));
    let mut rip_needed = RIP_RELEASE_INCLUDES.split('+');
    let details = rip_needed.all(|inclusion| included.contains(&inclusion));
    let mut keys = vec![page_key(id, offset.unwrap_or(0)), id.to_owned()];
    if details {
        keys.insert(0, details_key(id));
    }
    if whole {
        keys.insert(0, whole_key(id));
    }
    keys
}

impl FakeMusicBrainz {
    /// Starts serving, with no replies yet.
    pub fn start() -> Self {
        let fake = Self(Fake::start("/ws/2/", keys));
        fake.search(&json!({"releases": [], "count": 0, "offset": 0}));
        fake
    }

    /// Answers every search with this from now on.
    pub fn search(&self, found: &Value) {
        self.reply(SEARCH, 200, &found.to_string());
    }

    /// Refuses the next search with this status and these headers.
    pub fn refuse_search(&self, status: u16, headers: &[(&str, &str)]) {
        self.0.refuse_once(SEARCH.to_owned(), status, headers);
    }

    /// Answers a request for the releases of the release group `id` with this
    /// from now on.
    pub fn album(&self, id: &str, releases: &Value) {
        self.reply(&album_key(id), 200, &releases.to_string());
    }

    /// Answers such a request at `offset` with this from now on.
    pub fn album_page(&self, id: &str, offset: u32, releases: &Value) {
        let key = page_key(&album_key(id), offset as usize);
        self.reply(&key, 200, &releases.to_string());
    }

    /// The root to point a client at.
    pub fn base_url(&self) -> String {
        self.0.base_url()
    }

    /// Answers a lookup of `id` with this status and JSON body from now on.
    pub fn reply(&self, id: &str, status: u16, body: &str) {
        self.0.reply(id.to_owned(), status, &JSON, body);
    }

    /// Answers a lookup of `id` with this release from now on, if all that the
    /// reader needs is asked for, and otherwise with little more than its
    /// title, as MusicBrainz does.
    pub fn release(&self, id: &str, release: &Value) {
        let bare = json!({"id": id, "title": release["title"], "disambiguation": ""});
        self.0.reply(whole_key(id), 200, &JSON, release.to_string());
        self.reply(id, 200, &bare.to_string());
    }

    /// Answers a rip release-details lookup of `id` with this release from now
    /// on.
    pub fn release_details(&self, id: &str, release: &Value) {
        self.0
            .reply(details_key(id), 200, &JSON, release.to_string());
    }

    /// Refuses every lookup of a release with this status from now on. With 404
    /// it is not there.
    pub fn refuse(&self, id: &str, status: u16) {
        let error = match status {
            404 => r#"{"error":"Not Found"}"#,
            _ => r#"{"error":"No."}"#,
        };
        self.0.reply(whole_key(id), status, &JSON, error);
    }

    /// Sends a lookup of the release `from` on to the one it was merged into
    /// from now on. The query goes with it, as at MusicBrainz.
    pub fn merge(&self, from: &str, into: &str) {
        let to = format!("/ws/2/release/{into}?fmt=json");
        let whole = format!("{to}&inc={RELEASE_INCLUDES}");
        for (key, to) in [(whole_key(from), whole), (from.to_owned(), to)] {
            self.0.reply(key, 301, &[("Location", to.as_str())], "");
        }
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
