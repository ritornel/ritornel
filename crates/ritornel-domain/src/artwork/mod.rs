//! Which picture is shown for an album or an artist that has none of its own, or an
//! album that has only a small one, and what is to be asked or downloaded next to find it.
//! The order is in an [`ArtworkPolicy`]. See "Which cover comes first" in
//! docs/internals/plugins.md.

mod policy;
mod search;
#[cfg(test)]
mod tests;

use std::cmp::Reverse;

use serde::{Deserialize, Serialize};

pub use self::policy::{ArtworkPolicy, Rule, takes_suggestion};
use self::search::Search;
pub use self::search::may_show;

/// What a picture is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ArtworkRole {
    /// The cover of an album.
    #[serde(rename = "album_cover")]
    Cover,
    /// An artist, in a circle.
    #[serde(rename = "artist_portrait")]
    Portrait,
    /// An artist, across the top of their page.
    #[serde(rename = "artist_header")]
    Header,
    /// Somebody that an album credits, in a circle.
    #[serde(rename = "person_portrait")]
    Person,
}

impl ArtworkRole {
    /// Each of them.
    pub const ALL: [Self; 4] = [Self::Cover, Self::Portrait, Self::Header, Self::Person];

    /// Those of what the library has. Whoever is only credited is no part of it.
    pub const OF_LIBRARY: [Self; 3] = [Self::Cover, Self::Portrait, Self::Header];

    /// What it is stored by.
    pub fn name(self) -> &'static str {
        match self {
            Self::Cover => "album_cover",
            Self::Portrait => "artist_portrait",
            Self::Header => "artist_header",
            Self::Person => "person_portrait",
        }
    }

    /// The one of this name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.name() == name)
    }
}

/// What a source is asked by for the pictures of an album or an artist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    /// The release that the album is matched to.
    Release,
    /// The album that this release is an edition of.
    ReleaseGroup,
    /// The barcode of this release.
    Barcode,
    /// The album's own artist and title.
    Names,
    /// The release of another service that this one links to, and that was found
    /// to be the same album. Its pictures came with its credits, so nobody is
    /// asked for them.
    LinkedRelease,
    /// The artist, by their MusicBrainz ID.
    Artist,
    /// The Wikidata item that MusicBrainz links the artist to.
    Wikidata,
    /// The artist at another service, whom MusicBrainz links to or a credit there
    /// names.
    LinkedArtist,
}

impl KeyKind {
    const ALL: [Self; 8] = [
        Self::Release,
        Self::ReleaseGroup,
        Self::Barcode,
        Self::Names,
        Self::LinkedRelease,
        Self::Artist,
        Self::Wikidata,
        Self::LinkedArtist,
    ];

    /// Its name in the policy file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::ReleaseGroup => "release_group",
            Self::Barcode => "barcode",
            Self::Names => "names",
            Self::LinkedRelease => "linked_release",
            Self::Artist => "artist",
            Self::Wikidata => "wikidata",
            Self::LinkedArtist => "linked_artist",
        }
    }

    /// The one of this name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }

    /// Whether what is found by it goes with the match, which for an artist is their
    /// MusicBrainz ID.
    pub fn depends_on_match(self) -> bool {
        self != Self::Names
    }

    /// Whether what is found by it may be another edition's cover. That is only
    /// told, and changes nothing in the order.
    pub fn is_edition_unsure(self) -> bool {
        matches!(self, Self::ReleaseGroup | Self::Names)
    }
}

/// A cover whose longer side has fewer pixels is small. The files' own goes before all that
/// is found unless it is, and one that is found ends no search if it is.
/// `ritornel_store::small_own_cover!` says the same in SQL.
pub const MIN_OWN_COVER_PX: u32 = 300;

/// What a subject has of its own: the art of an album's files, or the portrait of an artist
/// in a picture folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnArt {
    /// Nothing, so whatever is found shows.
    None,
    /// A [small](MIN_OWN_COVER_PX) cover, which only one that is not small takes the place of.
    Small,
    /// A picture that nothing takes the place of, unless a listener says so.
    Usable,
}

impl OwnArt {
    /// That of an album whose files have a cover this wide and high. One of no known size is
    /// not small.
    pub fn of_cover(size: Option<(u32, u32)>) -> Self {
        match size {
            Some((width, height)) if width.max(height) < MIN_OWN_COVER_PX => Self::Small,
            _ => Self::Usable,
        }
    }
}

/// One way to look for a picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// The key of the source.
    pub source: String,
    /// What it is asked by.
    pub kind: KeyKind,
    /// Whether it names a release that is all cassettes. It comes after every
    /// other key, as its covers are cut for another shape.
    pub cassette_only: bool,
}

