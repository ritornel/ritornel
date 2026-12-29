//! iTunes as a [`PictureSource`]: asks Apple's search service for an album's
//! covers, by the barcode of a release or by the album's artist and title. See
//! "Pictures" in docs/internals/plugins.md.
//!
//! What leaves the machine is that barcode or those names, and a User-Agent that
//! names Ritornel and its version. It takes no key.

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

mod names;

use std::time::Duration;

use ritornel_source::client::{Client, Habits, Switch};
use ritornel_source::{
    BoxFuture, Description, Download, Error, PictureKey, PictureKind, PictureOffer, PictureOffers,
    PictureSource, Priority, SubjectKind,
};
use serde::Deserialize;
use url::form_urlencoded::Serializer;

use crate::names::{same_artist, same_title, same_title_of_any_format};

/// Where the search service is.
const BASE_URL: &str = "https://itunes.apple.com/";

/// Apple's search service, and a little under the 20 requests a minute that it
/// says it takes (<https://performance-partners.apple.com/search-api>). It does
/// not say how long it wants to be left alone.
const DESCRIPTION: Description = Description {
    key: "itunes",
    name: "iTunes",
    pace: Duration::from_millis(3_200),
    concurrency: 1,
    backoff: &[
        Duration::from_secs(30),
        Duration::from_secs(60),
        Duration::from_secs(120),
    ],
};

const HABITS: Habits = Habits {
    hosts: &["mzstatic.com"],
    busy_is_403: true,
    nothing_is_a_page: false,
    json_as_javascript: true,
};

/// The most a reply may hold: that of 50 albums takes less than a tenth.
const MAX_REPLY_BYTES: usize = 1024 * 1024;

/// iTunes, asked on the caller's Tokio runtime.
#[derive(Debug)]
pub struct ITunes {
    client: Client,
    by_names: Switch,
}

impl ITunes {
    /// What it is, and the pace that it is asked at.
    pub const DESCRIPTION: &Description = &DESCRIPTION;

    /// Where its search service is.
    pub const BASE_URL: &str = BASE_URL;

    /// Builds the client. Nothing is sent. Without `by_names` it is asked by
    /// barcode alone, and no name ever leaves the machine.
    pub fn new(by_names: bool) -> Result<Self, Error> {
        let client = Client::new(&DESCRIPTION, BASE_URL, None)?.with(HABITS);
        Ok(Self {
            client,
            by_names: Switch::new(by_names),
        })
    }

    /// The same for a fake at a loopback address, with no pause but one it asks
    /// for. Any other address is refused.
    #[cfg(any(test, feature = "fake"))]
    pub fn on_loopback(url: &str, by_names: bool) -> Result<Self, Error> {
        let description = Description {
            pace: Duration::ZERO,
            backoff: &[],
            ..DESCRIPTION
        };
        let client = Client::on_loopback(&description, url, None)?.with(HABITS);
        Ok(Self {
            client,
            by_names: Switch::new(by_names),
        })
    }

    /// Has it asked by names too from now on, or no more. A search that is queued or to be
    /// sent again is then broken off, and one by a barcode goes on.
    pub fn search_by_names(&self, by_names: bool) {
        self.by_names.set(by_names);
    }

    /// The request that a key makes, if iTunes can be asked by it.
    fn path(key: &PictureKey) -> Option<String> {
        let mut query = Serializer::new(String::new());
        let service = match key {
            PictureKey::Barcode { barcode, .. } => {
                query.append_pair("upc", &upc(barcode)?);
                "lookup"
            }
            PictureKey::Names { artist, title } => {
                let (artist, title) = (artist.trim(), title.trim());
                if artist.is_empty() || title.is_empty() {
                    return None;
                }
                query.append_pair("term", &format!("{artist} {title}"));
                // As many as it gives unasked.
                query.append_pair("limit", "50");
                "search"
            }
            PictureKey::Id(_) => return None,
        };
        query.append_pair("entity", "album");
        Some(format!("{service}?{}", query.finish()))
    }

