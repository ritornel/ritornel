//! Which releases have a CD, by its disc ID: what an online service says of
//! each, as plain observations. Nothing here says which of them an album is.

use std::fmt;

use crate::{BoxFuture, Contributor, Description, Error, ExternalId, Pressing, Priority, Track};

/// One release that has a disc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscRelease {
    /// The release.
    pub edition: ExternalId,
    /// The album it is an edition of, by which its other pressings are told
    /// from other albums.
    pub album: ExternalId,
    /// The release's title.
    pub title: String,
    /// The album's own title, where the source has another than the
    /// release's.
    pub album_title: Option<String>,
    /// What the source says beside the titles about which version this is,
    /// such as `Live` or `demo tape`.
    pub version_notes: Vec<String>,
    /// The artists this release is credited to.
    pub artists: Vec<Contributor>,
    /// The artists the album is credited to, whichever its edition.
    pub album_artists: Vec<Contributor>,
    /// How it was put out.
    pub pressing: Pressing,
    /// All its discs, in order.
    pub media: Vec<Medium>,
}

/// One disc of a [`DiscRelease`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Medium {
    /// Whether it is the disc that was asked about.
    pub is_disc: bool,
    /// Its tracks, in order.
    pub tracks: Vec<Track>,
}

/// What a service knows of a disc.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscReleases {
    /// Every release that has it. None, when the service does not know the
    /// disc, which is an answer and no failure.
    pub releases: Vec<DiscRelease>,
    /// How many requests the answer took: a service may give a long one in
    /// parts, and a catalogue on this machine needs none.
    pub requests: u32,
}

/// Something that knows which releases have a disc: a service, or a
/// catalogue on this machine.
pub trait DiscSource: fmt::Debug + Send + Sync {
    /// What it is, and the limits it keeps to.
    fn description(&self) -> &'static Description;

    /// The version of how it reads its service's replies. It goes up
    /// whenever the same reply would read differently.
    fn reader_version(&self) -> u32;

    /// Asks which releases have the disc with this MusicBrainz disc ID, once
    /// the source's limits and the requests ahead of it allow. The answer is
    /// all of them or a failure, and never a part. Nothing is sent again
    /// after a failure: that is the caller's to decide, by
    /// [`Error::retry_after`].
    fn disc_releases<'a>(
        &'a self,
        disc_id: &'a str,
        priority: Priority,
    ) -> BoxFuture<'a, Result<DiscReleases, Error>>;
}
