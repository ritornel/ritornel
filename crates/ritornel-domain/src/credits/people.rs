//! Which credits are of one person, and what to call them.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use super::rule::STUDIO;
use super::titles::name_form;
use super::{Evidence, Identifier, Key, Person, Release, SourceCredit, Verified};
use crate::identify::names::letters;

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
    /// The other keys of somebody that several sources name, and the one that
    /// stands for them all.
    joined: BTreeMap<Key, Key>,
}

impl<'a> Identities<'a> {
    pub(super) fn new(
        editions: &[&'a Release],
        recordings: Option<&'a Release>,
        verified: &[Verified],
    ) -> Self {
        let mut identities = Self {
            linked: linked_names(editions),
            joined: BTreeMap::new(),
        };
        // The name that is printed most is the surer sign, so a pair by any other
        // is only of people who have none by that. What is verified goes between
        // the two: it may be of another profile of somebody than the one whose
        // name says who they are here.
        let pairs = identities.pairs(editions, recordings, Names::MostPrinted);
        identities.joined.extend(pairs);
        let linked = identities.verified_pairs(editions, recordings, verified);
        identities.joined.extend(linked);
        let pairs = identities.pairs(editions, recordings, Names::All);
        identities.joined.extend(pairs);
        identities
    }

    /// The keys to join by what is verified: those of one artist that are both
    /// on the album, unless one of them is joined already, or is also verified
    /// to be of another artist here.
    fn verified_pairs(
        &self,
        editions: &[&'a Release],
        recordings: Option<&'a Release>,
        verified: &[Verified],
    ) -> BTreeMap<Key, Key> {
        let releases = editions.iter().copied().chain(recordings);
        let here = releases.flat_map(|of| people(of).filter_map(|person| person.id.as_ref()));
        let here: BTreeSet<&Identifier> = here.collect();
        let settled: BTreeSet<&Key> = self.joined.iter().flat_map(|(a, b)| [a, b]).collect();
        let artists = verified.iter().map(|of| {
            let ids = of.ids.iter().filter(|id| here.contains(id)).cloned();
            ids.map(Key::Id).collect::<BTreeSet<Key>>()
        });
        let artists: BTreeSet<BTreeSet<Key>> = artists.filter(|ids| ids.len() > 1).collect();
        let is_open = |key: &Key| {
            let of = artists.iter().filter(|ids| ids.contains(key));
            !settled.contains(key) && of.count() == 1
        };
        let mut pairs = BTreeMap::new();
        for ids in artists.iter().filter(|ids| ids.iter().all(is_open)) {
            let mut others = ids.iter();
            let Some(first) = others.next() else { continue };
            let others = others.filter(|other| may_be_one(first, other));
            pairs.extend(others.map(|other| (other.clone(), first.clone())));
        }
        pairs
    }

    /// Those that are verified to be a group.
    pub(super) fn groups(&self, verified: &[Verified]) -> BTreeSet<Key> {
        let groups = verified.iter().filter(|of| of.is_group);
        let ids = groups.flat_map(|of| of.ids.iter().cloned().map(Key::Id));
        ids.map(|key| self.joined.get(&key).cloned().unwrap_or(key))
            .collect()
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
    /// neither source names both, and nothing else tells them apart. A third that
    /// is only an odd edition's word for one of them does not count
    /// ([`is_outvoted`]). Names are compared in plain form, as services write the
    /// same one with another accent, hyphen or space.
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
        let mut named_by: BTreeMap<Key, BTreeSet<&Identifier>> = BTreeMap::new();
        for release in editions.iter().copied().chain(recordings) {
            for person in people(release) {
                if let Some(key) = self.key(release, person) {
                    named_by.entry(key.clone()).or_default().insert(&release.id);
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
        for keys in by_name.values_mut() {
            let all = keys.clone();
            keys.retain(|key| !all.iter().any(|other| is_outvoted(key, other, &named_by)));
            if keys.len() != 2 {
                continue;
            }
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

/// Whether `key` is only what an odd edition has for whoever `other` is: another
/// identifier of the same service, which at least twice as many releases have
/// and none beside it. Both are of one name.
fn is_outvoted(key: &Key, other: &Key, named_by: &BTreeMap<Key, BTreeSet<&Identifier>>) -> bool {
    let (Key::Id(id), Key::Id(of_other)) = (key, other) else {
        return false;
    };
    let releases = named_by.get(key).zip(named_by.get(other));
    id.scheme == of_other.scheme
        && releases.is_some_and(|(few, many)| many.len() >= 2 * few.len() && many.is_disjoint(few))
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

/// Whether a name is only short for another: its first or last word, its last
/// words with initials before them, or its initials in capitals. A stage name is
/// not, and nor is any other name of as many words.
fn is_short_for(short: &str, name: &str) -> bool {
    let words = |of: &str| -> Vec<String> {
        let words = of.split(|c: char| c.is_whitespace() || c == '.');
        let words = words.map(letters).filter(|word| !word.is_empty());
        words.collect()
    };
    let is_initial = |word: &&String| word.chars().count() == 1;
    let (given, all) = (words(short), words(name));
    if all.len() < 2 || given == all {
        return false;
    }
    if let [word] = &given[..] {
        let initials = all.iter().filter_map(|word| word.chars().next());
        let is_capitals = !short.chars().any(char::is_lowercase);
        return all.first() == Some(word)
            || all.last() == Some(word)
            || is_capitals && initials.collect::<String>() == *word;
    }
    let count = given.iter().take_while(is_initial).count();
    let (initials, rest) = given.split_at(count);
    let Some(before) = all.strip_suffix(rest).filter(|_| count > 0) else {
        return false;
    };
    let is_whole = !rest.is_empty() || before.len() == count;
    is_whole
        && before.len() >= count
        && before
            .iter()
            .zip(initials)
            .all(|(word, of)| word.starts_with(of.as_str()))
}

/// What the credits of one person are, and what they print.
#[derive(Default)]
struct Mentioned<'a> {
    recordings: Printed<'a>,
    /// By the editions with the album's track list.
    compatible: Printed<'a>,
    /// By the others.
    others: Printed<'a>,
    /// Their own names, where a source has an identifier for them.
    own: Printed<'a>,
    /// Whether evidence of recordings credits them with studio work.
    in_studio: bool,
    credits: Vec<SourceCredit>,
}

impl<'a> Mentioned<'a> {
    /// The name to print. Evidence of recordings goes first, as it has one
    /// spelling for each recording, where editions repeat each other's. A sleeve's
    /// short form of their own name gives way to that.
    fn name(&self) -> &'a str {
        let first = self.in_studio.then_some(&self.recordings);
        let editions = [&self.compatible, &self.others, &self.recordings];
        let mut printed = first.into_iter().chain(editions);
        let printed = printed.find_map(most_printed).unwrap_or_default();
        if self.own.contains_key(printed) {
            return printed;
        }
        let whole = self
            .own
            .iter()
            .filter(|(own, _)| is_short_for(printed, own));
        let whole = whole.map(|(own, times)| (*own, *times)).collect();
        most_printed(&whole).unwrap_or(printed)
    }
}

/// The credits of whoever the album credits.
pub(super) struct Mentions<'a>(BTreeMap<Key, Mentioned<'a>>);

impl<'a> Mentions<'a> {
    /// `compatible` are the editions with the album's track list.
    pub(super) fn new(
        credited: &BTreeSet<Key>,
        identities: &Identities<'a>,
        editions: &[&'a Release],
        compatible: &BTreeSet<&Identifier>,
        recordings: Option<&'a Release>,
    ) -> Self {
        let mut mentions: BTreeMap<Key, Mentioned> = BTreeMap::new();
        let editions = editions.iter().map(|release| (*release, Evidence::Edition));
        let recordings = recordings.map(|release| (release, Evidence::Recordings));
        for (release, evidence) in editions.chain(recordings) {
            for (place, credit) in release.credits.iter().enumerate() {
                let person = &credit.person;
                let key = identities.key(release, person);
                let Some(key) = key.filter(|key| credited.contains(key)) else {
                    continue;
                };
                let of = mentions.entry(key).or_default();
                of.credits.push(SourceCredit {
                    evidence,
                    release: release.id.clone(),
                    place,
                });
                if person.id.is_some() {
                    *of.own.entry(&person.name).or_default() += 1;
                }
                let printed = match evidence {
                    Evidence::Edition if compatible.contains(&release.id) => &mut of.compatible,
                    Evidence::Edition => &mut of.others,
                    Evidence::Recordings => {
                        of.in_studio |= STUDIO.contains(&credit.class.as_str());
                        &mut of.recordings
                    }
                };
                *printed.entry(&person.printed).or_default() += 1;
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
