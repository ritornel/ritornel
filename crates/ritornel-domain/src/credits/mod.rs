//! Merges what online sources say about who made an album: who, in which
//! class of work, and on which of the listener's tracks. It knows no source
//! by name, and names, titles and identifiers are all it goes by. See
//! docs/internals/album-credits.md.

mod page;
mod people;
mod rule;
mod titles;

use std::collections::{BTreeMap, BTreeSet};

pub use self::page::{Entry, EntryRole, Heading, Page, Section, Words, arrange};
use self::people::{Identities, Mentions};
use self::rule::{Album, Decided, Edition, STUDIO, Sheet, Titles, add, class_credits};
use self::titles::{distinct, match_titles, name_form, normalise};
use crate::identify::Identifier;

/// What a source says about one release.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Release {
    /// What the release is called there. Its scheme tells one source from
    /// another.
    pub id: Identifier,
    /// The artists the album is credited to.
    pub acts: Vec<Person>,
    /// The lines of its track list, in order.
    pub tracks: Vec<Track>,
    /// Its credits.
    pub credits: Vec<Credit>,
}

/// Somebody, as one credit names them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Person {
    /// Their identifier, if the source gives one.
    pub id: Option<Identifier>,
    /// Their own name at the source.
    pub name: String,
    /// The name printed in this credit.
    pub printed: String,
    /// Whether the source has them for nobody in particular, as it may have
    /// an artist called "Traditional".
    pub placeholder: bool,
}

/// One line of a track list.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Track {
    /// Its title.
    pub title: String,
    /// Whether it is a heading, and no track of the list.
    pub heading: bool,
}

/// One credit.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Credit {
    /// Who.
    pub person: Person,
    /// The class of work, as an open word.
    pub class: String,
    /// What they did. The merge goes by the class alone.
    pub role: Role,
    /// On what: places in the release's own track list.
    pub scope: Scope,
}

/// What somebody did, in the source's own words.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Role {
    /// The role, such as `Guitar`, or a type of role, such as `instrument`.
    pub name: String,
    /// What the source adds to it.
    pub qualifiers: Vec<Qualifier>,
}

/// One thing a source adds to a role.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Qualifier {
    /// The qualifier, such as `Lead` or `violin`.
    pub name: String,
    /// The text given with it, if any.
    pub value: Option<String>,
}

/// What a credit is for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    /// The whole album.
    Album,
    /// These tracks, by place from 0. None means that the credit is for
    /// tracks, but not which: that is never the whole album.
    Tracks(Vec<usize>),
}

/// What tells one person from another. Two keys are two people, whatever
/// their names.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    /// An identifier at a service.
    Id(Identifier),
    /// The plain form of the name of somebody without one.
    Name(String),
}

/// Somebody that the album credits in one class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credited {
    /// What they are known by: one key, or two for somebody that two sources
    /// name and that were taken for one person. That is by their name, and on
    /// this album alone: two keys here are no proof that they are one person.
    pub keys: Vec<Key>,
    /// The name to print.
    pub name: String,
    /// Whether somebody else prints the same name, whom the album credits in a
    /// class that a page shows.
    pub same_name: bool,
    /// Whether they stand for nobody in particular.
    pub placeholder: bool,
    /// On which of the listener's tracks.
    pub scope: Scope,
    /// What credited them in this class.
    pub basis: Basis,
    /// Every credit that was taken to be of them: those of editions, by the
    /// identifier, and then those of recordings. They are of any class, and
    /// of any edition given, also one that had no say in this.
    pub credits: Vec<SourceCredit>,
}

/// What credited somebody in a class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Basis {
    /// The editions with the album's track list.
    Compatible,
    /// All of the editions, as those had nobody.
    Editions,
    /// The evidence of recordings.
    Recordings,
}

/// What a release is evidence of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Evidence {
    /// What one edition prints.
    Edition,
    /// Who made the recordings.
    Recordings,
}

