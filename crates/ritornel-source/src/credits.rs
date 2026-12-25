//! Who made a release, as an online service has it: plain observations.
//! Nothing here is merged or matched to a library.

use std::fmt;
use std::time::Duration;

use crate::{BoxFuture, Description, Error, Priority};

/// What a thing is called at a service. Schemes are open words of the form
/// `service:kind`, such as `musicbrainz:artist`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExternalId {
    /// The service and the kind of thing.
    pub scheme: String,
    /// The identifier, as the service writes it.
    pub value: String,
}

impl ExternalId {
    /// An identifier in this scheme.
    pub fn new(scheme: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            scheme: scheme.into(),
            value: value.into(),
        }
    }
}

/// Somebody credited: a person, a group or an orchestra.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contributor {
    /// The name as it is printed there.
    pub name: String,
    /// What tells them apart from others of the same name. May be empty.
    pub ids: Vec<ExternalId>,
}

/// The classes a [`Credit`] is grouped by. They are words, not a closed
/// list: a source may use one that is not here, and a reader that does not
/// know a class keeps it.
pub mod class {
    /// Produced it.
    pub const PRODUCER: &str = "producer";
    /// Wrote the music or the words.
    pub const WRITER: &str = "writer";
    /// Played, sang, conducted or arranged.
    pub const PLAYER: &str = "player";
    /// Recorded or edited it.
    pub const RECORDING: &str = "recording";
    /// Mixed or remixed it.
    pub const MIXING: &str = "mixing";
    /// Mastered it.
    pub const MASTERING: &str = "mastering";
    /// Worked on one pressing: its lacquer, its transfer, its notes.
    pub const PRESSING: &str = "pressing";
    /// Designed, drew or photographed its artwork.
    pub const ARTWORK: &str = "artwork";
    /// Did the business around it.
    pub const BUSINESS: &str = "business";
    /// Anything the source has no class for.
    pub const OTHER: &str = "other";
}

/// What somebody did, in the source's own words and in parts. Nothing is
/// put together for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Role {
    /// The role, such as `Guitar` in `Guitar [Lead]`, or `instrument`.
    pub name: String,
    /// What the source adds to it, in the order it gives them.
    pub qualifiers: Vec<Qualifier>,
}

/// One thing a source adds to a role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qualifier {
    /// The qualifier, such as `Lead` in `Guitar [Lead]`, or `violin`.
    pub name: String,
    /// How it is spelled in this credit, where that is not its name.
    pub credited_as: Option<String>,
    /// The free text given with it, if any.
    pub value: Option<String>,
}

/// What a credit is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// The whole album.
    Album,
    /// These tracks only, as places in [`ReleaseCredits::tracks`] from 0.
    Tracks(Vec<usize>),
}

/// One credit, as the source has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credit {
    /// Who.
    pub contributor: Contributor,
    /// What it is grouped under: one of [`class`], or another word.
    pub class: String,
    /// What they did.
    pub role: Role,
    /// On what.
    pub scope: Scope,
}

/// Where on its disc a track is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    /// Among the disc's numbered tracks.
    Ordinary,
    /// Hidden before the first of them.
    Pregap,
    /// Among its data, such as a video.
    Data,
}

/// One track of a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// Its title there.
    pub title: String,
    /// How long it is, where the source knows.
    pub length: Option<Duration>,
    /// Where on its disc it is.
    pub kind: TrackKind,
    /// The recording it holds, where the source tells recordings apart.
    pub recording: Option<ExternalId>,
}

/// What a source says about one release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseCredits {
    /// The edition all of this is from. It may not be the one asked about,
    /// which the service may have merged into another.
    pub edition: ExternalId,
    /// The release's title.
    pub title: String,
    /// The artists this release is credited to.
    pub artists: Vec<Contributor>,
    /// The artists the album is credited to, whichever its edition. They
    /// may be other than the release's own.
    pub album_artists: Vec<Contributor>,
    /// Its tracks, in order across all its discs.
    pub tracks: Vec<Track>,
    /// Its credits, one for each the source has.
    pub credits: Vec<Credit>,
    /// The same album at other services.
    pub links: Vec<ExternalId>,
    /// What else it says.
    pub details: Details,
}

/// What a source says about a release that its credits do not need. It is kept,
/// and nothing reads it yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Details {
    /// The barcode, as the source writes it.
    pub barcode: Option<String>,
    /// What each thing in the package is, such as `CD` or `Cassette`, in order.
    /// One is `None` where the source does not say, so that a release is only
    /// told to be all of one kind when each of them is stated to be.
    pub media: Vec<Option<String>>,
}

/// What a source's credits are evidence of. How they are weighed follows
/// this, never the source's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// What editions print.
    Editions,
    /// Who made the recordings, whatever an edition prints.
    Recordings,
}

/// A scheme a source can be asked by, and where files carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolves {
    /// The scheme.
    pub scheme: &'static str,
    /// The keys of the tags that hold such an identifier.
    pub tag_keys: &'static [&'static str],
}

/// What a source's credits are, and the identifiers it goes by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditDescription {
    /// What its credits are evidence of.
    pub evidence: Evidence,
    /// The schemes [`CreditSource::release_credits`] takes.
    pub resolves: &'static [Resolves],
    /// The schemes [`ReleaseCredits::links`] may hold.
    pub supplies: &'static [&'static str],
    /// The version of how it reads its service's replies. It goes up
    /// whenever the same reply would read differently, so that credits an
    /// older one read can be told apart.
    pub reader_version: u32,
}

/// A service that knows who made a release.
pub trait CreditSource: fmt::Debug + Send + Sync {
    /// What it is, and the limits it keeps to.
    fn description(&self) -> &'static Description;

    /// What its credits are, and the identifiers it goes by.
    fn credit_description(&self) -> &'static CreditDescription;

    /// Asks for a release's credits, once the service's limits and the
    /// requests ahead of it allow. `None` is an answer: the service has no
    /// such release. Nothing is sent again after a failure: that is the
    /// caller's to decide, by [`Error::retry_after`]. An identifier in a
    /// scheme it does not resolve is refused, and nothing is sent.
    fn release_credits<'a>(
        &'a self,
        release: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseCredits>, Error>>;

    /// Called at shutdown to interrupt network waits and refuse future requests.
    fn stop(&self) {}
}
