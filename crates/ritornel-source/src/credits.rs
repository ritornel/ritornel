//! Who made a release, as an online service has it: plain observations.
//! Nothing here is merged or matched to a library.

use std::fmt;
use std::ops::RangeInclusive;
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

    /// The MusicBrainz ID that this is, in lower case, if it is one of this
    /// scheme.
    pub fn mbid_of(&self, scheme: &str) -> Option<String> {
        let is_one = self.scheme == scheme && is_mbid(&self.value);
        is_one.then(|| self.value.to_ascii_lowercase())
    }
}

/// Whether text is a MusicBrainz ID: a UUID in its usual form.
pub fn is_mbid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// Somebody credited: a person, a group or an orchestra.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contributor {
    /// The name as it is printed there.
    pub name: String,
    /// Their own name at the source, where that is another. It tells somebody
    /// without an identifier from others, however a credit prints them.
    pub own_name: Option<String>,
    /// What tells them apart from others of the same name. May be empty.
    pub ids: Vec<ExternalId>,
    /// Whether the source has them for nobody in particular, as it may have
    /// an artist called "Traditional" or "Unknown".
    pub placeholder: bool,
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
    /// None, when it is for tracks that the source names in no way that can
    /// be read: that is still not the whole album.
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

/// What a track is on its disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    /// Among the disc's numbered tracks.
    Ordinary,
    /// Hidden before the first of them.
    Pregap,
    /// Among its data, such as a video.
    Data,
    /// No track, but a line of the track list: a heading, or the name of a
    /// work whose parts follow.
    Heading,
}

/// One line of a release's track list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// Its title there.
    pub title: String,
    /// How long it is, where the source knows.
    pub length: Option<Duration>,
    /// What it is on its disc.
    pub kind: TrackKind,
    /// The recording it holds, where the source tells recordings apart.
    pub recording: Option<ExternalId>,
}

/// How one edition was put out, in the source's own words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pressing {
    /// What it is on, such as `CD` or `Vinyl`, each named once.
    pub formats: Vec<String>,
    /// Where it came out: a name or a code, as the source has it.
    pub country: Option<String>,
    /// The year it came out.
    pub year: Option<u16>,
}

/// The years that have four digits.
const YEARS: RangeInclusive<u16> = 1000..=9999;

impl Pressing {
    /// A pressing with these formats, in order, and what `country` and `year`
    /// say, if anything. A year has four digits.
    pub fn new(
        formats: impl IntoIterator<Item = String>,
        country: Option<String>,
        year: Option<u16>,
    ) -> Self {
        let mut named = Vec::new();
        for format in formats {
            if !named.contains(&format) {
                named.push(format);
            }
        }
        Self {
            formats: named,
            country: country.filter(|country| !country.is_empty()),
            year: year.filter(|year| YEARS.contains(year)),
        }
    }

    /// The year of a date that starts with one, such as `1987` or
    /// `1987-10-00`.
    pub fn year_of(date: &str) -> Option<u16> {
        let (year, _) = date.split_once('-').unwrap_or((date, ""));
        let is_plain = year.len() == 4;
        year.parse()
            .ok()
            .filter(|year| is_plain && YEARS.contains(year))
    }
}

/// One edition of an album, before its credits are asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edition {
    /// What [`CreditSource::release_credits`] takes.
    pub id: ExternalId,
    /// How it was put out.
    pub pressing: Pressing,
}

/// What a source says about one release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseCredits {
    /// The edition all of this is from. It may not be the one asked about,
    /// which the service may have merged into another.
    pub edition: ExternalId,
    /// The album it is an edition of, by the same service. A release that
    /// its service knows no album of has none.
    pub album: Option<ExternalId>,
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
    /// The artists the album is credited to, whichever its edition. They
    /// may be other than the release's own, and are the release's own where
    /// the source does not tell the two apart.
    pub album_artists: Vec<Contributor>,
    /// How it was put out.
    pub pressing: Pressing,
    /// Its tracks, in order across all its discs.
    pub tracks: Vec<Track>,
    /// How many of those are on each of its discs, in order. Empty where the
    /// source does not say, and in credits that were stored, which do not keep
    /// it.
    pub disc_tracks: Vec<usize>,
    /// Its credits, one for each the source has.
    pub credits: Vec<Credit>,
    /// The same album at other services.
    pub links: Vec<ExternalId>,
    /// What else it says.
    pub details: Details,
}

