//! Which credits are of one person, and what to call them.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use super::rule::STUDIO;
use super::titles::name_form;
use super::{Evidence, Identifier, Key, Person, Release, SourceCredit};

/// How often each name is printed. A name of theirs that never is counts as 0.
type Printed<'a> = BTreeMap<&'a str, usize>;

/// The name that is printed most, or of several the first by alphabet.
fn most_printed<'a>(names: &Printed<'a>) -> Option<&'a str> {
    let most = names
        .iter()
        .min_by_key(|(name, times)| (Reverse(**times), **name));
    most.map(|(name, _)| *name)
}

/// Which names of somebody are compared between sources.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Names {
    /// The one that a source prints most.
    MostPrinted,
    /// Every one that a source prints, and their own name there.
    All,
}

/// Which keys are one person. It is settled before anything is counted, so
/// that the rule treats them as it treats one identifier.
pub(super) struct Identities<'a> {
    /// The person that a name stands for in one source, by its scheme.
    linked: BTreeMap<(&'a str, Key), Key>,
    /// The other key of somebody that two sources name, and the one that
    /// stands for both.
    joined: BTreeMap<Key, Key>,
}

impl<'a> Identities<'a> {
    pub(super) fn new(editions: &[&'a Release], recordings: Option<&'a Release>) -> Self {
        let mut identities = Self {
            linked: linked_names(editions),
            joined: BTreeMap::new(),
        };
        // The name that is printed most is the surer sign, so a pair by any other
        // is only of people who have none by that.
        for by in [Names::MostPrinted, Names::All] {
            let pairs = identities.pairs(editions, recordings, by);
            identities.joined.extend(pairs);
        }
        identities
    }

    /// The artists with an identifier that the album is credited to.
    pub(super) fn acts(
        &self,
        editions: &[&'a Release],
        recordings: Option<&'a Release>,
    ) -> BTreeSet<Key> {
        let releases = editions.iter().copied().chain(recordings);
        let acts = releases.flat_map(|of| acts(of).filter_map(|act| self.key(of, act)));
        acts.collect()
    }

    /// Those that a source has for nobody in particular.
    pub(super) fn placeholders(
        &self,
        editions: &[&'a Release],
        recordings: Option<&'a Release>,
    ) -> BTreeSet<Key> {
        let releases = editions.iter().copied().chain(recordings);
        let found = releases.flat_map(|of| {
            let nobody = people(of).filter(|person| person.placeholder);
            nobody.filter_map(|person| self.key(of, person))
        });
        found.collect()
    }

    /// The key of somebody that a release names, if they can be told from
    /// others.
    pub(super) fn key(&self, release: &'a Release, person: &Person) -> Option<Key> {
        let key = (release.id.scheme.as_str(), person.key()?);
        let key = self.linked.get(&key).cloned().unwrap_or(key.1);
        Some(self.joined.get(&key).cloned().unwrap_or(key))
    }

    /// Every key of the person that `key` stands for.
    pub(super) fn keys(&self, key: &Key) -> Vec<Key> {
        let others = self.joined.iter().filter(|(_, one)| *one == key);
        let mut keys: Vec<Key> = others.map(|(other, _)| other.clone()).collect();
        keys.push(key.clone());
        keys.sort();
        keys
    }

    /// The keys to join: two that have one of these names, when no third has it,
    /// neither source names both, and nothing else tells them apart. Names are
    /// compared in plain form, as services write the same one with another
    /// accent, hyphen or space.
    ///
    /// By [`Names::All`] nobody is joined who is already, and nobody in
    /// particular is: a source may print anybody's name for those. Their names
    /// still count as a third's.
    ///
    /// **It holds for this album alone.** A shared name is no proof that the two
    /// are one person, so nothing may take a pair from here to another album,
    /// store it, or follow it from an artist at one service to one at another.
    /// Whatever goes across albums joins people by verified identifiers only.
    fn pairs(
        &self,
        editions: &[&'a Release],
        recordings: Option<&'a Release>,
        by: Names,
    ) -> BTreeMap<Key, Key> {
        let settled = match by {
            Names::MostPrinted => BTreeSet::new(),
            Names::All => {
                let mut settled = self.placeholders(editions, recordings);
                settled.extend(self.joined.values().cloned());
                settled
            }
        };
        let mut printed: BTreeMap<(Key, &str), Printed> = BTreeMap::new();
        for release in editions.iter().copied().chain(recordings) {
            for person in people(release) {
                if let Some(key) = self.key(release, person) {
                    let names = printed.entry((key, &release.id.scheme)).or_default();
                    *names.entry(&person.printed).or_default() += 1;
                    names.entry(&person.name).or_default();
                }
            }
        }
        let mut sources: BTreeMap<&Key, BTreeSet<&str>> = BTreeMap::new();
        let mut by_name: BTreeMap<String, BTreeSet<&Key>> = BTreeMap::new();
        for ((key, source), names) in &printed {
            sources.entry(key).or_default().insert(source);
            let most = most_printed(names);
            let names = names.keys().copied();
            let names = names.filter(|name| by == Names::All || Some(*name) == most);
            for name in names.filter_map(name_form) {
                by_name.entry(name).or_default().insert(key);
            }
        }
        let mut pairs: BTreeMap<&Key, BTreeSet<&Key>> = BTreeMap::new();
        for keys in by_name.values().filter(|keys| keys.len() == 2) {
            let (Some(a), Some(b)) = (keys.first(), keys.last()) else {
                continue;
            };
            let apart = sources.get(a).zip(sources.get(b));
            let is_open = !settled.contains(*a) && !settled.contains(*b);
            if is_open && may_be_one(a, b) && apart.is_some_and(|(a, b)| a.is_disjoint(b)) {
                pairs.entry(a).or_default().insert(b);
                pairs.entry(b).or_default().insert(a);
            }
        }
        // One key may have several names, and so be paired twice.
        let only = |key: &Key| pairs.get(key).filter(|others| others.len() == 1)?.first();
        let sure = pairs.keys().filter_map(|key| {
            let other = only(key)?;
            (only(other) == Some(key) && other < key).then(|| ((*key).clone(), (*other).clone()))
        });
        sure.collect()
    }
}

/// Whoever a release names: in its credits, and as its acts.
fn people(release: &Release) -> impl Iterator<Item = &Person> {
    let credited = release.credits.iter().map(|credit| &credit.person);
    credited.chain(acts(release))
}

/// The acts of a release that have an identifier. One with only a name may be
/// somebody else of that name.
fn acts(release: &Release) -> impl Iterator<Item = &Person> {
    release.acts.iter().filter(|act| act.id.is_some())
}

/// The names that stand for a person with an identifier, in each source of
/// editions: those that it prints or knows for exactly one. It gives some of
/// its credits no identifier, and they are often of somebody who has one in
/// another credit.
fn linked_names<'a>(editions: &[&'a Release]) -> BTreeMap<(&'a str, Key), Key> {
    let mut known: BTreeMap<(&str, String), BTreeSet<&Identifier>> = BTreeMap::new();
    for release in editions {
        for person in release.credits.iter().map(|credit| &credit.person) {
            let Some(id) = &person.id else { continue };
            let names = [&person.name, &person.printed];
            for name in names.into_iter().filter_map(|name| name_form(name)) {
                let spelling = (release.id.scheme.as_str(), name);
                known.entry(spelling).or_default().insert(id);
            }
        }
    }
    let only = known.into_iter().filter(|(_, ids)| ids.len() == 1);
    only.filter_map(|((source, name), ids)| {
        let id = ids.first().copied()?.clone();
        Some(((source, Key::Name(name)), Key::Id(id)))
    })
    .collect()
}

/// Whether two keys of one name may be one person: not two identifiers of one
/// service, which tells them apart, and not two names, which nothing else
/// joins.
fn may_be_one(a: &Key, b: &Key) -> bool {
    match (a, b) {
        (Key::Id(a), Key::Id(b)) => a.scheme != b.scheme,
        (Key::Name(_), Key::Name(_)) => false,
        _ => true,
    }
}

/// What the credits of one person are, and what they print.
#[derive(Default)]
struct Mentioned<'a> {
    recordings: Printed<'a>,
    editions: Printed<'a>,
    /// Whether evidence of recordings credits them with studio work.
    in_studio: bool,
    credits: Vec<SourceCredit>,
}

impl<'a> Mentioned<'a> {
    /// The name to print. Evidence of recordings goes first, as it has one
    /// spelling for each recording, where editions repeat each other's.
    fn name(&self) -> &'a str {
        let first = self.in_studio.then_some(&self.recordings);
        let mut printed = first.into_iter().chain([&self.editions, &self.recordings]);
        printed.find_map(most_printed).unwrap_or_default()
    }
}

