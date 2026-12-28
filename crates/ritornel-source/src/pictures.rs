//! Which pictures an online service has, as plain observations, and the bytes
//! of one of them. Nothing here is chosen, kept or shown.

use std::fmt;

use crate::{BoxFuture, Description, Error, ExternalId, Priority, ReleaseCredits, SubjectKind};

/// What a picture is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureKind {
    /// The front of an album.
    AlbumCover,
    /// An artist or somebody credited, to show small, such as in a circle.
    ArtistPortrait,
    /// An artist, to show wide, such as across the top of their page.
    ArtistHeader,
}

/// What a picture was found by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PictureKey {
    /// A release, an album or an artist, by its ID at a service.
    Id(ExternalId),
    /// The barcode of a release. Its artist and title tell an answer about
    /// another album.
    Barcode {
        /// As the service that has the release writes it.
        barcode: String,
        /// Who the release is by.
        artist: String,
        /// The release's title.
        title: String,
    },
    /// An album's artist and title, and nothing surer.
    Names {
        /// Who the album is by.
        artist: String,
        /// The album's title.
        title: String,
    },
}

/// One picture that a source has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureOffer {
    /// What it is of.
    pub kind: PictureKind,
    /// What it was found by.
    pub found_by: PictureKey,
    /// The source's own name for this one picture, which tells it from every
    /// other that the source has.
    pub reference: String,
    /// Where it is, for [`PictureSource::download`].
    pub address: String,
    /// How many pixels wide and high the source says that it is, if it says.
    pub size: Option<(u32, u32)>,
    /// What is shown with it, where the source asks for that.
    pub credit: Option<PictureCredit>,
}

/// The credit that a source asks for beside its picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureCredit {
    /// The line to print.
    pub line: String,
    /// The page that it links to, if there is one.
    pub link: Option<String>,
}

/// What a picture's address answered with. Whether that is a picture is not
/// known yet, so its bytes are only had by `Download::decode`, which the
/// `client` feature adds. `Debug` shows how many there are.
#[derive(Clone, PartialEq, Eq)]
pub struct Download(pub(crate) Vec<u8>);

impl fmt::Debug for Download {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Download({} bytes)", self.0.len())
    }
}

/// Why a [`PictureSource`] answered with no usable offers for a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyOffers {
    /// The entity existed at the source, with no usable pictures.
    NoPictures,
    /// The source answered that no such entity exists (such as HTTP 404 or
    /// `no-such-entity`).
    NotFound,
    /// The entity at the source contradicted the subject's known [`SubjectKind`].
    KindMismatch {
        /// What the caller knew the subject to be.
        expected: SubjectKind,
        /// What the source classified the entity as.
        actual: SubjectKind,
    },
}

impl EmptyOffers {
    /// A stable lowercase label for structured diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoPictures => "no_pictures",
            Self::NotFound => "not_found",
            Self::KindMismatch { .. } => "kind_mismatch",
        }
    }
}

/// What a [`PictureSource`] answered for one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PictureOffers {
    /// One or more usable pictures, in the source's own order.
    Found(Vec<PictureOffer>),
    /// No usable pictures, with the structured reason why.
    Empty(EmptyOffers),
}

impl PictureOffers {
    /// Wraps `offers`, using [`EmptyOffers::NoPictures`] when empty.
    pub fn from_offers(offers: Vec<PictureOffer>) -> Self {
        if offers.is_empty() {
            Self::Empty(EmptyOffers::NoPictures)
        } else {
            Self::Found(offers)
        }
    }

    /// The offered pictures, or an empty list when none were found.
    pub fn into_offers(self) -> Vec<PictureOffer> {
        match self {
            Self::Found(offers) => offers,
            Self::Empty(_) => Vec::new(),
        }
    }

    /// The structured negative reason when no offers were returned.
    pub fn empty_reason(&self) -> Option<EmptyOffers> {
        match self {
            Self::Found(_) => None,
            Self::Empty(reason) => Some(*reason),
        }
    }
}

/// A service that has pictures of albums or of artists.
pub trait PictureSource: fmt::Debug + Send + Sync {
    /// The allowance used by this web service, if it has one.
    #[cfg(feature = "client")]
    fn gate(&self) -> Option<&crate::client::Gate> {
        None
    }

    /// What it is, and the limits it keeps to. Downloads keep to them too.
    fn description(&self) -> &Description;

    /// Whether it can be asked by this key.
    fn takes(&self, key: &PictureKey) -> bool;

    /// Asks which pictures it has by this key, once the service's limits and the
    /// requests ahead of it allow. They are in the service's own order, and none
    /// is an answer. A key that it does not [take](Self::takes) is refused, and
    /// nothing is sent.
    fn offers<'a>(
        &'a self,
        key: &'a PictureKey,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Vec<PictureOffer>, Error>>;

    /// Like [`offers`](Self::offers), passing the subject's known [`SubjectKind`]
    /// and returning a structured reason when no pictures are offered.
    fn offers_for<'a>(
        &'a self,
        key: &'a PictureKey,
        _expected: SubjectKind,
        priority: Priority,
    ) -> BoxFuture<'a, Result<PictureOffers, Error>> {
        Box::pin(async move {
            let offers = self.offers(key, priority).await?;
            Ok(PictureOffers::from_offers(offers))
        })
    }

    /// The pictures that this service told of when it was asked who made a
    /// release. Nothing is sent.
    fn offers_in(&self, _release: &ReleaseCredits) -> Vec<PictureOffer> {
        Vec::new()
    }

    /// Downloads an offered picture from the hosts that hold this service's
    /// pictures, with no credential. `None` is an answer: it is not there.
    fn download<'a>(
        &'a self,
        offer: &'a PictureOffer,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<Download>, Error>>;

    /// Whether an offer is stored as this source would not tell of it any more, so that
    /// what found it is asked again: one with this address, which may have been
    /// `dropped`. That is never so of what it tells of now, as it would be asked for
    /// ever.
    fn needs_refresh(&self, _address: &str, _is_dropped: bool) -> bool {
        false
    }

    /// Called at shutdown to interrupt network waits and refuse future requests.
    fn stop(&self) {}
}