/// A key, and what is known by it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    /// The key.
    pub key: Key,
    /// What its source said.
    pub answer: Answer,
}

impl Asked {
    /// How many pixels its first usable picture has, where that is
    /// known. It only counts between rules that are
    /// [tried together](ArtworkPolicy::next_step).
    fn pixels(&self, role: ArtworkRole) -> Option<u64> {
        let Answer::There(offers) = &self.answer else {
            return None;
        };
        let mut offers = offers.iter();
        let first = offers.find(|of| {
            of.picture != Picture::Dropped
                && (role == ArtworkRole::Cover
                    || of.picture != Picture::Stored
                    || may_show(role, of.size, OwnArt::None))
        })?;
        let (width, height) = first.size?;
        Some(u64::from(width) * u64::from(height))
    }
}

/// What a source said when it was asked by a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// It was not asked yet.
    Unasked,
    /// It has these pictures, in its own order. A source that was asked and gave
    /// none is [`NotThere`](Self::NotThere), never an empty list here, which would
    /// not be asked again.
    There(Vec<Offered>),
    /// It has none, as it said at this time.
    NotThere {
        /// When, in Unix milliseconds.
        at_ms: i64,
    },
    /// It could not say, and is not to be asked again yet. Once it may be, the
    /// key is [`Unasked`](Self::Unasked).
    NotNow,
}

impl Answer {
    /// What is left of it once nobody may be asked: the pictures that are stored. No other
    /// can be had.
    pub fn kept(&self) -> Self {
        let offers = match self {
            Self::There(offers) => &offers[..],
            Self::Unasked | Self::NotThere { .. } | Self::NotNow => &[],
        };
        let offers = offers.iter().map(|of| Offered {
            picture: match of.picture {
                Picture::Stored => Picture::Stored,
                Picture::Pending | Picture::Dropped | Picture::NotNow => Picture::Dropped,
            },
            size: of.size,
        });
        Self::There(offers.collect())
    }
}

/// A picture that a source told of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offered {
    /// How far its download is.
    pub picture: Picture,
    /// How many pixels wide and high it is, where that is known: as the source says, or as
    /// it was when it was downloaded, also once its bytes are gone again.
    pub size: Option<(u32, u32)>,
}

/// How far the download of an offered picture is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picture {
    /// It was not tried yet.
    Pending,
    /// Its bytes are here.
    Stored,
    /// It can never be used: it is gone, too large, or no picture.
    Dropped,
    /// It could not be had, and is not to be tried again yet. Once it may be, it
    /// is [`Pending`](Self::Pending).
    NotNow,
}

/// One picture among those of the keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct At {
    /// The place of its key in the list that was given.
    pub key: usize,
    /// Its place in the answer to that key.
    pub offer: usize,
}

/// What is to be done next to find a picture to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextStep {
    /// Ask by the key at this place in the list that was given.
    Ask(usize),
    /// Download this picture.
    Download(At),
    /// Nothing until a service can be tried again.
    Wait,
    /// Nothing more. This is the picture, if there is one.
    Done(Option<At>),
}

/// A key where a rule has it. Keys of one rank are tried together.
struct Ranked<'k> {
    rank: (bool, usize),
    key: usize,
    asked: &'k Asked,
}

/// The picture that is shown is the first in the order of those that are stored, but for
/// what [`next_step`](Self::next_step) says of the covers of albums. The methods here take
/// the keys of an album or an artist in any order, and pass over one that no rule that is
/// on asks for.
impl ArtworkPolicy {
    /// Every offered picture in order: those of releases that are all cassettes
    /// last, then by the rule that found each, then as its source has them. Between
    /// rules that are tried together the larger picture goes first.
    pub fn in_order(&self, keys: &[Asked]) -> Vec<At> {
        let offers = self
            .ordered(keys)
            .into_iter()
            .flat_map(|Ranked { key, asked, .. }| {
                let count = match &asked.answer {
                    Answer::There(offers) => offers.len(),
                    Answer::Unasked | Answer::NotThere { .. } | Answer::NotNow => 0,
                };
                (0..count).map(move |offer| At { key, offer })
            });
        offers.collect()
    }

    /// Whether a picture of this size [may show](may_show) without anybody picking it.
    pub fn may_show(&self, size: Option<(u32, u32)>, own: OwnArt) -> bool {
        may_show(self.role(), size, own)
    }