/// What a source says about a release that its credits do not need. It is kept.
/// Covers are looked for by its barcode, its media and its pictures, which a
/// [`PictureSource`](crate::PictureSource) may offer, and an album's page shows its labels,
/// genres and styles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Details {
    /// The barcode, as the source writes it.
    pub barcode: Option<String>,
    /// What each thing in the package is, such as `CD` or `Cassette`, in order.
    /// One is `None` where the source does not say, so that a release is only
    /// told to be all of one kind when each of them is stated to be. A source
    /// may name several of a kind once.
    pub media: Vec<Option<String>>,
    /// The title of each of those that has one, such as `Bonus Disc`. It is empty
    /// where the source tells none.
    pub media_titles: Vec<Option<String>>,
    /// Its pictures, in the source's order.
    pub pictures: Vec<Picture>,
    /// The labels it is on.
    pub labels: Vec<Label>,
    /// Its genres, in the source's words.
    pub genres: Vec<String>,
    /// Its styles, which say more than a genre, in the source's words.
    pub styles: Vec<String>,
}

/// A picture of a release that its source has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    /// Where the source has it, in its full size.
    pub address: String,
    /// How many pixels wide it is.
    pub width: u32,
    /// How many pixels high it is.
    pub height: u32,
    /// Whether the source has it as the main one.
    pub is_primary: bool,
}

/// A label that a release is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// Its name.
    pub name: String,
    /// The release's number there, as the source writes it. It may be a word
    /// that says there is none.
    pub catalogue_number: String,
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

/// What a source's credits are, and what else it tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditDescription {
    /// What its credits are evidence of.
    pub evidence: Evidence,
    /// The schemes [`ReleaseCredits::links`] may hold.
    pub supplies: &'static [&'static str],
    /// The version of how it reads its service's replies. It goes up
    /// whenever the same reply would read differently, so that credits an
    /// older one read can be told apart.
    pub reader_version: u32,
}

/// A service that knows who made a release.
pub trait CreditSource: fmt::Debug + Send + Sync {
    /// The allowance used by this web service, if it has one.
    #[cfg(feature = "client")]
    fn gate(&self) -> Option<&crate::client::Gate> {
        None
    }

    /// What it is, and the limits it keeps to.
    fn description(&self) -> &Description;

    /// What its credits are, and what else it tells.
    fn credit_description(&self) -> &'static CreditDescription;

    /// Whether this is an identifier that it can be asked by: in a scheme that
    /// it knows, and in that scheme's form.
    fn takes(&self, release: &ExternalId) -> bool;

    /// The address of the service's page about a release, for a person to
    /// open, if it has one.
    fn page(&self, _release: &ExternalId) -> Option<String> {
        None
    }

    /// Asks for a release's credits, once the service's limits and the
    /// requests ahead of it allow. `None` is an answer: the service has no
    /// such release. The client may have asked a few times before it returns
    /// an error. Nothing is sent again after that: it is the caller's to
    /// decide, by [`Error::retry_after`]. One that it does not
    /// [take](Self::takes) is refused, and nothing is sent.
    fn release_credits<'a>(
        &'a self,
        release: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseCredits>, Error>>;

    /// The editions it can list, if it lists any.
    fn editions(&self) -> Option<&dyn EditionSource> {
        None
    }

    /// Called at shutdown to interrupt network waits and refuse future requests.
    fn stop(&self) {}
}

/// A [`CreditSource`] that can list the editions of an album.
pub trait EditionSource: Send + Sync {
    /// The scheme of the albums it takes.
    fn album_scheme(&self) -> &'static str;

    /// Asks for every edition of an album, as
    /// [`CreditSource::release_credits`] asks for a release.
    fn editions_of<'a>(
        &'a self,
        album: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<Vec<Edition>>, Error>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn year_has_four_digits() {
        let year = Pressing::year_of;
        for date in ["1987", "1987-10", "1987-10-00"] {
            assert_eq!(year(date), Some(1987), "{date}");
        }
        assert_eq!((year("1000"), year("9999")), (Some(1000), Some(9999)));
        for date in [
            "", "0", "0000", "0999", "87", "987-10", "19870", "01987", "+987", "1987/10", "in 1987",
        ] {
            assert_eq!(year(date), None, "{date}");
        }
        for number in [0, 999, 10_000, 19_870] {
            assert_eq!(Pressing::new([], None, Some(number)).year, None, "{number}");
        }
    }
}
