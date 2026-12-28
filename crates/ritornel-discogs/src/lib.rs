//! Discogs as a [`CreditSource`]: asks its web service about a release by
//! its Discogs ID, or about the editions of a master, and hands over what
//! the editions print. See "Credits" in docs/internals/plugins.md.
//!
//! It is a [`PictureSource`] too: for the pictures that a release it was asked
//! about came with, which it is not asked for again, and for those of an artist,
//! which it is asked for by their Discogs ID. They are downloaded within the same
//! limits and without the token.
//!
//! Discogs answers no request without a credential, so a [`Discogs`] is
//! made from the listener's own [`Token`]. Without one there is no source to
//! ask, and [`NoToken`] says why.
//!
//! What leaves the machine is the ID, the token, and a User-Agent that names
//! Ritornel and its version.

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

#[cfg(any(test, feature = "fake"))]
pub mod fake;
mod positions;
mod reply;
mod roles;
mod token;

use std::collections::HashSet;
use std::time::Duration;

use ritornel_source::client::{Client, Habits, Lookup};
use ritornel_source::{
    BoxFuture, CreditDescription, CreditSource, Description, Download, Edition, EditionSource,
    EmptyOffers, Error, Evidence, ExternalId, Picture, PictureCredit, PictureKey, PictureKind,
    PictureOffer, PictureOffers, PictureSource, Priority, ReleaseCredits, SubjectKind,
};

pub use crate::reply::read_release;
use crate::reply::{Pagination, read_artist, read_editions, unexpected};
pub use crate::token::{NoToken, TOKEN_FILE, TOKEN_VARIABLE, Token};

/// Where Discogs's web service is.
pub const BASE_URL: &str = "https://api.discogs.com/";

/// How its roles are worded on an album's page, for the domain's `Words`.
pub const ROLE_WORDS: &str = include_str!("words.toml");

const RELEASE: &str = "discogs:release";

/// What it goes by, which never changes.
pub const KEY: &str = "discogs";

/// What it is called.
pub const NAME: &str = "Discogs";

const MASTER: &str = "discogs:master";
const ARTIST: &str = "discogs:artist";

/// The least time between the starts of two requests, for just under the 60 that
/// Discogs takes in any minute from one credential. At one a second, a request
/// that arrives a little sooner after the last than it was sent would be the
/// 61st.
pub const PACE: Duration = Duration::from_millis(1_100);

/// Discogs. Its count of requests starts again after a minute without one, so
/// that is the longest it is left alone for unasked
/// (<https://www.discogs.com/developers#page:home,header:home-rate-limiting>).
const DESCRIPTION: Description = Description {
    key: KEY,
    name: NAME,
    pace: PACE,
    concurrency: 1,
    backoff: &[
        Duration::from_secs(15),
        Duration::from_secs(30),
        Duration::from_secs(60),
    ],
};

const HABITS: Habits = Habits {
    hosts: &["i.discogs.com"],
    busy_is_403: false,
    nothing_is_a_page: false,
    json_as_javascript: false,
};

/// What Discogs asks to be shown with what it provides
/// (<https://support.discogs.com/hc/en-us/articles/360009334593-API-Terms-of-Use>).
const CREDIT_LINE: &str = "Data provided by Discogs";

const CREDITS: CreditDescription = CreditDescription {
    evidence: Evidence::Editions,
    supplies: &[MASTER],
    reader_version: reply::READER_VERSION,
};

/// The most a release may hold. Even a large box set's is far smaller. It is
/// small enough to read where the request was made.
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

/// The most an artist may hold: their text, their releases' names and their
/// pictures take far less.
const MAX_ARTIST_BYTES: usize = 1024 * 1024;

/// The most editions on a page.
const PER_PAGE: usize = 100;

/// The most a page may hold: ten times what a full one does.
const MAX_PAGE_BYTES: usize = 1024 * 1024;

/// The most pages one list may take before giving up.
const MAX_PAGES: usize = 100;

/// Discogs, asked on the caller's Tokio runtime with one listener's token.
#[derive(Debug)]
pub struct Discogs {
    client: Client,
}

impl Discogs {
    /// Builds the client. Nothing is sent. `test_url` sends every request
    /// to a loopback address instead, with no pause but one it asks for; any
    /// other address is refused.
    pub fn new(token: &Token, test_url: Option<&str>) -> Result<Self, Error> {
        let authorization = token.authorization();
        let unpaced = Description {
            pace: Duration::ZERO,
            backoff: &[],
            ..DESCRIPTION
        };
        let client = match test_url {
            None => Client::new(&DESCRIPTION, BASE_URL, Some(&authorization)),
            Some(url) => Client::on_loopback(&unpaced, url, Some(&authorization)),
        }?;
        Ok(Self {
            client: client.with(HABITS),
        })
    }

