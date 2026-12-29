//! Fanart.tv as a [`PictureSource`]: asks its web service for the portraits and
//! the wide backgrounds of an artist, by their MusicBrainz ID and never by name.
//! See "Pictures" in docs/internals/plugins.md.
//!
//! What leaves the machine is that ID, a [`Key`], and a User-Agent that names
//! Ritornel and its version. Without a key there is no source to ask.

// Tests may unwrap and index. Everything else is held to the workspace's
// lints, which CI denies.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::disallowed_methods
    )
)]

mod key;

use std::cmp::Reverse;
use std::time::Duration;

use ritornel_source::client::{Client, Habits};
use ritornel_source::{
    BoxFuture, Description, Download, Error, PictureKey, PictureKind, PictureOffer, PictureOffers,
    PictureSource, Priority, SubjectKind,
};
use serde::Deserialize;
use serde_json::Value;

pub use crate::key::{
    CLIENT_KEY_FILE, CLIENT_KEY_VARIABLE, KEY_FILE, KEY_VARIABLE, Key, TOKEN_FILE,
};

/// Where the web service is.
const BASE_URL: &str = "https://webservice.fanart.tv/v3/";

/// Fanart.tv, which states no limit, and says when there were too many.
const DESCRIPTION: Description = Description {
    key: "fanarttv",
    name: "Fanart.tv",
    pace: Duration::from_secs(1),
    concurrency: 1,
    backoff: &[
        Duration::from_secs(10),
        Duration::from_secs(30),
        Duration::from_secs(60),
    ],
};

const HABITS: Habits = Habits {
    hosts: &["assets.fanart.tv"],
    busy_is_403: false,
    nothing_is_a_page: false,
    json_as_javascript: false,
};

const ARTIST: &str = "musicbrainz:artist";

/// The most a reply may hold. It has the pictures of every album too, and that of
/// an artist with hundreds takes less than a tenth.
const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;

/// Fanart.tv, asked on the caller's Tokio runtime.
#[derive(Debug)]
pub struct FanartTv {
    client: Client,
}

impl FanartTv {
    /// What it is, and the pace that it is asked at.
    pub const DESCRIPTION: &Description = &DESCRIPTION;

    /// Where its web service is.
    pub const BASE_URL: &str = BASE_URL;

    /// Builds the client. Nothing is sent.
    pub fn new(key: &Key) -> Result<Self, Error> {
        Self::with(Client::new(&DESCRIPTION, BASE_URL, None)?, key)
    }

    /// The same for a fake at a loopback address, with no pause but one it asks
    /// for. Any other address is refused.
    #[cfg(any(test, feature = "fake"))]
    pub fn on_loopback(url: &str, key: &Key) -> Result<Self, Error> {
        let description = Description {
            pace: Duration::ZERO,
            backoff: &[],
            ..DESCRIPTION
        };
        Self::with(Client::on_loopback(&description, url, None)?, key)
    }

    fn with(client: Client, key: &Key) -> Result<Self, Error> {
        let client = client.with(HABITS);
        let mut client = client.with_credential("api-key", key.project.expose())?;
        if let Some(personal) = &key.personal {
            client = client.with_credential("client-key", personal.expose())?;
        }
        Ok(Self { client })
    }

    async fn ask(&self, key: &PictureKey, priority: Priority) -> Result<Vec<PictureOffer>, Error> {
        let path = path(key).ok_or_else(|| {
            Error::source("Fanart.tv is asked only by an artist's MusicBrainz ID")
        })?;
        let reply = self
            .client
            .join(priority)
            .get(&path, MAX_REPLY_BYTES)
            .await?;
        if reply.status == 404 {
            return Ok(Vec::new());
        }
        read_pictures(&reply.body, key)
    }
}

/// Where the pictures of an artist are listed.
fn path(key: &PictureKey) -> Option<String> {
    let PictureKey::Id(id) = key else { return None };
    id.mbid_of(ARTIST).map(|id| format!("music/{id}"))
}

/// The parts of a reply that are read. It leaves out a kind that it has none of.
#[derive(Deserialize)]
struct Reply {
    /// `error` when it fails, and what went wrong.
    #[serde(default)]
    status: Value,
    #[serde(default, alias = "error message")]
    error: Value,
    #[serde(default)]
    artistthumb: Vec<Picture>,
    #[serde(default)]
    artistbackground: Vec<Picture>,
}

#[derive(Deserialize)]
struct Picture {
    /// A number, mostly as text.
    #[serde(default)]
    id: Value,
    #[serde(default)]
    url: Option<String>,
    /// How many people like it, mostly as text.
    #[serde(default)]
    likes: Value,
}

/// Reads the pictures in a reply, the most liked of each kind first and otherwise
/// in Fanart.tv's order. It uses no network and no clock.
fn read_pictures(body: &str, key: &PictureKey) -> Result<Vec<PictureOffer>, Error> {
    let unexpected = |problem: &str| {
        Error::unreadable(format!("Fanart.tv's reply is not as expected: {problem}"))
    };
    // Serde would read a list as an artist without pictures.
    if !body.trim_start().starts_with('{') {
        return Err(unexpected("no object"));
    }
    // Only where it went wrong: serde's own message quotes the reply.
    let reply: Reply = serde_json::from_str(body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        unexpected(&format!("line {line}, column {column}"))
    })?;
    if reply.status == "error" || !reply.error.is_null() {
        let said = text(&reply.error).to_ascii_lowercase();
        return Err(if said.contains("api key") || said.contains("api_key") {
            Error::denied("Fanart.tv refuses the key")
        } else {
            Error::source("Fanart.tv could not answer: ask again later")
        });
    }
    let mut offers = Vec::new();
    for (kind, name, mut pictures) in [
        (
            PictureKind::ArtistPortrait,
            "artistthumb",
            reply.artistthumb,
        ),
        (
            PictureKind::ArtistHeader,
            "artistbackground",
            reply.artistbackground,
        ),
    ] {
        pictures.sort_by_key(|picture| Reverse(picture.likes()));
        offers.extend(pictures.into_iter().filter_map(|picture| {
            let id = text(&picture.id);
            let address = picture
                .url
                .filter(|url| !url.is_empty() && !id.is_empty())?;
            Some(PictureOffer {
                kind,
                found_by: key.clone(),
                reference: format!("{name}/{id}"),
                address,
                size: None,
                credit: None,
            })
        }));
    }
    Ok(offers)
}

impl Picture {
    /// None for what is no number, and the most there can be for one too large.
    fn likes(&self) -> u64 {
        let likes = text(&self.likes).trim().parse::<f64>();
        likes.map_or(0, |likes| likes as u64)
    }
}

/// A number as text, whichever of the two it is in a reply.
fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

impl PictureSource for FanartTv {
    fn gate(&self) -> Option<&ritornel_source::client::Gate> {
        Some(self.client.gate())
    }

    fn description(&self) -> &Description {
        &DESCRIPTION
    }

    fn takes(&self, key: &PictureKey) -> bool {
        path(key).is_some()
    }

    fn offers<'a>(
        &'a self,
        key: &'a PictureKey,
        _expected: SubjectKind,
        priority: Priority,
    ) -> BoxFuture<'a, Result<PictureOffers, Error>> {
        self.client.operation(async move {
            Ok(PictureOffers::from_offers(self.ask(key, priority).await?))
        })
    }

    fn download<'a>(
        &'a self,
        offer: &'a PictureOffer,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<Download>, Error>> {
        self.client
            .operation(async move { self.client.join(priority).picture(&offer.address).await })
    }

    fn stop(&self) {
        self.client.stop();
    }
}

#[cfg(test)]
mod tests;
