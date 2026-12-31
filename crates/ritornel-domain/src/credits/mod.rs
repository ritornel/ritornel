//! Merges what online sources say about who made an album: who, in which
//! class of work, and on which of the listener's tracks. It knows no source
//! by name, and names, titles and identifiers are all it goes by. See
//! docs/internals/album-credits.md.

mod page;
mod people;
mod rule;
mod titles;

use std::collections::{BTreeMap, BTreeSet};

pub use self::page::{
    BandLineup, BandMember, Entry, EntryRole, Heading, Page, PersonSignals, Section, Words, arrange,
};
use self::people::{Identities, Mentions};
use self::rule::{Album, Decided, Edition, On, PACKAGE, STUDIO, Sheet, add, class_credits};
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

/// What is verified of an artist, whoever says so. An album's evidence seldom has
/// it: one source does not give another's identifiers, nor tell a band from a
/// person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// The identifier that this is known of.
    pub id: Identifier,
    /// Those that they have at other services.
    pub links: Vec<Identifier>,
    /// Whether `id` is known to be of a group, and not of one person.
    pub is_group: bool,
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
    /// What they are known by: one key, or several for somebody that several
    /// sources name and that were taken for one person. That may be by their
    /// name, on this album alone: two keys here are no proof that they are one
    /// person.
    pub keys: Vec<Key>,
    /// The name to print.
    pub name: String,
    /// Whether somebody else prints the same name, whom the album credits in a
    /// class that a page shows.
    pub same_name: bool,
    /// Whether they stand for nobody in particular.
    pub placeholder: bool,
    /// Whether the album is by them, and they are a group.
    pub is_band: bool,
    /// On which of the listener's tracks, by everything that credits them.
    pub scope: Scope,
    /// On which of those by the editions alone. It is `scope` for somebody whom
    /// only recordings credit.
    pub printed: Scope,
    /// What credited them in this class. It is the editions where recordings do
    /// as well.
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
    /// All of the editions, as those had nobody, or as it is work on a pressing.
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
/// holds it. Work on a pressing counts whatever tracks its edition has, so the caller
/// leaves it out of editions that are neither the album's own nor have its tracks. The
/// release of `recordings` may be an edition for that work alone, and is no other.
/// `verified` is what is known of the artists in either. What is of
/// nobody here changes nothing.
///
/// The order of the editions, and of credits and artists in any release,
/// changes nothing but the places in [`Credited::credits`].
pub fn merge(
    titles: &[&str],
    editions: &[Release],
    recordings: Option<&Release>,
    verified: &[Verified],
) -> Credits {
    let sources = Sources::new(titles, editions, recordings);
    // That release may be among the editions too, for its work on a pressing alone.
    let printed = sources.editions.iter();
    let printed = printed.filter(|(of, _)| recordings.is_none_or(|own| own.id != of.id));
    let matching: Vec<bool> = printed.map(|(_, lines)| lines.all).collect();
    let editions: Vec<&Release> = sources.editions.iter().map(|(of, _)| *of).collect();
    let recordings = sources.recordings.as_ref().map(|(of, _)| *of);
    let identities = Identities::new(&editions, recordings, verified);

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
        .chain(PACKAGE)
        .collect();
    let acts = identities.acts(&editions, recordings);
    let groups = identities.groups(verified);
    let album = Album {
        bands: acts.intersection(&groups).cloned().collect(),
        placeholders: identities.placeholders(&editions, recordings),
        tracks: titles.len(),
        is_unmatched: !matching.is_empty() && !matching.contains(&true),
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
    let printed = sources.editions.iter().map(|(of, lines)| (*of, lines.all));
    let mentions = Mentions::new(&credited, &identities, printed, recordings);
    let names = mentions.names(&shown);
    let is_shared = |key: &Key| {
        let others = names.get(mentions.name(key)).copied().unwrap_or_default();
        others > usize::from(shown.contains(key))
    };
    let classes = merged.into_iter().map(|(class, people)| {
        let people = people.into_iter().map(|(key, of)| Credited {
            keys: identities.keys(&key),
            name: mentions.name(&key).to_owned(),
            same_name: is_shared(&key),
            placeholder: album.placeholders.contains(&key),
            is_band: album.bands.contains(&key),
            scope: scope(of.on),
            printed: scope(of.printed),
            basis: of.basis,
            credits: mentions.credits(&key),
        });
        (class, people.collect())
    });
    classes.collect()
}

/// Whether a release has the tracks of an album with these titles, and no others.
pub fn is_compatible(titles: &[&str], release: &Release) -> bool {
    let titles: Vec<String> = titles.iter().map(|title| normalise(title)).collect();
    Lines::new(release, &titles).all
}

/// What sources say about an album, on its own tracks.
struct Sources<'a> {
    /// How many tracks it has.
    tracks: usize,
    /// Each edition once.
    editions: Vec<(&'a Release, Lines)>,
    recordings: Option<(&'a Release, Lines)>,
}

impl<'a> Sources<'a> {
    fn new(titles: &[&str], editions: &'a [Release], recordings: Option<&'a Release>) -> Self {
        let ours: Vec<String> = titles.iter().map(|title| normalise(title)).collect();
        let on_ours = |release: &'a Release| (release, Lines::new(release, &ours));
        let editions = each_once(editions).into_iter().map(on_ours).collect();
        // One with none of the titles is of other recordings, and says nothing.
        let recordings = recordings.map(on_ours);
        let recordings = recordings.filter(|(_, lines)| lines.on.iter().any(|on| !on.is_empty()));
        Self {
            tracks: ours.len(),
            editions,
            recordings,
        }
    }
}

fn scope(on: On) -> Scope {
    on.map_or(Scope::Album, |on| Scope::Tracks(on.into_iter().collect()))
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

/// The lines of a release's track list, as the listener's tracks.
struct Lines {
    /// The tracks that each line is, by place: one, or none, or several where it
    /// cannot be told which. A heading is every track of its name, if there is one.
    on: Vec<BTreeSet<usize>>,
    /// Whether the two lists are the same, apart from headings.
    all: bool,
}

/// Where each title of a list is.
fn places<'a>(
    titles: impl Iterator<Item = (usize, &'a String)>,
) -> BTreeMap<&'a String, Vec<usize>> {
    let mut places: BTreeMap<&String, Vec<usize>> = BTreeMap::new();
    for (place, title) in titles {
        places.entry(title).or_default().push(place);
    }
    places
}

impl Lines {
    /// Titles are matched first, and then their copies: the second line of a title
    /// is the second track of the one that it is. Where one list has more of them
    /// than the other, each line is every such track.
    fn new(release: &Release, listed: &[String]) -> Self {
        let tracks = release.tracks.iter();
        let titles: Vec<String> = tracks.map(|of| normalise(&of.title)).collect();
        let lines = release.tracks.iter().zip(&titles).enumerate();
        let ordinary = lines.clone().filter(|(_, (of, _))| !of.heading);
        let ordinary = ordinary.map(|(line, (_, title))| (line, title));
        let lines_of = places(ordinary.clone());
        let tracks_of = places(listed.iter().enumerate());

        let ours = distinct(listed);
        let stored = distinct(ordinary.map(|(_, title)| title));
        let matches = match_titles(&ours, &stored);
        let tracks = |title: &String| -> &[usize] {
            let title = matches.get(title).and_then(|at| ours.get(*at));
            title
                .and_then(|title| tracks_of.get(title))
                .map_or(&[], Vec::as_slice)
        };
        let on = lines.map(|(line, (track, title))| {
            let tracks = tracks(title).iter().copied();
            match lines_of.get(title) {
                Some(copies) if !track.heading && copies.len() == tracks.len() => {
                    let same = copies.iter().zip(tracks).filter(|(of, _)| **of == line);
                    same.map(|(_, track)| track).collect()
                }
                _ => tracks.collect(),
            }
        });
        let is_even = |(title, lines): (&&String, &Vec<usize>)| tracks(title).len() == lines.len();
        Self {
            on: on.collect(),
            all: matches.len() == ours.len() && lines_of.iter().all(is_even),
        }
    }

    /// The listener's tracks that a credit is on, or `None` if it is for
    /// other tracks than theirs. When the source could not say which tracks,
    /// it is on none.
    fn place(&self, scope: &Scope) -> Option<On> {
        let Scope::Tracks(places) = scope else {
            return Some(None);
        };
        let on = places.iter().filter_map(|place| self.on.get(*place));
        let on: BTreeSet<usize> = on.flatten().copied().collect();
        (!on.is_empty() || places.is_empty()).then_some(Some(on))
    }

    /// The release's credits, on the listener's tracks.
    fn sheet<'a>(&self, release: &'a Release, identities: &Identities<'a>) -> Sheet {
        let mut sheet = Sheet::new();
        for credit in &release.credits {
            let Some(key) = identities.key(release, &credit.person) else {
                continue;
            };
            let Some(on) = self.place(&credit.scope) else {
                continue;
            };
            add(sheet.entry(credit.class.clone()).or_default(), key, on);
        }
        sheet
    }
}

#[cfg(test)]
mod tests;