    /// The picture to show, of those that are stored by now: what
    /// [`next_step`](Self::next_step) would come to without the others.
    pub fn automatic(&self, keys: &[Asked], own: OwnArt) -> Option<At> {
        let found = self.search((keys, own), true, |_| false);
        found.unwrap_or_default()
    }

    /// The next step down the list of the keys, in the order of
    /// [`in_order`](Self::in_order). It ends at the first picture that is stored and
    /// [may show](Self::may_show), and goes past a key only once that has nothing to give.
    /// So a service that fails is waited for, and no later one is asked in its place. Of
    /// rules that are tried together each has its first picture stored before it ends, as
    /// only then it is known which is the larger.
    ///
    /// For a subject with a [usable](OwnArt::Usable) picture of its own it comes to none.
    ///
    /// The cover of an album has three exceptions, all in `search.rs`:
    ///
    /// - A small one does not end the search. That goes on until there is a large one, and
    ///   comes to the largest that was found if there is none. Where the album's own is small,
    ///   it comes to none rather than to another small one.
    /// - A front of a source that has several, as the Cover Art Archive does, gives way
    ///   where it is not quite square to a square one among the next few by the same key.
    /// - One whose size is known is judged by that before it is downloaded, which it is only
    ///   if it is the one to show. So what the cache lost of the others stays lost.
    ///
    /// The key of a linked release is never to be [`Unasked`](Answer::Unasked):
    /// nobody can be asked by it. Its answer starts as what `ritornel-engine`'s
    /// `ArtworkKey::first_answer` says.
    pub fn next_step(&self, keys: &[Asked], own: OwnArt, now_ms: i64) -> NextStep {
        let is_due = |none_at: Option<i64>| none_at.is_none_or(|at| self.is_outdated(at, now_ms));
        let found = self.search((keys, own), false, is_due);
        found.map_or_else(|step| step, NextStep::Done)
    }

    /// When a source that had nothing is asked again first, of those that
    /// [`next_step`](Self::next_step) goes past on its way to the picture.
    pub fn asks_again_at(&self, keys: &[Asked]) -> Option<i64> {
        let mut again = Vec::new();
        // What it comes to is not asked here.
        let _ = self.search((keys, OwnArt::None), false, |none_at| {
            again.extend(none_at.map(|at| self.outdated_at(at)));
            none_at.is_none()
        });
        again.into_iter().min()
    }

    /// Goes down the list to the picture to show, or to the first step that `takes` ends it
    /// with. It is asked at each step that would tell more, with when the source said that it
    /// has nothing if it did, and the search goes on without those that it does not take.
    /// `only_stored` says to come to nothing else.
    fn search(
        &self,
        (keys, own): (&[Asked], OwnArt),
        only_stored: bool,
        takes: impl FnMut(Option<i64>) -> bool,
    ) -> Result<Option<At>, NextStep> {
        if own == OwnArt::Usable {
            return Ok(None);
        }
        let mut search = Search::new((self.role(), own), only_stored, takes);
        let mut last = None;
        for Ranked { rank, key, asked } in self.ordered(keys) {
            if search.is_over() && last != Some(rank) {
                break;
            }
            last = Some(rank);
            match &asked.answer {
                Answer::Unasked => search.step(NextStep::Ask(key), None)?,
                // Nobody was asked for the pictures of a linked release.
                Answer::NotThere { .. } if asked.key.kind == KeyKind::LinkedRelease => {}
                Answer::NotThere { at_ms } => search.step(NextStep::Ask(key), Some(*at_ms))?,
                Answer::NotNow => search.step(NextStep::Wait, None)?,
                Answer::There(offers) => search.go_through((key, &asked.key), offers)?,
            }
        }
        search.end()
    }

    /// The keys that a rule asks for, each with its place in the list: by rule, but
    /// those of releases that are all cassettes after all others.
    fn ordered<'k>(&self, keys: &'k [Asked]) -> Vec<Ranked<'k>> {
        let ranked = self.ranked_rules().flat_map(|(rank, rule)| {
            let keys = keys.iter().enumerate();
            let of_rule = keys.filter(move |(_, Asked { key, .. })| {
                (key.source.as_str(), key.kind) == (rule.source, rule.kind)
            });
            of_rule.map(move |(key, asked)| Ranked {
                rank: (asked.key.cassette_only, rank),
                key,
                asked,
            })
        });
        let mut ranked: Vec<_> = ranked.collect();
        // Stable, so that rules without a larger picture stay in their order.
        ranked.sort_by_key(|of| (of.rank, Reverse(of.asked.pixels(self.role()))));
        ranked
    }
}
