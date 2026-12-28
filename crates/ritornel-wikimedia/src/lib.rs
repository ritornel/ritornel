//! Wikimedia Commons as a [`PictureSource`]: the pictures that Wikidata has for
//! an item, or one file by its name, with the author and the licence that each
//! asks to be shown with. See "Pictures" in docs/internals/plugins.md.
//!
//! What leaves the machine is the item's ID, the names of the files that it
//! lists, and a User-Agent that names Ritornel and its version. It takes no key.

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

mod credit;
mod reply;

use std::time::Duration;

use ritornel_source::client::{Client, Habits};
use ritornel_source::{
    BoxFuture, Description, Download, EmptyOffers, Error, PictureKey, PictureKind, PictureOffer,
    PictureOffers, PictureSource, Priority, SubjectKind, is_wikidata_id,
};
use url::form_urlencoded::Serializer;

use crate::reply::{CommonsFile, read_file, read_file_names, read_subject_kind};

const WIKIDATA_URL: &str = "https://www.wikidata.org/";
const COMMONS_URL: &str = "https://commons.wikimedia.org/";

/// Wikimedia Commons. Wikimedia asks for one request at a time and states no pace
/// (<https://www.mediawiki.org/wiki/API:Etiquette>).
const DESCRIPTION: Description = Description {
    key: "wikimedia",
    name: "Wikimedia Commons",
    pace: Duration::from_millis(500),
    concurrency: 1,
    backoff: &[
        Duration::from_secs(5),
        Duration::from_secs(15),
        Duration::from_secs(60),
    ],
};

/// Where a person's or a group's pictures are found, at the same pace.
const WIKIDATA: Description = Description {
    key: "wikidata",
    name: "Wikidata",
    ..DESCRIPTION
};

/// The files as they were uploaded are on one host, and their copies on another.
const HABITS: Habits = Habits {
    hosts: &["upload.wikimedia.org", "thumb.wikimedia.org"],
    busy_is_403: false,
    nothing_is_a_page: false,
    json_as_javascript: false,
};

const ITEM: &str = "wikidata";
const FILE: &str = "wikimedia:file";

/// The width of the copy that is asked for, one of those that Wikimedia keeps
/// (<https://www.mediawiki.org/wiki/Common_thumbnail_sizes>).
const COPY_WIDTH: u32 = 1280;

/// The most files of one item that are asked about. Nearly every item has one.
const MOST_FILES: usize = 5;

/// The most bytes in the name of a file, which is what a title may have.
const MOST_NAME_BYTES: usize = 240;

/// The most a reply may hold. One about a file has its description, which can be
/// a long text in many languages.
const MAX_REPLY_BYTES: usize = 1024 * 1024;

/// Wikimedia Commons and Wikidata, asked on the caller's Tokio runtime.
#[derive(Debug)]
pub struct Wikimedia {
    wikidata: Client,
    commons: Client,
}

impl Wikimedia {
    /// What it is, and the pace that it is asked at.
    pub const DESCRIPTION: &Description = &DESCRIPTION;

    /// Where the pictures are.
    pub const BASE_URL: &str = COMMONS_URL;

    /// Builds the clients. Nothing is sent.
    pub fn new() -> Result<Self, Error> {
        let commons = Client::new(&DESCRIPTION, COMMONS_URL, None)?.with(HABITS);
        let wikidata = Client::new(&WIKIDATA, WIKIDATA_URL, None)?.sharing(&commons);
        Ok(Self { wikidata, commons })
    }

    /// The same for a fake of both at a loopback address, with no pause but one it
    /// asks for. Any other address is refused.
    #[cfg(any(test, feature = "fake"))]
    pub fn on_loopback(url: &str) -> Result<Self, Error> {
        let unpaced = |description| Description {
            pace: Duration::ZERO,
            backoff: &[],
            ..description
        };
        let commons = Client::on_loopback(&unpaced(DESCRIPTION), url, None)?.with(HABITS);
        let wikidata = Client::on_loopback(&unpaced(WIKIDATA), url, None)?.sharing(&commons);
        Ok(Self { wikidata, commons })
    }