/// The credits of whoever the album credits.
pub(super) struct Mentions<'a>(BTreeMap<Key, Mentioned<'a>>);

impl<'a> Mentions<'a> {
    pub(super) fn new(
        credited: &BTreeSet<Key>,
        identities: &Identities<'a>,
        editions: &[&'a Release],
        recordings: Option<&'a Release>,
    ) -> Self {
        let mut mentions: BTreeMap<Key, Mentioned> = BTreeMap::new();
        let editions = editions.iter().map(|release| (*release, Evidence::Edition));
        let recordings = recordings.map(|release| (release, Evidence::Recordings));
        for (release, evidence) in editions.chain(recordings) {
            for (place, credit) in release.credits.iter().enumerate() {
                let key = identities.key(release, &credit.person);
                let Some(key) = key.filter(|key| credited.contains(key)) else {
                    continue;
                };
                let of = mentions.entry(key).or_default();
                of.credits.push(SourceCredit {
                    evidence,
                    release: release.id.clone(),
                    place,
                });
                let printed = match evidence {
                    Evidence::Edition => &mut of.editions,
                    Evidence::Recordings => {
                        of.in_studio |= STUDIO.contains(&credit.class.as_str());
                        &mut of.recordings
                    }
                };
                *printed.entry(&credit.person.printed).or_default() += 1;
            }
        }
        Self(mentions)
    }

    /// The name to print for somebody.
    pub(super) fn name(&self, key: &Key) -> &'a str {
        self.0.get(key).map(Mentioned::name).unwrap_or_default()
    }

    /// How many of these people print each name.
    pub(super) fn names(&self, of: &BTreeSet<Key>) -> BTreeMap<&'a str, usize> {
        let mut names = BTreeMap::new();
        for key in of {
            *names.entry(self.name(key)).or_default() += 1;
        }
        names
    }

    /// Where the credits of somebody came from.
    pub(super) fn credits(&self, key: &Key) -> Vec<SourceCredit> {
        self.0
            .get(key)
            .map(|of| of.credits.clone())
            .unwrap_or_default()
    }
}
