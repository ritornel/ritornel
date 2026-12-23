//! Discogs as a [`CreditSource`]: asks its web service about a release by
//! its Discogs ID, or about the editions of a master, and hands over what
//! the editions print. See "Credits" in docs/internals/plugins.md.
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
mod platform;
mod positions;
mod reply;
mod roles;
mod token;

use std::collections::HashSet;
use std::time::Duration;

use ritornel_source::client::{Client, Lookup};
use ritornel_source::{
    BoxFuture, CreditDescription, CreditSource, Description, Edition, EditionSource, Error,
    Evidence, ExternalId, Priority, ReleaseCredits, Resolves,
};

pub use crate::reply::read_release;
use crate::reply::{Pagination, read_editions, unexpected};
pub use crate::token::{NoToken, TOKEN_FILE, TOKEN_VARIABLE, Token};

/// Where Discogs's web service is.
const BASE_URL: &str = "https://api.discogs.com/";

const RELEASE: &str = "discogs:release";
const MASTER: &str = "discogs:master";
const ARTIST: &str = "discogs:artist";

/// Discogs, and just under the 60 requests that it takes in any minute from
/// one credential. At one a second, a request that arrives a little sooner
/// after the last than it was sent would be the 61st. Its count starts again
/// after a minute without a request, so that is the longest it is left alone
/// for unasked
/// (<https://www.discogs.com/developers#page:home,header:home-rate-limiting>).
const DESCRIPTION: Description = Description {
    key: "discogs",
    name: "Discogs",
    pace: Duration::from_millis(1_100),
    concurrency: 1,
    backoff: &[
        Duration::from_secs(15),
        Duration::from_secs(30),
        Duration::from_secs(60),
    ],
};

const CREDITS: CreditDescription = CreditDescription {
    evidence: Evidence::Editions,
    resolves: &[Resolves {
        scheme: RELEASE,
        tag_keys: &[
            "DISCOGS_RELEASE_ID",
            "TXXX:DISCOGS_RELEASE_ID",
            "com.apple.iTunes:DISCOGS_RELEASE_ID",
        ],
    }],
    supplies: &[MASTER],
    reader_version: reply::READER_VERSION,
};

/// The most a release may hold. Even a large box set's is far smaller. It is
/// small enough to read where the request was made.
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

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
        Ok(Self { client })
    }

    async fn ask_release(
        &self,
        release: &ExternalId,
        priority: Priority,
    ) -> Result<Option<ReleaseCredits>, Error> {
        let path = format!("releases/{}", id_in(RELEASE, release)?);
        let mut lookup = self.client.join(priority);
        let reply = lookup.get(&path, MAX_REPLY_BYTES).await?;
        drop(lookup);
        if reply.status == 404 {
            return Ok(None);
        }
        read_release(&reply.body).map(Some)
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
                    return Err(unexpected("versions", "an edition listed twice"));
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
                return Err(unexpected("versions", "a list that changed between pages"));
            };
            add(found)?;
        }
        if editions.len() != all.items {
            return Err(unexpected("versions", "a list without all its editions"));
        }
        Ok(Some(editions))
    }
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

impl CreditSource for Discogs {
    fn description(&self) -> &'static Description {
        &DESCRIPTION
    }

    fn credit_description(&self) -> &'static CreditDescription {
        &CREDITS
    }

    fn takes(&self, release: &ExternalId) -> bool {
        id_in(RELEASE, release).is_ok()
    }

    fn release_credits<'a>(
        &'a self,
        release: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseCredits>, Error>> {
        Box::pin(self.ask_release(release, priority))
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
        Box::pin(self.ask_editions(album, priority))
    }
}

#[cfg(test)]
mod tests;
