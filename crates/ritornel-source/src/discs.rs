//! Which releases have a CD, by its disc ID or its table of contents: what an
//! online service says of each, as plain observations. Nothing here says which
//! of them an album is.

use std::fmt;

use crate::{BoxFuture, Contributor, Description, Error, ExternalId, Pressing, Priority, Track};

/// A disc's table of contents: where each track starts and where the last
/// one ends, in sectors, from where the disc's audio starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toc {
    /// The start of each track, in order.
    pub starts: Vec<u64>,
    /// The end of the last.
    pub lead_out: u64,
}

/// One release that a source names for a disc.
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
    /// What the source classifies the album as beside the titles, such as
    /// `Live`. It need not be so of this release.
    pub version_notes: Vec<String>,
    /// What the source tells this release from others of its title by, such as
    /// `demo tape`.
    pub disambiguation: Option<String>,
    /// The artists this release is credited to.
    pub artists: Vec<Contributor>,
    /// Where the release credit separates composers from players.
    pub composer_count: Option<usize>,
    /// The artists the album is credited to, whichever its edition.
    pub album_artists: Vec<Contributor>,
    /// How it was put out.
    pub pressing: Pressing,
    /// Barcode printed on this edition.
    pub barcode: Option<String>,
    /// All its discs, in order.
    pub media: Vec<Medium>,
}

/// One disc of a [`DiscRelease`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Medium {
    /// Whether it is the disc that was asked about, in the answer about a disc
    /// ID. Which medium is close to a table of contents is not said.
    pub is_disc: bool,
    /// The medium’s own format, where known.
    pub format: Option<String>,
    /// Track credits in order, including pregaps and data tracks.
    pub track_artists: Vec<Vec<Contributor>>,
    /// Its tracks, in order.
    pub tracks: Vec<Track>,
}

/// The releases that have a disc of about some table of contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseReleases {
    /// Those that the source gave.
    pub releases: Vec<DiscRelease>,
    /// Whether they are all it has. When they may not be, one that was left
    /// out may be as good as any of them.
    pub complete: bool,
}

/// Something that knows which releases have a disc: a service, or a
/// catalogue on this machine.
pub trait DiscSource: fmt::Debug + Send + Sync {
    /// What it is, and the limits it keeps to.
    fn description(&self) -> &Description;

    /// The version of how it reads its service's replies. It goes up
    /// whenever the same reply would read differently.
    fn reader_version(&self) -> u32;

    /// The address of the service's page about a release, for a person to
    /// open, if it has one.
    fn page(&self, _release: &ExternalId) -> Option<String> {
        None
    }

    /// Asks which releases have the disc with this MusicBrainz disc ID, once
    /// the source's limits and the requests ahead of it allow. The answer is
    /// all of them or a failure, and never a part. There are none when the
    /// source does not know the disc, which is an answer and no failure.
    /// After a failure it is the caller's to ask again, by
    /// [`Error::retry_after`].
    fn disc_releases<'a>(
        &'a self,
        disc_id: &'a str,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Vec<DiscRelease>, Error>>;

    /// Asks which releases have a disc with about this table of contents, in
    /// the same way. A source may stop at the closest, and then says so.
    fn close_releases<'a>(
        &'a self,
        toc: &'a Toc,
        priority: Priority,
    ) -> BoxFuture<'a, Result<CloseReleases, Error>>;
}
