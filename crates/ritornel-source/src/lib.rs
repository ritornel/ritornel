//! The traits a plugin implements, and what it hands the core through them.
//! See "Traits and storage boundary" in docs/internals/plugins.md.
//!
//! [`HistorySource`] brings plays in from elsewhere, under
//! its own history endpoint, through the one ingest call; Last.fm
//! (`ritornel-lastfm`) is the first. [`Catalogue`] answers questions about
//! what the files are, such as which releases a CD's disc ID belongs to;
//! MusicBrainz (`ritornel-musicbrainz`) is the first. [`CreditSource`] says
//! who made a release; MusicBrainz is one, and Discogs (`ritornel-discogs`)
//! another. One that can list an album's editions gives an
//! [`EditionSource`] too. [`DiscSource`] says which releases have a CD, as
//! observations to identify an album by, where a catalogue's reply is kept
//! to correct the library by; MusicBrainz is the first. [`AlbumSource`] finds
//! albums by their names, and gives the editions of one, for the same use.
//! [`PictureSource`] lists pictures of an album or artist and downloads them.
//! The Cover Art Archive (in `ritornel-musicbrainz`), iTunes (`ritornel-itunes`),
//! Discogs, Fanart.tv (`ritornel-fanarttv`), TheAudioDB (`ritornel-theaudiodb`)
//! and Wikimedia Commons (`ritornel-wikimedia`) implement it.
//!
//! A history source reads its format and hands over each record as it was
//! read with the facts it took from it. The core stores both, so a rebuild
//! never needs the plugin. A plugin never writes anything itself: the core
//! gives a history source a [`Sink`], which writes what it is handed in one
//! transaction with the cursor that says how far the source has read. A
//! catalogue returns each reply to a [`Question`] as it came, and the core
//! keeps it and reads it. The other sources read their service's replies
//! themselves, and hand over plain observations of one shape whatever the
//! service.
//!
//! No trait here is stable: "Traits and storage boundary" in
//! docs/internals/plugins.md calls none stable until two plugins have used it.
//! Two implement [`CreditSource`], and the server asks both.

mod albums;
#[cfg(feature = "client")]
pub mod client;
mod credits;
mod discs;
#[cfg(any(test, feature = "fake"))]
pub mod fake;
mod pictures;
#[cfg(feature = "client")]
mod platform;
#[cfg(feature = "client")]
pub mod secret;
mod subjects;

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

pub use albums::{AlbumReleases, AlbumSource, FoundRelease, SearchPage};
pub use credits::{
    Contributor, Credit, CreditDescription, CreditSource, Details, Edition, EditionSource,
    Evidence, ExternalId, Label, Picture, Pressing, Qualifier, ReleaseCredits, Role, Scope, Track,
    TrackKind, class, is_mbid,
};
pub use discs::{CloseReleases, DiscRelease, DiscSource, Medium, Toc};
pub use pictures::{
    Download, EmptyOffers, PictureCredit, PictureKey, PictureKind, PictureOffer, PictureOffers,
    PictureSource,
};
pub use subjects::{SubjectKind, SubjectLinks, SubjectSource, is_placeholder, is_wikidata_id};

/// A boxed `Send` future returned by async plugin trait methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a source says a play was of, as text. It is all a source with no
/// files can say, and it is what a play of it is matched to the library by.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrackText {
    /// The artist, as the source spells it.
    pub artist: String,
    /// The album, when the source names one.
    pub album: Option<String>,
    /// The title.
    pub title: String,
}

/// The identifiers a source attaches to a record. They support a match and
/// never make one alone ("Scrobble matching" in docs/internals/identity.md).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identifiers {
    /// The artist's MusicBrainz ID, as the source gives it.
    pub artist_mbid: Option<String>,
    /// The album's.
    pub album_mbid: Option<String>,
    /// The track's.
    pub track_mbid: Option<String>,
}

/// One play a history source read: the record as it came, and the facts
/// taken from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRecord {
    /// Its key at its source: unique there, made from what the record says
    /// and never from a clock of ours, so that reading it again gives the
    /// same key.
    pub source_key: Vec<u8>,
    /// When it was played, as the source dates it, in Unix milliseconds
    /// UTC.
    pub played_at_ms: i64,
    /// What it was of.
    pub track: TrackText,
    /// What the source identified it by.
    pub ids: Identifiers,
    /// The record exactly as it was read.
    pub payload_json: String,
}

/// A stretch of time a source read whole: every record it holds from
/// `from_ms`, included, to `to_ms`, not included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    /// The start, in Unix milliseconds UTC.
    pub from_ms: i64,
    /// The end, not included.
    pub to_ms: i64,
}

/// What a source hands the core to store at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    /// Every record the source holds in `span`.
    pub records: Vec<ImportRecord>,
    /// The stretch they are all of.
    pub span: Span,
    /// How far the source has read once this batch is stored, in a form
    /// only the source reads. It is stored with the records, in the same
    /// transaction, and handed back by [`Sink::cursor`].
    pub cursor: String,
}