    async fn ask(
        &self,
        key: &PictureKey,
        expected: SubjectKind,
        priority: Priority,
    ) -> Result<PictureOffers, Error> {
        let names = match Subject::of(key) {
            Some(Subject::Item(id)) => {
                let Some(names) = self.files_of(id, priority).await? else {
                    return Ok(PictureOffers::Empty(EmptyOffers::NotFound));
                };
                if names.is_empty() {
                    return Ok(PictureOffers::Empty(EmptyOffers::NoPictures));
                }
                if matches!(expected, SubjectKind::Person | SubjectKind::Group) {
                    let actual = self.subject_kind_of(id, priority).await?;
                    if expected.conflicts_with(actual) {
                        return Ok(PictureOffers::Empty(EmptyOffers::KindMismatch {
                            expected,
                            actual,
                        }));
                    }
                }
                names
            }
            Some(Subject::File(name)) => vec![name.to_owned()],
            None => {
                return Err(Error::source(
                    "Wikimedia Commons is asked only by a Wikidata item or a file's name",
                ));
            }
        };
        let mut lookup = self.commons.join(priority);
        let mut offers = Vec::new();
        for name in names.iter().take(MOST_FILES) {
            let query = Serializer::new(String::new())
                .append_pair("action", "query")
                .append_pair("format", "json")
                .append_pair("formatversion", "2")
                .append_pair("prop", "imageinfo")
                .append_pair("redirects", "1")
                .append_pair("iiprop", "url|size|mime|extmetadata")
                .append_pair("iiurlwidth", &COPY_WIDTH.to_string())
                .append_pair("titles", &format!("File:{name}"))
                .finish();
            let reply = lookup
                .get(&format!("w/api.php?{query}"), MAX_REPLY_BYTES)
                .await?;
            if let Some(file) = read_file(&reply)? {
                offers.extend(offers_of(&file, key));
            }
        }
        Ok(PictureOffers::from_offers(offers))
    }

    /// The names of the files that Wikidata has as pictures of an item, or `None`
    /// when Wikidata answered `no-such-entity`.
    async fn files_of(&self, id: &str, priority: Priority) -> Result<Option<Vec<String>>, Error> {
        let query = format!("action=wbgetclaims&entity={id}&property=P18&format=json");
        let reply = self
            .wikidata
            .join(priority)
            .get(&format!("w/api.php?{query}"), MAX_REPLY_BYTES)
            .await?;
        read_file_names(&reply)
    }

    /// What kind of entity Wikidata classifies an item as via `P31` (instance of).
    async fn subject_kind_of(&self, id: &str, priority: Priority) -> Result<SubjectKind, Error> {
        let query = format!("action=wbgetclaims&entity={id}&property=P31&format=json");
        let reply = self
            .wikidata
            .join(priority)
            .get(&format!("w/api.php?{query}"), MAX_REPLY_BYTES)
            .await?;
        read_subject_kind(&reply)
    }
}

/// What it is asked about.
enum Subject<'a> {
    Item(&'a str),
    File(&'a str),
}

impl<'a> Subject<'a> {
    fn of(key: &'a PictureKey) -> Option<Self> {
        let PictureKey::Id(id) = key else { return None };
        match id.scheme.as_str() {
            ITEM => is_wikidata_id(&id.value).then_some(Self::Item(&id.value)),
            FILE => is_file_name(&id.value).then_some(Self::File(&id.value)),
            _ => None,
        }
    }
}

/// Whether text can be the name of one file. A `|` would stand between two, and
/// no file's name has a slash.
fn is_file_name(text: &str) -> bool {
    let is_allowed = |char: char| !char.is_control() && !matches!(char, '|' | '/' | '\\');
    !text.trim().is_empty() && text.len() <= MOST_NAME_BYTES && text.chars().all(is_allowed)
}

/// A file as a portrait, and as a header too where it is no narrower than the copy
/// that is asked for, and wide enough for its height: 13 to 10 at least.
fn offers_of(file: &CommonsFile, key: &PictureKey) -> impl Iterator<Item = PictureOffer> {
    let is_wide = u64::from(file.width) * 10 >= u64::from(file.height) * 13;
    let is_header = file.width >= COPY_WIDTH && is_wide;
    let kinds = [
        Some((PictureKind::ArtistPortrait, "portrait")),
        is_header.then_some((PictureKind::ArtistHeader, "header")),
    ];
    kinds
        .into_iter()
        .flatten()
        .map(|(kind, name)| PictureOffer {
            kind,
            found_by: key.clone(),
            reference: format!("{name}/{}", file.title),
            address: file.address.clone(),
            size: Some(file.size),
            credit: Some(file.credit.clone()),
        })
}

impl PictureSource for Wikimedia {
    fn gate(&self) -> Option<&ritornel_source::client::Gate> {
        Some(self.commons.gate())
    }

    fn description(&self) -> &Description {
        &DESCRIPTION
    }

    fn takes(&self, key: &PictureKey) -> bool {
        Subject::of(key).is_some()
    }

    fn offers<'a>(
        &'a self,
        key: &'a PictureKey,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Vec<PictureOffer>, Error>> {
        self.commons.operation(async move {
            self.ask(key, SubjectKind::Unknown, priority)
                .await
                .map(PictureOffers::into_offers)
        })
    }

    fn offers_for<'a>(
        &'a self,
        key: &'a PictureKey,
        expected: SubjectKind,
        priority: Priority,
    ) -> BoxFuture<'a, Result<PictureOffers, Error>> {
        self.commons.operation(self.ask(key, expected, priority))
    }

    fn download<'a>(
        &'a self,
        offer: &'a PictureOffer,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<Download>, Error>> {
        self.commons
            .operation(async move { self.commons.join(priority).picture(&offer.address).await })
    }

    fn stop(&self) {
        self.wikidata.stop();
        self.commons.stop();
    }
}

#[cfg(test)]
mod tests;