    async fn ask_release(
        &self,
        release: &ExternalId,
        priority: Priority,
    ) -> Result<Option<ReleaseCredits>, Error> {
        let path = format!("releases/{}", id_in(RELEASE, release)?);
        let mut lookup = self.client.join(priority);
        let reply = lookup.get(&path, MAX_REPLY_BYTES).await?;
        if reply.status == 404 {
            return Ok(None);
        }
        read_release(&reply.body).map(Some)
    }

    async fn ask_artist(
        &self,
        key: &PictureKey,
        priority: Priority,
    ) -> Result<PictureOffers, Error> {
        let PictureKey::Id(artist) = key else {
            return Err(Error::source(
                "Discogs is asked for pictures only by an artist's ID",
            ));
        };
        let path = format!("artists/{}", id_in(ARTIST, artist)?);
        let reply = self
            .client
            .join(priority)
            .get(&path, MAX_ARTIST_BYTES)
            .await?;
        if reply.status == 404 {
            return Ok(PictureOffers::Empty(EmptyOffers::NotFound));
        }
        let (number, pictures) = read_artist(&reply.body)?;
        let number = number.map(|number| ExternalId::new(ARTIST, number.to_string()));
        let shown_at = page(number.as_ref().unwrap_or(artist));
        let offers = pictures.iter();
        let offers: Vec<_> = offers
            .map(|picture| offer_of(artist, shown_at.clone(), picture))
            .collect();
        Ok(PictureOffers::from_offers(offers))
    }

    async fn ask_editions(
        &self,
        master: &ExternalId,
        priority: Priority,
    ) -> Result<Option<Vec<Edition>>, Error> {
        let id = id_in(MASTER, master)?;
        let mut lookup = self.client.join(priority);
        let Some((all, first)) = ask_page(&mut lookup, id, 1).await? else {
            return Ok(None);
        };
        if all.pages > MAX_PAGES {
            return Err(unexpected("versions", "too many pages"));
        }
        if all.pages != all.items.div_ceil(PER_PAGE).max(1) {
            return Err(unexpected(
                "versions",
                "more or fewer editions than its pages hold",
            ));
        }
        let mut editions = Vec::new();
        let mut listed = HashSet::new();
        let mut add = |found: Vec<Edition>| {
            for edition in found {
                if !listed.insert(edition.id.value.clone()) {
                    // The list changed between two pages, and may lack one.
                    return Err(changed("an edition listed twice"));
                }
                editions.push(edition);
            }
            Ok(())
        };
        add(first)?;
        for page in 2..=all.pages {
            let next = ask_page(&mut lookup, id, page).await?;
            let same = |next: &Pagination| (next.pages, next.items) == (all.pages, all.items);
            let Some((_, found)) = next.filter(|(next, _)| same(next)) else {
                return Err(changed("a list that changed between pages"));
            };
            add(found)?;
        }
        if editions.len() != all.items {
            return Err(changed("a list without all its editions"));
        }
        Ok(Some(editions))
    }
}

/// The failure of pages that each can be read and do not make one list. It
/// may have changed between two of them, so it is worth asking for again.
fn changed(what: &str) -> Error {
    Error::source(unexpected("versions", what).to_string())
}

/// One page of a master's editions and where it is in their list, or `None`
/// if there is no such page.
async fn ask_page(
    lookup: &mut Lookup<'_>,
    master: &str,
    page: usize,
) -> Result<Option<(Pagination, Vec<Edition>)>, Error> {
    let path = format!("masters/{master}/versions?page={page}&per_page={PER_PAGE}");
    let reply = lookup.get(&path, MAX_PAGE_BYTES).await?;
    if reply.status == 404 {
        return Ok(None);
    }
    let (pagination, editions) = read_editions(&reply.body)?;
    if pagination.page != page || pagination.per_page != PER_PAGE {
        return Err(unexpected(
            "versions",
            "another page than the one asked for",
        ));
    }
    if editions.len() > PER_PAGE {
        return Err(unexpected("versions", "more editions than a page holds"));
    }
    Ok(Some((pagination, editions)))
}

