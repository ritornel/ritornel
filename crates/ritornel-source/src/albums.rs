//! Which albums a service has by a name, and the editions of one: what it says
//! of each, as plain observations. Nothing here says which of them an album is.

use std::fmt;

use crate::{BoxFuture, Contributor, Description, DiscRelease, Error, ExternalId, Priority};

/// A release that a search found, by the little that a source says of it there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundRelease {
    /// The release.
    pub edition: ExternalId,
    /// The album it is an edition of.
    pub album: ExternalId,
    /// The release's title.
    pub title: String,
    /// The album's own title, where the source has another than the
    /// release's.
    pub album_title: Option<String>,
    /// The artists this release is credited to.
    pub artists: Vec<Contributor>,
    /// The year it came out.
    pub year: Option<u16>,
    /// What kinds of album it is of, in the source's words, such as `Album` and
    /// `Live`. The source may leave some out here.
    pub kinds: Vec<String>,
    /// How many numbered tracks it has on all its media, where the source tells.
    pub track_count: Option<usize>,
    /// How many media the search lists.
    pub media: usize,
}

/// A page before any hits are excluded from consideration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPage {
    /// Releases with an album that can be opened.
    pub hits: Vec<FoundRelease>,
    /// Number returned, including hits without an album.
    pub returned: u32,
    /// Offset and total reported by the service, if known.
    pub offset: Option<u32>,
    /// Number of releases across all pages.
    pub count: Option<u32>,
}

/// Some of the editions of one album, in the order that the source has them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumReleases {
    /// Those that the source gave, each with its tracks. No medium of theirs is
    /// a disc that was asked about.
    pub releases: Vec<DiscRelease>,
    /// How many come before them.
    pub offset: u32,
    /// How many it has in all.
    pub count: u32,
}

impl AlbumReleases {
    /// How many come after them. The first of those is asked for by the offset
    /// that is so many before `count`.
    pub fn after(&self) -> u32 {
        let given = u32::try_from(self.releases.len()).unwrap_or(u32::MAX);
        let to = self.offset.saturating_add(given);
        self.count.saturating_sub(to)
    }
}

/// A service that finds albums by their names.
pub trait AlbumSource: fmt::Debug + Send + Sync {
    /// What it is, and the limits it keeps to.
    fn description(&self) -> &Description;

    /// Whether this is an album that it can be asked by: in the scheme that it
    /// knows, and in that scheme's form.
    fn takes_album(&self, album: &ExternalId) -> bool;

    /// The address of the service's page about a release, for a person to
    /// open, if it has one.
    fn page(&self, _release: &ExternalId) -> Option<String> {
        None
    }

    /// Searches for releases by the names of an artist and an album, once the
    /// source's limits and the requests ahead of it allow, with one request. The
    /// likeliest come first by the source's own measure. One name may be blank,
    /// and is then not searched for. With both blank nothing is sent, and it is a
    /// failure. After any other it is the caller's to ask again, by
    /// [`Error::retry_after`].
    fn search_releases<'a>(
        &'a self,
        artist: &'a str,
        title: &'a str,
        offset: u32,
        priority: Priority,
    ) -> BoxFuture<'a, Result<SearchPage, Error>>;

    /// Asks for the editions of an album after the first `offset` of them, in the
    /// same way, with one request. It may not give all of the others, but gives
    /// one at least where there is any. `None` is an answer: the source has no
    /// such album. One that it does not [take](Self::takes_album) is refused, and
    /// nothing is sent.
    fn album_releases<'a>(
        &'a self,
        album: &'a ExternalId,
        offset: u32,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<AlbumReleases>, Error>>;
}
