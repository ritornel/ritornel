//! TheAudioDB as a [`PictureSource`]: asks its web service for the portrait and
//! the wide pictures of an artist, by their MusicBrainz ID and never by name. See
//! "Pictures" in docs/internals/plugins.md.
//!
//! What leaves the machine is that ID, a [`Key`], and a User-Agent that names
//! Ritornel and its version. The service takes the key as a part of the address,
//! so no address is ever shown.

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

use std::time::Duration;

use ritornel_source::client::{Client, Habits};
use ritornel_source::{
    BoxFuture, Description, Download, Error, PictureKey, PictureKind, PictureOffer, PictureOffers,
    PictureSource, Priority, SubjectKind,
};
use serde::Deserialize;

pub use crate::key::{KEY_FILE, KEY_VARIABLE, Key, TOKEN_FILE};

/// Where the web service is, without the key that follows.
const BASE_URL: &str = "https://www.theaudiodb.com/api/v1/json/";

/// TheAudioDB, and a little under the 30 requests a minute that it takes with the
/// free key. Once there were too many, it answers again after a minute
/// (<https://www.theaudiodb.com/free_music_api>).
const DESCRIPTION: Description = Description {
    key: "theaudiodb",
    name: "TheAudioDB",
    pace: Duration::from_millis(2_100),
    concurrency: 1,
    backoff: &[Duration::from_secs(60), Duration::from_secs(120)],
};

const HABITS: Habits = Habits {
    hosts: &["theaudiodb.com"],
    busy_is_403: false,
    nothing_is_a_page: false,
    json_as_javascript: false,
};

const ARTIST: &str = "musicbrainz:artist";

/// The most a reply may hold. It has the artist's life in many languages, and
/// takes about a tenth.
const MAX_REPLY_BYTES: usize = 1024 * 1024;

/// TheAudioDB, asked on the caller's Tokio runtime.
#[derive(Debug)]
pub struct TheAudioDb {
    client: Client,
}

impl TheAudioDb {
    /// What it is, and the pace that it is asked at.
    pub const DESCRIPTION: &Description = &DESCRIPTION;

    /// Where its web service is, without the key.
    pub const BASE_URL: &str = BASE_URL;

    /// Builds the client. Nothing is sent.
    pub fn new(key: &Key) -> Result<Self, Error> {
        let address = format!("{BASE_URL}{}/", key.expose());
        let client = Client::new(&DESCRIPTION, &address, None)?.with(HABITS);
        Ok(Self { client })
    }

    /// The same for a fake at a loopback address that ends in `/`, with no pause
    /// but one it asks for. Any other address is refused.
    #[cfg(any(test, feature = "fake"))]
    pub fn on_loopback(url: &str, key: &Key) -> Result<Self, Error> {
        let description = Description {
            pace: Duration::ZERO,
            backoff: &[],
            ..DESCRIPTION
        };
        let address = format!("{url}{}/", key.expose());
        let client = Client::on_loopback(&description, &address, None)?.with(HABITS);
        Ok(Self { client })
    }

    async fn ask(&self, key: &PictureKey, priority: Priority) -> Result<Vec<PictureOffer>, Error> {
        let id = artist_in(key).ok_or_else(|| {
            Error::source("TheAudioDB is asked only by an artist's MusicBrainz ID")
        })?;
        let reply = self
            .client
            .join(priority)
            .get(&format!("artist-mb.php?i={id}"), MAX_REPLY_BYTES)
            .await?;
        // An artist that it does not know is a 200 with none. This is how it answers
        // a wrong key, in JSON. A page with a 404, as from a proxy, never gets here.
        if reply.status == 404 {
            return Err(Error::denied("TheAudioDB does not know the key (404)"));
        }
        read_pictures(&reply.body, key)
    }
}

/// The ID that it is asked by, in lower case.
fn artist_in(key: &PictureKey) -> Option<String> {
    let PictureKey::Id(id) = key else { return None };
    id.mbid_of(ARTIST)
}

/// The parts of a reply that are read.
#[derive(Deserialize)]
struct Reply {
    /// Null for an artist that it does not know. Read by hand, so that a reply
    /// without it is a failure.
    #[serde(deserialize_with = "Option::deserialize")]
    artists: Option<Vec<Artist>>,
}

/// Its pictures, each an address, null or empty.
#[derive(Deserialize)]
struct Artist {
    #[serde(rename = "strArtistThumb")]
    thumb: Option<String>,
    #[serde(rename = "strArtistFanart")]
    fanart: Option<String>,
    #[serde(rename = "strArtistFanart2")]
    fanart2: Option<String>,
    #[serde(rename = "strArtistFanart3")]
    fanart3: Option<String>,
    #[serde(rename = "strArtistFanart4")]
    fanart4: Option<String>,
}

/// Reads the pictures of the artist in a reply. It uses no network and no clock.
fn read_pictures(body: &str, key: &PictureKey) -> Result<Vec<PictureOffer>, Error> {
    // Only where it went wrong: serde's own message quotes the reply.
    let reply: Reply = serde_json::from_str(body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        Error::unreadable(format!(
            "TheAudioDB's reply is not as expected: line {line}, column {column}"
        ))
    })?;
    let Some(artist) = reply.artists.into_iter().flatten().next() else {
        return Ok(Vec::new());
    };
    let pictures = [
        (PictureKind::ArtistPortrait, artist.thumb),
        (PictureKind::ArtistHeader, artist.fanart),
        (PictureKind::ArtistHeader, artist.fanart2),
        (PictureKind::ArtistHeader, artist.fanart3),
        (PictureKind::ArtistHeader, artist.fanart4),
    ];
    let offers = pictures.into_iter().filter_map(|(kind, address)| {
        let address = address.filter(|address| !address.trim().is_empty())?;
        // Its path, and not the field that it is in, which another picture may take.
        let (_, path) = address.split_once("/images/").unwrap_or(("", &address));
        Some(PictureOffer {
            kind,
            found_by: key.clone(),
            reference: path.to_owned(),
            address,
            size: None,
            credit: None,
        })
    });
    Ok(offers.collect())
}

impl PictureSource for TheAudioDb {
    fn gate(&self) -> Option<&ritornel_source::client::Gate> {
        Some(self.client.gate())
    }

    fn description(&self) -> &Description {
        &DESCRIPTION
    }

    fn takes(&self, key: &PictureKey) -> bool {
        artist_in(key).is_some()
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