/// The number that `id` holds, if it is one of this scheme: only that is
/// sent.
fn id_in<'a>(scheme: &str, id: &'a ExternalId) -> Result<&'a str, Error> {
    let number = id.value.as_str();
    let is_number = !number.starts_with('0')
        && (1..=19).contains(&number.len())
        && number.bytes().all(|byte| byte.is_ascii_digit());
    if id.scheme != scheme || !is_number {
        return Err(Error::source(format!(
            "Discogs is asked here only by a {scheme} ID"
        )));
    }
    Ok(number)
}

/// Whether this is the ID of a release at Discogs, and none of a master.
pub fn takes(release: &ExternalId) -> bool {
    id_in(RELEASE, release).is_ok()
}

/// The page about a release, a master or an artist at Discogs, for a person to
/// open.
pub fn page(id: &ExternalId) -> Option<String> {
    let kind = [(RELEASE, "release"), (MASTER, "master"), (ARTIST, "artist")];
    let (_, kind) = kind.into_iter().find(|(scheme, _)| *scheme == id.scheme)?;
    Some(format!("https://www.discogs.com/{kind}/{}", id.value))
}

/// A picture that Discogs has of the release or the artist with this ID, and the
/// page that it is credited to.
fn offer_of(id: &ExternalId, page: Option<String>, picture: &Picture) -> PictureOffer {
    let is_artist = id.scheme == ARTIST;
    PictureOffer {
        kind: if is_artist {
            PictureKind::ArtistPortrait
        } else {
            PictureKind::AlbumCover
        },
        found_by: PictureKey::Id(id.clone()),
        // It has no other name for one.
        reference: picture.address.clone(),
        address: picture.address.clone(),
        size: (picture.width > 0 && picture.height > 0).then_some((picture.width, picture.height)),
        credit: Some(PictureCredit {
            line: CREDIT_LINE.to_owned(),
            link: page,
        }),
    }
}

impl CreditSource for Discogs {
    fn gate(&self) -> Option<&ritornel_source::client::Gate> {
        Some(self.client.gate())
    }

    fn description(&self) -> &'static Description {
        &DESCRIPTION
    }

    fn credit_description(&self) -> &'static CreditDescription {
        &CREDITS
    }

    fn takes(&self, release: &ExternalId) -> bool {
        takes(release)
    }

    fn page(&self, release: &ExternalId) -> Option<String> {
        page(release)
    }

    fn release_credits<'a>(
        &'a self,
        release: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseCredits>, Error>> {
        self.client.operation(self.ask_release(release, priority))
    }

    fn editions(&self) -> Option<&dyn EditionSource> {
        Some(self)
    }

    fn stop(&self) {
        self.client.stop();
    }
}

impl EditionSource for Discogs {
    fn album_scheme(&self) -> &'static str {
        MASTER
    }

    fn editions_of<'a>(
        &'a self,
        album: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<Vec<Edition>>, Error>> {
        self.client.operation(self.ask_editions(album, priority))
    }
}

impl PictureSource for Discogs {
    fn gate(&self) -> Option<&ritornel_source::client::Gate> {
        Some(self.client.gate())
    }

    fn description(&self) -> &Description {
        &DESCRIPTION
    }

    /// It is asked for an artist's pictures alone: it tells of a release's with
    /// its credits.
    fn takes(&self, key: &PictureKey) -> bool {
        matches!(key, PictureKey::Id(id) if id_in(ARTIST, id).is_ok())
    }

    fn offers<'a>(
        &'a self,
        key: &'a PictureKey,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Vec<PictureOffer>, Error>> {
        self.client.operation(async move {
            self.ask_artist(key, priority)
                .await
                .map(PictureOffers::into_offers)
        })
    }

    fn offers_for<'a>(
        &'a self,
        key: &'a PictureKey,
        _expected: SubjectKind,
        priority: Priority,
    ) -> BoxFuture<'a, Result<PictureOffers, Error>> {
        self.client.operation(self.ask_artist(key, priority))
    }

    /// The picture that Discogs shows for the release: the main one, or the first
    /// where none is marked. It does not say which picture is of the front.
    fn offers_in(&self, release: &ReleaseCredits) -> Vec<PictureOffer> {
        let id = &release.edition;
        let pictures = &release.details.pictures;
        let main = pictures.iter().find(|of| of.is_primary);
        let shown = main.or(pictures.first()).filter(|_| takes(id));
        let offer = shown.map(|of| offer_of(id, page(id), of));
        offer.into_iter().collect()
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