/// What became of a batch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stored {
    /// Records that were new, and are now stored.
    pub new: u64,
    /// Records stored before for the span that the source no longer
    /// holds. They stay: a record is never removed.
    pub gone: u64,
    /// Of those, the ones a full read found an earlier read stored twice,
    /// in place of another record of the same second it missed. Each is
    /// left out of the plays, and stays. None on a read that is not full.
    pub set_aside: u64,
}

/// A track the listener marked as loved at a source, with when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Love {
    /// The artist, as the source spells it.
    pub artist: String,
    /// The title.
    pub title: String,
    /// When it was loved, in Unix milliseconds UTC.
    pub loved_at_ms: i64,
}

/// What became of the loved tracks, as the list stands now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LovesStored {
    /// Tracks in the list.
    pub loved: u64,
    /// Loves that were not stored before.
    pub new: u64,
    /// Loves stored before that the list no longer has, now cleared.
    pub cleared: u64,
}

/// How far a sync has got, for whoever is watching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    /// Records read so far.
    pub read: u64,
    /// Records the source says there are to read, once it knows.
    pub total: Option<u64>,
    /// What it is doing.
    pub label: Option<String>,
}

/// What a sync did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Synced {
    /// Records read.
    pub read: u64,
    /// Of those, the ones that were new.
    pub new: u64,
    /// Records stored before that the source no longer holds.
    pub gone: u64,
    /// How many records the source holds in all, when it said.
    pub source_total: Option<u64>,
    /// Whether every stretch read held as many records as the source had
    /// counted in it. Where not, a record missing from what was read may
    /// still be the source's.
    pub as_counted: bool,
    /// The loved tracks, when the source has them.
    pub loves: Option<LovesStored>,
    /// Whether it stopped early because it was asked to. What it stored
    /// stays, and the next sync carries on from there.
    pub stopped: bool,
}

/// Where a source writes, and what it asks of the core.
pub trait Sink: Send {
    /// The cursor the last stored batch left, if any batch is stored.
    fn cursor(&mut self) -> Result<Option<String>, Error>;
    /// Stores a batch and its cursor, in one transaction. A record stored
    /// before writes nothing, and a batch with nothing new moves no cursor
    /// and writes nothing, but what the core sets aside, or lifts, on a full
    /// read.
    fn commit(&mut self, batch: Batch) -> Result<Stored, Error>;
    /// Makes the stored loved tracks the list as it stands now.
    fn loves(&mut self, loves: Vec<Love>) -> Result<LovesStored, Error>;
    /// Says how far the sync has got.
    fn progress(&mut self, progress: Progress);
    /// Whether the sync should stop at the next point where it can.
    fn stopping(&self) -> bool;
}

/// Something that brings plays in from elsewhere: Last.fm, later a device's
/// log.
pub trait HistorySource: Send + Sync {
    /// Reads what is new since the sink's cursor, and hands it to the sink
    /// a batch at a time. With `full` it reads everything again; what is
    /// stored already writes nothing.
    fn sync<'a>(
        &'a self,
        sink: &'a mut dyn Sink,
        full: bool,
    ) -> BoxFuture<'a, Result<Synced, Error>>;
}

/// What a [`Catalogue`], [`CreditSource`], [`DiscSource`], [`AlbumSource`] or
/// [`PictureSource`] is, and the limits its service sets a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Description {
    /// Its stable key, which the core stores its replies under, such as
    /// `musicbrainz`.
    pub key: &'static str,
    /// Its name as a listener reads it, such as `MusicBrainz`.
    pub name: &'static str,
    /// The least time between the starts of two requests.
    pub pace: Duration,
    /// The most requests under way at once.
    pub concurrency: usize,
    /// How long the service is left alone when it refuses a request and does
    /// not say how long: after its first refusal in a row, its second, and so
    /// on. The last is for every one after it.
    pub backoff: &'static [Duration],
}

/// How long a listener's request waits at most before it is sent.
pub const LISTENER_WAITS: Duration = Duration::from_secs(20);

/// Who waits for an answer. A service's client gives its next request to the
/// first, in this order, that has one waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// Asked explicitly by a listener.
    Interactive,
    /// An album or artist in view.
    InView,
    /// Nobody: work the core does by itself.
    Background,
}

/// One question a catalogue is asked.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Question {
    /// What kind of question: `disc`, a CD's disc ID.
    pub kind: &'static str,
    /// What it is about: the disc ID.
    pub key: String,
    /// What the reply is asked to include, as the catalogue names it. The
    /// same question with other inclusions is another question.
    pub includes: &'static str,
}

