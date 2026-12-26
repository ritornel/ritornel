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
}

/// The editions of one album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumReleases {
    /// Those that the source gave, each with its tracks. No medium of theirs is
    /// a disc that was asked about.
    pub releases: Vec<DiscRelease>,
    /// How many it has in all.
    pub count: usize,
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
        priority: Priority,
    ) -> BoxFuture<'a, Result<Vec<FoundRelease>, Error>>;

    /// Asks for the editions of an album in the same way, with one request, which
    /// may not give all of them. `None` is an answer: the source has no such
    /// album. One that it does not [take](Self::takes_album) is refused, and
    /// nothing is sent.
    fn album_releases<'a>(
        &'a self,
        album: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<AlbumReleases>, Error>>;
}
