//! Who is credited in one class, and on which tracks: a vote among the
//! editions that match the album, what fills the gap it leaves, and whatever
//! evidence of recordings adds.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use super::{Basis, Key};

const WRITER: &str = "writer";

/// Work on one pressing. The editions given name it only where they are that pressing, or
/// have the album's tracks, so each has a say whatever its track list.
const PRESSING: &str = "pressing";

/// The classes of work on the music itself. Only these are filled from
/// editions that do not match the album, and added to by evidence of recordings,
/// whatever the editions are. Every other class, known here or not, is about one
/// edition.
pub(super) const STUDIO: [&str; 5] = ["producer", WRITER, "player", "recording", "mixing"];

/// The classes about one edition that others stand in for, in the same way, when
/// there are editions and none of them matches the album.
pub(super) const PACKAGE: [&str; 3] = ["mastering", "artwork", "business"];

/// The listener's tracks that somebody is credited on, by place, or `None`
/// for the whole album. No tracks is not the whole album.
pub(super) type On = Option<BTreeSet<usize>>;

/// The people credited in one class.
pub(super) type People = BTreeMap<Key, On>;

/// Whom a class credits in the end.
pub(super) type Decided = BTreeMap<Key, Credit>;

/// How a class credits somebody in the end.
pub(super) struct Credit {
    pub(super) on: On,
    /// On what by the editions alone, if they credit them.
    pub(super) printed: On,
    pub(super) basis: Basis,
}

/// The people credited in each class.
pub(super) type Sheet = BTreeMap<String, People>;

impl Credit {
    /// One that nothing else adds to.
    fn by(on: On, basis: Basis) -> Self {
        let printed = on.clone();
        Self { on, printed, basis }
    }
}

/// One edition's credits, on the listener's tracks.
pub(super) struct Edition {
    pub(super) sheet: Sheet,
    /// Whether its track list is the album's.
    pub(super) compatible: bool,
}

/// What the rule goes by, besides credits.
pub(super) struct Album {
    /// The artists that it is credited to, by identifier, who are known to be a
    /// group, and not one person.
    pub(super) bands: BTreeSet<Key>,
    /// Those that stand for nobody in particular.
    pub(super) placeholders: BTreeSet<Key>,
    /// How many tracks it has.
    pub(super) tracks: usize,
    /// Whether there are editions and none of them has its tracks.
    pub(super) is_unmatched: bool,
}

impl Album {
    /// Whether anybody is more than a name for nobody in particular.
    fn names_somebody<T>(&self, people: &BTreeMap<Key, T>) -> bool {
        people.keys().any(|key| !self.placeholders.contains(key))
    }

    /// The tracks of a credit, each by its place.
    fn places(&self, on: &On) -> BTreeSet<usize> {
        on.clone().unwrap_or_else(|| (0..self.tracks).collect())
    }
}

/// Adds a credit to a class.
pub(super) fn add(people: &mut People, key: Key, on: On) {
    let known = people.entry(key).or_insert_with(|| Some(BTreeSet::new()));
    widen(known, on);
}

/// Adds tracks to those of a credit. The whole album takes in any of its tracks.
fn widen(known: &mut On, on: On) {
    match (known.as_mut(), on) {
        (Some(known), Some(on)) => known.extend(on),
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
    if class == PRESSING {
        return decided(vote(editions.iter(), class, 1), Basis::Editions);
    }
    let is_writer = class == WRITER;
    let is_recorded = is_writer && album.names_somebody(&recorded);
    let compatible = editions.iter().filter(|edition| edition.compatible);
    let mut voted = vote(compatible, class, 1);
    if is_recorded {
        narrow_bands(&mut voted, &recorded, album);
    }
    let mut people = decided(voted, Basis::Compatible);
    if !STUDIO.contains(&class) && !(album.is_unmatched && PACKAGE.contains(&class)) {
        return people;
    }
    // Writers of the recordings go before those of editions with other tracks.
    if !is_recorded && !album.names_somebody(&people) {
        let voted = vote(editions.iter(), class, 2);
        people.extend(decided(voted, Basis::Editions));
    }
    for (key, on) in recorded {
        match people.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(Credit::by(on, Basis::Recordings));
            }
            Entry::Occupied(mut entry) => widen(&mut entry.get_mut().on, on),
        }
    }
    if is_writer {
        leave_out_bands(&mut people, album);
    }
    people
}