/// What a catalogue replied. A catalogue that does not know the thing asked
/// about replies too: that is an answer, not a failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// The HTTP status: 200, or 404 for nothing found.
    pub status: u16,
    /// The JSON body: verbatim for a single-page reply, or with paged
    /// `releases` merged into one reply.
    pub body: String,
}

/// Something that knows what music is: MusicBrainz. It only fetches. What
/// its replies say is read by the core, so that a reply kept once can be
/// read again without the plugin or the network.
pub trait Catalogue: fmt::Debug + Send + Sync {
    /// The allowance used by this web service, if it has one.
    #[cfg(feature = "client")]
    fn gate(&self) -> Option<&crate::client::Gate> {
        None
    }

    /// What it is, and the limits it keeps to.
    fn description(&self) -> &Description;
    /// The question about a CD with this disc ID, as this catalogue asks it.
    fn disc(&self, disc_id: &str) -> Question;
    /// Asks a question and returns the reply, once the catalogue's limits
    /// and the requests ahead of it allow. A failure is an error of the
    /// source: the catalogue could not be reached, was busy, or refused.
    /// The client may have asked a few times by then. Nothing is sent again
    /// after the error: that is the caller's to decide, by
    /// [`Error::retry_after`].
    fn ask<'a>(
        &'a self,
        question: &'a Question,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Reply, Error>>;

    /// Called at shutdown to interrupt network waits and refuse future requests.
    fn stop(&self) {}
}

/// Why a sync or a question failed. `Display` is one line that is safe to
/// log: it never holds a credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    message: String,
    /// Whether it may only be the moment that is wrong.
    busy: bool,
    retry_after: Option<Duration>,
    lasting: Option<Lasting>,
}

/// What asking the same again later would not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lasting {
    /// `sent` says whether the service itself refused it.
    Held {
        sent: bool,
    },
    /// No connection came about for the first request, so nobody was asked anything.
    Unreached,
    Denied,
    Unreadable,
    TooLarge,
}

/// What failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The source: it could not be reached, or what it said was wrong.
    Source,
    /// The core, storing what it was handed.
    Sink,
}

impl Error {
    /// The request is on hold, for this long if that is known: the hub or the
    /// service's cooldown is in its way.
    pub fn held(retry_after: Option<Duration>) -> Self {
        Self {
            lasting: Some(Lasting::Held { sent: false }),
            busy: retry_after.is_some(),
            retry_after,
            ..Self::source("lookup on hold")
        }
    }

    /// Whether the request is to be asked again once [`retry_after`](Self::retry_after)
    /// is over. Also the one whose refusal began the cooldown is on hold, so none
    /// of them is a failure of what was asked for.
    pub fn is_held(&self) -> bool {
        matches!(self.lasting, Some(Lasting::Held { .. }))
    }

    /// An error of the source.
    pub fn source(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Source,
            message: message.into(),
            busy: false,
            retry_after: None,
            lasting: None,
        }
    }

    /// An error of a source that is busy, with how long it is until it can
    /// be asked again, if that is known.
    pub fn busy(message: impl Into<String>, retry_after: Option<Duration>) -> Self {
        Self {
            busy: true,
            retry_after,
            ..Self::source(message)
        }
    }

    /// An error of a source that refuses whoever asks, whatever they ask for:
    /// their credential is wrong or missing.
    pub fn denied(message: impl Into<String>) -> Self {
        Self {
            lasting: Some(Lasting::Denied),
            ..Self::source(message)
        }
    }

    /// An error of a source that replied in full, with what its reader cannot
    /// read. The same reader will not read it another time either.
    pub fn unreadable(message: impl Into<String>) -> Self {
        Self {
            lasting: Some(Lasting::Unreadable),
            ..Self::source(message)
        }
    }

    /// An error of the sink.
    pub fn sink(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Sink,
            message: message.into(),
            busy: false,
            retry_after: None,
            lasting: None,
        }
    }

    /// What failed.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Whether the source was busy, failed for the moment or did not answer in
    /// time, so that asking again later may do.
    pub fn is_busy(&self) -> bool {
        self.busy
    }

    /// How long it is until a busy source can be asked again, counted from
    /// this failure. `None` when that is not known.
    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }

    /// Whether the source refuses whoever asks, so that nothing else is worth
    /// asking for either.
    pub fn is_denied(&self) -> bool {
        self.lasting == Some(Lasting::Denied)
    }

    /// Whether the reply came and cannot be read by this version of its reader.
    pub fn is_unreadable(&self) -> bool {
        matches!(self.lasting, Some(Lasting::Unreadable | Lasting::TooLarge))
    }

    /// Whether no connection to the source came about, for this or for any request of the
    /// same operation before it. Mostly this machine has no network.
    pub fn is_unreached(&self) -> bool {
        self.lasting == Some(Lasting::Unreached)
    }

    /// Whether the reply exceeded the caller's byte allowance.
    pub fn is_too_large(&self) -> bool {
        self.lasting == Some(Lasting::TooLarge)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}