    async fn ask(&self, key: &PictureKey, priority: Priority) -> Result<Vec<PictureOffer>, Error> {
        let path = Self::path(key).ok_or_else(|| {
            Error::source("iTunes is asked here only by a barcode, or by an artist and a title")
        })?;
        let mut lookup = self.client.join(priority);
        // Which ends one at once where none are to be sent any more.
        if matches!(key, PictureKey::Names { .. }) {
            lookup = lookup.only_while(&self.by_names);
        }
        let reply = lookup.get(&path, MAX_REPLY_BYTES).await?;
        if reply.status != 200 {
            return Err(Error::source(format!("iTunes failed ({})", reply.status)));
        }
        read_covers(&reply.body, key)
    }
}

/// A barcode as Apple has it: twelve digits, or thirteen that do not start with
/// a 0, which would be the same number with one more. None for anything else.
fn upc(barcode: &str) -> Option<String> {
    let mut digits: String = barcode
        .chars()
        .filter(|char| !matches!(char, ' ' | '-'))
        .collect();
    if digits.len() == 13 && digits.starts_with('0') {
        digits.remove(0);
    }
    let is_one = matches!(digits.len(), 12 | 13) && digits.bytes().all(|of| of.is_ascii_digit());
    is_one.then_some(digits)
}

/// The parts of a reply that are read.
#[derive(Deserialize)]
struct Reply {
    results: Vec<Found>,
}

/// It answers with other things than it was asked for, such as videos.
#[derive(Deserialize)]
#[serde(tag = "wrapperType", rename_all = "lowercase")]
enum Found {
    Collection(Album),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Album {
    collection_id: u64,
    artist_name: String,
    collection_name: String,
    /// Left out of an album without a cover.
    artwork_url100: Option<String>,
}

/// Reads the covers of those albums in a reply that this key may have been for,
/// in Apple's order, but in a search those that are of another format last: a single
/// often has the title of its album. It uses no network and no clock.
fn read_covers(body: &str, key: &PictureKey) -> Result<Vec<PictureOffer>, Error> {
    // Only where it went wrong: serde's own message quotes the reply.
    let reply: Reply = serde_json::from_str(body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        Error::unreadable(format!(
            "iTunes's reply is not as expected: line {line}, column {column}"
        ))
    })?;
    let albums = reply.results.into_iter().filter_map(|found| match found {
        Found::Collection(album) if album.answers(key) => Some(album),
        _ => None,
    });
    let mut albums: Vec<Album> = albums.collect();
    if let PictureKey::Names { title, .. } = key {
        albums.sort_by_key(|album| !same_title(title, &album.collection_name));
    }
    let offers = albums.into_iter().filter_map(|album| album.offer(key));
    Ok(offers.collect())
}

impl Album {
    /// Whether this is the album that was asked about. Nothing but the names says
    /// so in a search, so both have to agree. A barcode says so itself, but now
    /// and then Apple has it for another album, and then neither does.
    fn answers(&self, key: &PictureKey) -> bool {
        let same = |artist: &str, title: &str| {
            let artist = same_artist(artist, &self.artist_name);
            (
                artist,
                same_title_of_any_format(title, &self.collection_name),
            )
        };
        match key {
            PictureKey::Barcode { artist, title, .. } => same(artist, title) != (false, false),
            PictureKey::Names { artist, title } => same(artist, title) == (true, true),
            PictureKey::Id(_) => false,
        }
    }

    fn offer(self, key: &PictureKey) -> Option<PictureOffer> {
        // The last part of the address is the size, and Apple draws any. It
        // makes none larger than the one it has.
        let artwork = self.artwork_url100?;
        let (picture, size) = artwork.rsplit_once('/')?;
        let (_, path) = picture.split_once("/image/thumb/").unwrap_or(("", picture));
        Some(PictureOffer {
            kind: PictureKind::AlbumCover,
            found_by: key.clone(),
            reference: format!("{}/{path}", self.collection_id),
            address: format!("{picture}/{}", size.replace("100x100", "1500x1500")),
            size: None,
            credit: None,
        })
    }
}

impl PictureSource for ITunes {
    fn gate(&self) -> Option<&ritornel_source::client::Gate> {
        Some(self.client.gate())
    }

    fn description(&self) -> &Description {
        &DESCRIPTION
    }

    fn takes(&self, key: &PictureKey) -> bool {
        let is_allowed = self.by_names.is_on() || !matches!(key, PictureKey::Names { .. });
        is_allowed && Self::path(key).is_some()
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