/// Whoever at least `least` of these editions credit in a class, and at least
/// half of those that credit anybody in it. An edition that has them on the
/// whole album has them on each track, and one that cannot say on which has no
/// say in that. Where half of the others have them on the whole album they are
/// on that, and otherwise on the tracks that half of them give, which may be
/// none.
fn vote<'a>(editions: impl Iterator<Item = &'a Edition>, class: &str, least: usize) -> People {
    #[derive(Default)]
    struct Votes {
        editions: usize,
        /// How many have them on the whole album.
        whole: usize,
        /// How many name the tracks.
        with_tracks: usize,
        tracks: BTreeMap<usize, usize>,
    }
    let mut filled = 0;
    let mut votes: BTreeMap<&Key, Votes> = BTreeMap::new();
    for people in editions.filter_map(|edition| edition.sheet.get(class)) {
        filled += usize::from(!people.is_empty());
        for (key, on) in people {
            let votes = votes.entry(key).or_default();
            votes.editions += 1;
            votes.whole += usize::from(on.is_none());
            votes.with_tracks += usize::from(on.as_ref().is_some_and(|on| !on.is_empty()));
            for track in on.iter().flatten() {
                *votes.tracks.entry(*track).or_default() += 1;
            }
        }
    }
    votes
        .into_iter()
        .filter(|(_, votes)| votes.editions >= least && 2 * votes.editions >= filled)
        .map(|(key, votes)| {
            let is_half = |count: usize| 2 * count >= votes.whole + votes.with_tracks;
            if votes.whole > 0 && is_half(votes.whole) {
                return (key.clone(), None);
            }
            let named = votes.tracks.iter();
            let kept = named.filter(|(_, count)| is_half(**count + votes.whole));
            (key.clone(), Some(kept.map(|(track, _)| *track).collect()))
        })
        .collect()
}

/// Takes from the album's own bands the tracks that `writers` cover. An
/// edition often credits a song to the band, where the evidence of its
/// recording names the members who wrote it. A band among `writers`, or that
/// other tracks are left to, stays, and so does one on tracks that are not
/// known: [`leave_out_bands`] decides on that.
fn narrow_bands(people: &mut People, writers: &People, album: &Album) {
    let named = writers
        .iter()
        .filter(|(key, _)| !album.placeholders.contains(key));
    let covered: BTreeSet<usize> = named.flat_map(|(_, on)| album.places(on)).collect();
    people.retain(|key, on| {
        let is_known = on.as_ref().is_none_or(|on| !on.is_empty());
        if !is_known || !album.bands.contains(key) || writers.contains_key(key) {
            return true;
        }
        let mut left = album.places(on);
        left.retain(|track| !covered.contains(track));
        let stays = !left.is_empty();
        *on = Some(left);
        stays
    });
}

/// Leaves out the album's own band where people with a name wrote all that it
/// is credited with, whatever credits it. Where it is not known on which tracks
/// it is, they must have written the whole album.
fn leave_out_bands(writers: &mut Decided, album: &Album) {
    let is_somebody = |key: &Key| !album.bands.contains(key) && !album.placeholders.contains(key);
    let named = writers.iter().filter(|(key, _)| is_somebody(key));
    let covered: BTreeSet<usize> = named.flat_map(|(_, of)| album.places(&of.on)).collect();
    if covered.is_empty() {
        return;
    }
    writers.retain(|key, of| {
        let is_known = of.on.as_ref().is_none_or(|on| !on.is_empty());
        let on = album.places(if is_known { &of.on } else { &None });
        !album.bands.contains(key) || !on.is_subset(&covered)
    });
}

fn decided(people: People, basis: Basis) -> Decided {
    let people = people.into_iter();
    people
        .map(|(key, on)| (key, Credit::by(on, basis)))
        .collect()
}
