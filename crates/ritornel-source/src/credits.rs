//! What a catalogue says about who made a release: plain observations, as
//! its service gives them. Nothing here is merged or matched to a library.

use crate::{BoxFuture, Error, Priority};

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
/// list: a catalogue may use one that is not here, and a reader that does
/// not know a class keeps it.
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
    /// Anything the catalogue has no class for.
    pub const OTHER: &str = "other";
}

/// What a credit is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// The whole album.
    Album,
    /// These tracks only, as places in [`ReleaseCredits::tracks`] from 0.
    Tracks(Vec<usize>),
}

/// One credit, as the catalogue has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credit {
    /// Who.
    pub contributor: Contributor,
    /// What it is grouped under: one of [`class`], or another word.
    pub class: String,
    /// What they did, in the catalogue's own words.
    pub role: String,
    /// On what.
    pub scope: Scope,
}

/// One track of a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// Its title there.
    pub title: String,
    /// The recording it holds, where the catalogue tells recordings apart.
    pub recording: Option<ExternalId>,
}

/// What a catalogue says about one release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseCredits {
    /// The edition all of this is from, where the catalogue names one. It
    /// may not be the one asked about, which the service may have merged
    /// into another.
    pub edition: Option<ExternalId>,
    /// The artists the album itself is by.
    pub album_artists: Vec<Contributor>,
    /// Its tracks, in order across all its discs.
    pub tracks: Vec<Track>,
    /// Its credits, one for each the catalogue has.
    pub credits: Vec<Credit>,
    /// The same album at other services.
    pub links: Vec<ExternalId>,
}

/// What a catalogue's credits are evidence of. How they are weighed follows
/// this, never the catalogue's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// What editions print.
    Editions,
    /// Who made the recordings, whatever an edition prints.
    Recordings,
}

/// A scheme a catalogue can be asked by, and where files carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolves {
    /// The scheme.
    pub scheme: &'static str,
    /// The keys of the tags that hold such an identifier.
    pub tag_keys: &'static [&'static str],
}

/// What a catalogue's credits are, and the identifiers it goes by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditDescription {
    /// What its credits are evidence of.
    pub evidence: Evidence,
    /// The schemes [`CreditSource::release_credits`] takes.
    pub resolves: &'static [Resolves],
    /// The schemes [`ReleaseCredits::links`] may hold.
    pub supplies: &'static [&'static str],
}

/// A catalogue that knows who made a release.
pub trait CreditSource: Send + Sync {
    /// What its credits are, and the identifiers it goes by.
    fn credit_description(&self) -> &'static CreditDescription;

    /// Asks for a release's credits, within the catalogue's limits and as
    /// [`Catalogue::ask`](crate::Catalogue::ask) says of failures. `None`
    /// is an answer: the catalogue has no such release. An identifier in a
    /// scheme it does not resolve is refused, and nothing is sent.
    fn release_credits<'a>(
        &'a self,
        release: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseCredits>, Error>>;
}