/// Where a credit came from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceCredit {
    /// What its release was given as evidence of.
    pub evidence: Evidence,
    /// The [`Release::id`].
    pub release: Identifier,
    /// The credit's place in [`Release::credits`], from 0.
    pub place: usize,
}

/// Who is credited in each class that has anybody.
pub type Credits = BTreeMap<String, Vec<Credited>>;

impl Person {
    /// `None` for somebody without an identifier or a name to go by.
    fn key(&self) -> Option<Key> {
        let id = self.id.clone().map(Key::Id);
        id.or_else(|| name_form(&self.name).map(Key::Name))
    }
}

/// Merges what sources say into the credits of an album whose tracks have
/// these titles, in order.
///
/// `editions` are evidence of what was printed, and they vote. `recordings`
/// is a release that is evidence of who made the recordings, whatever an
/// edition prints. A credit of its for a recording is on every track that
/// holds it.
///
/// The order of the editions, and of credits and artists in any release,
/// changes nothing but the places in [`Credited::credits`].
pub fn merge(titles: &[&str], editions: &[Release], recordings: Option<&Release>) -> Credits {
    let sources = Sources::new(titles, editions, recordings);
    let Sources { listed, ours, .. } = &sources;
    let editions: Vec<&Release> = sources.editions.iter().map(|(of, _)| *of).collect();
    let recordings = sources.recordings.as_ref().map(|(of, _)| *of);
    let identities = Identities::new(&editions, recordings);

    let sheets = sources.editions.iter().map(|(release, lines)| Edition {
        sheet: lines.sheet(release, &identities),
        compatible: lines.all,
    });
    let sheets: Vec<Edition> = sheets.collect();
    let recorded = sources.recordings.as_ref();
    let mut recorded = recorded
        .map(|(release, lines)| lines.sheet(release, &identities))
        .unwrap_or_default();

    let classes: BTreeSet<&str> = sheets
        .iter()
        .flat_map(|edition| edition.sheet.keys())
        .map(String::as_str)
        .chain(STUDIO)
        .collect();
    let album = Album {
        acts: identities.acts(&editions, recordings),
        placeholders: identities.placeholders(&editions, recordings),
        titles: ours.len(),
    };
    let mut merged: BTreeMap<String, Decided> = BTreeMap::new();
    for class in classes {
        let recorded = recorded.remove(class).unwrap_or_default();
        let people = class_credits(class, &sheets, recorded, &album);
        if !people.is_empty() {
            merged.insert(class.to_owned(), people);
        }
    }

    let credited: BTreeSet<Key> = merged.values().flat_map(|of| of.keys().cloned()).collect();
    // One who is on no page is not somebody else of the name there.
    let shown = merged.iter().filter(|(class, _)| page::is_shown(class));
    let shown: BTreeSet<Key> = shown.flat_map(|(_, of)| of.keys().cloned()).collect();
    let mentions = Mentions::new(&credited, &identities, &editions, recordings);
    let names = mentions.names(&shown);
    let is_shared = |key: &Key| {
        let others = names.get(mentions.name(key)).copied().unwrap_or_default();
        others > usize::from(shown.contains(key))
    };
    let classes = merged.into_iter().map(|(class, people)| {
        let people = people.iter().map(|(key, (titles, basis))| Credited {
            keys: identities.keys(key),
            name: mentions.name(key).to_owned(),
            same_name: is_shared(key),
            placeholder: album.placeholders.contains(key),
            scope: scope(titles, ours, listed),
            basis: *basis,
            credits: mentions.credits(key),
        });
        (class, people.collect())
    });
    classes.collect()
}

