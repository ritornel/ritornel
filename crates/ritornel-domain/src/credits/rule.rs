//! Who is credited in one class, and on which titles: a vote among the
//! editions that match the album, and what fills the gaps it leaves.

use std::collections::{BTreeMap, BTreeSet};

use super::{Basis, Key};

const WRITER: &str = "writer";

/// The classes of work on the music itself. Only these are filled from
/// editions that do not match the album, or from evidence of recordings.
/// Every other class, known here or not, is about one edition.
pub(super) const STUDIO: [&str; 5] = ["producer", WRITER, "player", "recording", "mixing"];

/// The listener's titles that somebody is credited on, by place, or `None`
/// for the whole album. No titles is not the whole album.
pub(super) type Titles = Option<BTreeSet<usize>>;

/// The people credited in one class.
pub(super) type People = BTreeMap<Key, Titles>;

/// Whom a class credits in the end, and what each rests on.
pub(super) type Decided = BTreeMap<Key, (Titles, Basis)>;

/// The people credited in each class.
pub(super) type Sheet = BTreeMap<String, People>;

/// One edition's credits, on the listener's titles.
pub(super) struct Edition {
    pub(super) sheet: Sheet,
    /// Whether its track list is the album's.
    pub(super) compatible: bool,
}

/// What the rule goes by, besides credits.
pub(super) struct Album {
    /// The artists that it is credited to, by identifier.
    pub(super) acts: BTreeSet<Key>,
    /// Those that stand for nobody in particular.
    pub(super) placeholders: BTreeSet<Key>,
    /// How many titles it has.
    pub(super) titles: usize,
}

impl Album {
    /// Whether anybody is more than a name for nobody in particular.
    fn names_somebody<T>(&self, people: &BTreeMap<Key, T>) -> bool {
        people.keys().any(|key| !self.placeholders.contains(key))
    }
}

/// Adds a credit to a class. The whole album takes in any of its titles.
pub(super) fn add(people: &mut People, key: Key, titles: Titles) {
    let known = people.entry(key).or_insert_with(|| Some(BTreeSet::new()));
    match (known.as_mut(), titles) {
        (Some(known), Some(titles)) => known.extend(titles),
        _ => *known = None,
    }
}

/// The people of one class, where `recorded` is who the evidence of
/// recordings credits in it.
pub(super) fn class_credits(
    class: &str,
    editions: &[Edition],
    recorded: People,
    album: &Album,
) -> Decided {
    let compatible = editions.iter().filter(|edition| edition.compatible);
    let mut voted = vote(compatible, class, 1);
    if class == WRITER && album.names_somebody(&recorded) {
        narrow_acts(&mut voted, &recorded, album);
    }
    let mut people = decided(voted, Basis::Compatible);
    if !STUDIO.contains(&class) {
        return people;
    }
    let recorded = decided(recorded, Basis::Recordings);
    if class == WRITER {
        people = over(people, &recorded);
    }
    if !album.names_somebody(&people) {
        let voted = vote(editions.iter(), class, 2);
        people = over(decided(voted, Basis::Editions), &people);
    }
    if class != WRITER && !album.names_somebody(&people) {
        people = over(people, &recorded);
    }
    people
}

/// Whoever at least `least` of these editions credit in a class, and at least
/// half of those that credit anybody in it. They are credited on the titles
/// that at least half of the editions that name their titles give, which may
/// be none. They are on the whole album when every edition says so.
fn vote<'a>(editions: impl Iterator<Item = &'a Edition>, class: &str, least: usize) -> People {
    #[derive(Default)]
    struct Votes {
        editions: usize,
        /// Whether any has them on titles, known or not.
        on_titles: bool,
        /// How many name the titles.
        with_titles: usize,
        titles: BTreeMap<usize, usize>,
    }
    let mut filled = 0;
    let mut votes: BTreeMap<&Key, Votes> = BTreeMap::new();
    for people in editions.filter_map(|edition| edition.sheet.get(class)) {
        filled += usize::from(!people.is_empty());
        for (key, titles) in people {
            let votes = votes.entry(key).or_default();
            votes.editions += 1;
            if let Some(titles) = titles {
                votes.on_titles = true;
                votes.with_titles += usize::from(!titles.is_empty());
                for title in titles {
                    *votes.titles.entry(*title).or_default() += 1;
                }
            }
        }
    }
    votes
        .into_iter()
        .filter(|(_, votes)| votes.editions >= least && 2 * votes.editions >= filled)
        .map(|(key, votes)| {
            let named = votes.titles.into_iter();
            let kept = named.filter(|(_, count)| 2 * count >= votes.with_titles);
            let titles = kept.map(|(title, _)| title).collect();
            (key.clone(), votes.on_titles.then_some(titles))
        })
        .collect()
}

/// Takes from the album's own acts the titles that `writers` cover. An
/// edition often credits a song to the band, where the evidence of its
/// recording names the members who wrote it. An act among `writers`, or that
/// other titles are left to, stays.
fn narrow_acts(people: &mut People, writers: &People, album: &Album) {
    let mut covered = BTreeSet::new();
    let named = writers.iter();
    for (_, on) in named.filter(|(key, _)| !album.placeholders.contains(key)) {
        match on {
            Some(on) => covered.extend(on),
            None => covered.extend(0..album.titles),
        }
    }
    people.retain(|key, on| {
        if !album.acts.contains(key) || writers.contains_key(key) {
            return true;
        }
        let left = on.get_or_insert_with(|| (0..album.titles).collect());
        left.retain(|title| !covered.contains(title));
        !left.is_empty()
    });
}

/// The people of both, each on the titles that `top` has them on if it has
/// them.
fn over(mut top: Decided, under: &Decided) -> Decided {
    for (key, on) in under {
        top.entry(key.clone()).or_insert_with(|| on.clone());
    }
    top
}

fn decided(people: People, basis: Basis) -> Decided {
    let people = people.into_iter();
    people.map(|(key, titles)| (key, (titles, basis))).collect()
}
