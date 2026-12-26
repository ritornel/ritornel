//! Which cover is shown for an album that has no art of its own, and what is to
//! be asked or downloaded next to find it. The order is in a [`ArtworkPolicy`].
//! See "Which cover comes first" in docs/internals/plugins.md.

mod policy;
#[cfg(test)]
mod tests;

use serde::Deserialize;

pub use self::policy::{ArtworkPolicy, Rule};

/// What a source is asked by for the covers of an album.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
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
}

impl KeyKind {
    /// Its name in the policy file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::ReleaseGroup => "release_group",
            Self::Barcode => "barcode",
            Self::Names => "names",
            Self::LinkedRelease => "linked_release",
        }
    }

    /// The one of this name.
    pub fn from_name(name: &str) -> Option<Self> {
        let all = [
            Self::Release,
            Self::ReleaseGroup,
            Self::Barcode,
            Self::Names,
            Self::LinkedRelease,
        ];
        all.into_iter().find(|kind| kind.name() == name)
    }

    /// Whether what is found by it goes when the match is refused.
    pub fn depends_on_match(self) -> bool {
        self != Self::Names
    }

    /// Whether what is found by it may be another edition's cover. That is only
    /// told, and changes nothing in the order.
    pub fn is_edition_unsure(self) -> bool {
        matches!(self, Self::ReleaseGroup | Self::Names)
    }
}

/// One way to look for the covers of an album.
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

/// A key of an album, and what is known by it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    /// The key.
    pub key: Key,
    /// What its source said.
    pub answer: Answer,
}

/// What a source said when it was asked by a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// It was not asked yet.
    Unasked,
    /// It has these pictures, in its own order. A source that was asked and gave
    /// none is [`NotThere`](Self::NotThere), never an empty list here, which would
    /// not be asked again.
    There(Vec<Picture>),
    /// It has none, as it said at this time.
    NotThere {
        /// When, in Unix milliseconds.
        at_ms: i64,
    },
    /// It could not say, and is not to be asked again yet. Once it may be, the
    /// key is [`Unasked`](Self::Unasked).
    NotNow,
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

/// One picture among those of an album's keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct At {
    /// The place of its key in the list that was given.
    pub key: usize,
    /// Its place in the answer to that key.
    pub offer: usize,
}

/// What is to be done next to find an album's cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextStep {
    /// Ask by the key at this place in the list that was given.
    Ask(usize),
    /// Download this picture.
    Download(At),
    /// Nothing until a service can be tried again.
    Wait,
    /// Nothing more. This is the cover, if there is one.
    Done(Option<At>),
}

/// The cover that is shown is the first in the order of those that are stored.
/// The methods here take an album's keys in any order, and pass over one that no
/// rule that is on asks for.
impl ArtworkPolicy {
    /// Every offered picture in order: those of releases that are all cassettes
    /// last, then by the rule that found each, then as its source has them.
    pub fn in_order(&self, keys: &[Asked]) -> Vec<At> {
        let offers = self.ordered(keys).flat_map(|(key, asked)| {
            let count = match &asked.answer {
                Answer::There(offers) => offers.len(),
                Answer::Unasked | Answer::NotThere { .. } | Answer::NotNow => 0,
            };
            (0..count).map(move |offer| At { key, offer })
        });
        offers.collect()
    }

    /// The cover to show, of the pictures that are stored by now.
    pub fn automatic(&self, keys: &[Asked]) -> Option<At> {
        let mut all = self.in_order(keys).into_iter();
        all.find(|at| match keys.get(at.key).map(|asked| &asked.answer) {
            Some(Answer::There(offers)) => offers.get(at.offer) == Some(&Picture::Stored),
            _ => false,
        })
    }

    /// The next step down the list of an album's keys, in the order of
    /// [`in_order`](Self::in_order). It ends at the first cover that is stored,
    /// and goes past a key only once that has nothing to give. So a service that
    /// fails is waited for, and no later one is asked in its place.
    ///
    /// The key of a linked release is never to be [`Unasked`](Answer::Unasked):
    /// nobody can be asked by it. Its answer starts as what `ritornel-engine`'s
    /// `ArtworkKey::first_answer` says.
    pub fn next_step(&self, keys: &[Asked], now_ms: i64) -> NextStep {
        for (key, asked) in self.ordered(keys) {
            match &asked.answer {
                Answer::Unasked => return NextStep::Ask(key),
                // Nobody was asked for the pictures of a linked release.
                Answer::NotThere { at_ms }
                    if asked.key.kind != KeyKind::LinkedRelease
                        && self.is_outdated(*at_ms, now_ms) =>
                {
                    return NextStep::Ask(key);
                }
                Answer::NotThere { .. } => {}
                Answer::NotNow => return NextStep::Wait,
                Answer::There(offers) => {
                    if let Some(step) = first_usable(key, offers) {
                        return step;
                    }
                }
            }
        }
        NextStep::Done(None)
    }

    /// When a source that had nothing is asked again first, of those that
    /// [`next_step`](Self::next_step) goes past on its way to the cover.
    pub fn asks_again_at(&self, keys: &[Asked]) -> Option<i64> {
        let passed = self.ordered(keys).map(|(key, asked)| match &asked.answer {
            Answer::NotThere { at_ms } => {
                let is_asked = asked.key.kind != KeyKind::LinkedRelease;
                Some(is_asked.then(|| self.outdated_at(*at_ms)))
            }
            Answer::There(offers) if first_usable(key, offers).is_none() => Some(None),
            Answer::Unasked | Answer::There(_) | Answer::NotNow => None,
        });
        passed.map_while(|of| of).flatten().min()
    }

    /// The keys that a rule asks for, each with its place in the list: by rule,
    /// but those of releases that are all cassettes after all others.
    fn ordered<'k>(&self, keys: &'k [Asked]) -> impl Iterator<Item = (usize, &'k Asked)> {
        let by_rule = self.rules().flat_map(|rule| {
            let keys = keys.iter().enumerate();
            keys.filter(move |(_, Asked { key, .. })| {
                (key.source.as_str(), key.kind) == (rule.source, rule.kind)
            })
        });
        let (last, first): (Vec<_>, Vec<_>) =
            by_rule.partition(|(_, asked)| asked.key.cassette_only);
        first.into_iter().chain(last)
    }
}

/// What to do about the first picture of a key that was not dropped, if any.
fn first_usable(key: usize, offers: &[Picture]) -> Option<NextStep> {
    let mut offers = offers.iter().enumerate();
    offers.find_map(|(offer, picture)| {
        let at = At { key, offer };
        match picture {
            Picture::Pending => Some(NextStep::Download(at)),
            Picture::Stored => Some(NextStep::Done(Some(at))),
            Picture::Dropped => None,
            Picture::NotNow => Some(NextStep::Wait),
        }
    })
}