/// What sources say about an album, on its own titles.
struct Sources<'a> {
    /// The plain form of each track's title.
    listed: Vec<String>,
    /// Those titles, once each.
    ours: Vec<String>,
    /// Each edition once.
    editions: Vec<(&'a Release, Lines)>,
    recordings: Option<(&'a Release, Lines)>,
}

impl<'a> Sources<'a> {
    fn new(titles: &[&str], editions: &'a [Release], recordings: Option<&'a Release>) -> Self {
        let listed: Vec<String> = titles.iter().map(|title| normalise(title)).collect();
        let ours = distinct(&listed);
        let on_ours = |release: &'a Release| (release, Lines::new(release, &ours));
        let editions = each_once(editions).into_iter().map(on_ours).collect();
        // One with none of the titles is of other recordings, and says nothing.
        let recordings = recordings.map(on_ours);
        let recordings = recordings.filter(|(_, lines)| lines.titles.iter().any(Option::is_some));
        Self {
            listed,
            ours,
            editions,
            recordings,
        }
    }
}

/// The listener's tracks that have these of `ours`, the album's titles, where
/// `listed` is the title of each track.
fn scope(titles: &Titles, ours: &[String], listed: &[String]) -> Scope {
    let Some(titles) = titles else {
        return Scope::Album;
    };
    let named: BTreeSet<&String> = titles.iter().filter_map(|at| ours.get(*at)).collect();
    let tracks = listed.iter().enumerate();
    let on = tracks.filter(|(_, title)| named.contains(title));
    Scope::Tracks(on.map(|(place, _)| place).collect())
}

/// Each edition once, by its identifier. A source may have changed one in
/// between, and of two that differ the same one is kept in any order. What
/// somebody did decides only between two that are the same but for that.
fn each_once(editions: &[Release]) -> Vec<&Release> {
    let without_roles = |release: &Release| {
        let mut release = release.clone();
        for credit in &mut release.credits {
            credit.role = Role::default();
        }
        release
    };
    // By what it says first, and then by the order that it says it in.
    let said = |release: &Release| {
        let mut said = without_roles(release);
        said.acts.sort();
        for credit in &mut said.credits {
            if let Scope::Tracks(places) = &mut credit.scope {
                places.sort_unstable();
                places.dedup();
            }
        }
        said.credits.sort();
        (said, without_roles(release))
    };
    let mut kept: BTreeMap<&Identifier, &Release> = BTreeMap::new();
    for release in editions {
        kept.entry(&release.id)
            .and_modify(|known| {
                if (said(release), release) < (said(known), *known) {
                    *known = release;
                }
            })
            .or_insert(release);
    }
    kept.into_values().collect()
}

/// The lines of a release's track list, as the listener's titles.
struct Lines {
    /// The title that each line is, by place. A heading is the track of its
    /// name, if there is one.
    titles: Vec<Option<usize>>,
    /// Whether the two lists are the same, apart from headings.
    all: bool,
}

impl Lines {
    fn new(release: &Release, ours: &[String]) -> Self {
        let titles: Vec<String> = release
            .tracks
            .iter()
            .map(|track| normalise(&track.title))
            .collect();
        let tracks = release.tracks.iter().zip(&titles);
        let list = distinct(tracks.filter(|(of, _)| !of.heading).map(|(_, title)| title));
        let matches = match_titles(ours, &list);
        Self {
            titles: titles.iter().map(|of| matches.get(of).copied()).collect(),
            all: matches.len() == ours.len() && matches.len() == list.len(),
        }
    }

    /// The listener's titles that a credit is on, or `None` if it is for
    /// other tracks than theirs. When the source could not say which tracks,
    /// it is on no titles.
    fn place(&self, scope: &Scope) -> Option<Titles> {
        let Scope::Tracks(places) = scope else {
            return Some(None);
        };
        let titles = places.iter().filter_map(|place| *self.titles.get(*place)?);
        let titles: BTreeSet<usize> = titles.collect();
        (!titles.is_empty() || places.is_empty()).then_some(Some(titles))
    }

    /// The release's credits, on the listener's titles.
    fn sheet<'a>(&self, release: &'a Release, identities: &Identities<'a>) -> Sheet {
        let mut sheet = Sheet::new();
        for credit in &release.credits {
            let Some(key) = identities.key(release, &credit.person) else {
                continue;
            };
            let Some(titles) = self.place(&credit.scope) else {
                continue;
            };
            add(sheet.entry(credit.class.clone()).or_default(), key, titles);
        }
        sheet
    }
}

#[cfg(test)]
mod tests;
