//! Arranges the merged credits of an album as its page shows them: under
//! headings, one entry for each person, with what they did in words.

mod company;
mod lineup;
mod roles;
mod words;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

pub use self::lineup::{BandLineup, BandMember, PersonSignals};
use self::roles::{Behind, Said, Tier, Tracks, labels};
use self::words::Rank;
pub use self::words::Words;
use super::titles::name_form;
use super::{
    Basis, Credited, Credits, Evidence, Identifier, Key, Lines, Release, Scope, SourceCredit,
    Sources, scope,
};

/// The credits of an album, as its page shows them. Tracks are the
/// listener's, by place from 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    /// How many tracks the album has: M in "N of M tracks".
    pub tracks: usize,
    /// Whoever the album is by: its solo artist, and the members of its band at the time.
    /// Each has one entry in place of those under the first headings.
    pub lead: Vec<Entry>,
    /// The headings that come first, without empty ones.
    pub first: Vec<Section>,
    /// The headings of less interest after them, without empty ones.
    pub later: Vec<Section>,
}

/// A heading with whoever is under it, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// What they are under.
    pub heading: Heading,
    /// Everybody.
    pub entries: Vec<Entry>,
}

/// A heading, in the order that a page has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Heading {
    /// Whoever played, sang, conducted or arranged.
    Performers,
    /// Whoever wrote the music or the words.
    Writing,
    /// Whoever produced, recorded, mixed or mastered it.
    ProductionAndSound,
    /// Whoever only assisted with that.
    Assistants,
    /// Whoever made the sleeve.
    Artwork,
    /// Whoever did the business around it.
    Business,
    /// Whoever worked on one pressing alone, such as its liner notes.
    Pressing,
}

/// Somebody under a heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// What they are known by, as in [`Credited::keys`].
    pub keys: Vec<Key>,
    /// Their name.
    pub name: String,
    /// What they did, each once.
    pub roles: Vec<EntryRole>,
    /// The tracks that the merge has them on, whose number is N in "N of M
    /// tracks". It is every track for the whole album, and none when it is not
    /// known which. There may be more than their roles have.
    pub tracks: BTreeSet<usize>,
    /// Whether somebody else that the album credits prints the same name.
    pub same_name: bool,
    /// Whether they stand for nobody in particular.
    pub placeholder: bool,
    /// Whether all that they did is what a company does, as the studio does that an
    /// album was recorded at.
    pub is_company: bool,
    /// Whether they were in the band whose album it is, or may have been as nobody says
    /// when they were.
    pub band_member: bool,
    /// The releases whose credits put them here, and told what they did.
    pub releases: BTreeSet<Identifier>,
}

/// One thing that somebody did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRole {
    /// The words for it.
    pub text: String,
    /// The tracks of every credit that gives it, for one of an edition within
    /// those that the editions have the person on. None when it is not known
    /// which.
    pub tracks: BTreeSet<usize>,
    /// What says so. It is more than one only when two classes under a
    /// heading have the role.
    pub basis: BTreeSet<Basis>,
    /// Whether nobody says what they did, and this is only the word for the
    /// class.
    pub implied: bool,
}

impl Entry {
    /// Whether they may have a portrait: they are somebody in particular, and not only
    /// credited as a company is.
    pub fn may_have_portrait(&self) -> bool {
        !self.placeholder && !self.is_company
    }

    /// Adds a role, or its tracks to the role with the same words.
    fn add(&mut self, role: EntryRole) {
        match self.roles.iter_mut().find(|of| of.text == role.text) {
            Some(known) => {
                known.tracks.extend(role.tracks);
                known.basis.extend(role.basis);
                known.implied &= role.implied;
            }
            None => self.roles.push(role),
        }
    }

    /// Takes in what they did under another heading.
    fn join(&mut self, other: Self) {
        other.roles.into_iter().for_each(|role| self.add(role));
        self.tracks.extend(other.tracks);
        self.releases.extend(other.releases);
        self.is_company &= other.is_company;
    }
}

impl Heading {
    /// Whether it is among the first.
    fn is_first(self) -> bool {
        self <= Self::ProductionAndSound
    }
}

const SOUND: Heading = Heading::ProductionAndSound;

/// The classes that a page shows, in the order that somebody's roles are
/// given: the heading of each, what to call somebody of whom nobody says what
/// they did, and where that goes in production and sound.
const CLASSES: [(&str, Heading, &str, Rank); 9] = [
    ("player", Heading::Performers, "Performer", Rank::Other),
    ("writer", Heading::Writing, "Writer", Rank::Other),
    ("producer", SOUND, "Producer", Rank::Producer),
    ("recording", SOUND, "Engineer", Rank::Engineer),
    ("mixing", SOUND, "Mixing engineer", Rank::Mixing),
    ("mastering", SOUND, "Mastering engineer", Rank::Mastering),
    ("artwork", Heading::Artwork, "Artwork", Rank::Other),
    ("business", Heading::Business, "Business", Rank::Other),
    ("pressing", Heading::Pressing, "Pressing", Rank::Other),
];

/// The people under each heading, by their keys.
type Headings<'a> = BTreeMap<Heading, BTreeMap<&'a [Key], Placed>>;

/// Somebody under a heading, with the best of what decides their place there.
struct Placed {
    rank: Rank,
    tier: Tier,
    entry: Entry,
}

/// Whether a class goes under a heading.
pub(super) fn is_shown(class: &str) -> bool {
    CLASSES.iter().any(|(shown, ..)| *shown == class)
}

/// Arranges `credits`, which [`merge`](super::merge) made from the titles and
/// releases given here, for a page. `words` are those of the sources. `lineup` says who
/// leads the page, and `signals` how the library knows each person, by
/// [`Credited::keys`]. An album without tracks has an empty page.
///
/// Each edition is to be given once, by its identifier. The order of editions
/// then changes nothing, nor does that of the people that one credits. The
/// order of one person's roles in an edition does: it is the one that they are
/// printed in. An edition that is given again as it was changes nothing. Two of
/// one identifier that differ are not supported: one is picked, and the order
/// of roles may then depend on the order of what is given.
pub fn arrange(
    credits: &Credits,
    titles: &[&str],
    editions: &[Release],
    recordings: Option<&Release>,
    words: &Words,
    lineup: &BandLineup,
    signals: &BTreeMap<Vec<Key>, PersonSignals>,
) -> Page {
    if titles.is_empty() {
        return Page {
            tracks: 0,
            lead: Vec::new(),
            first: Vec::new(),
            later: Vec::new(),
        };
    }
    let sources = Sources::new(titles, editions, recordings);
    let mut bands: BTreeSet<&[Key]> = BTreeSet::new();
    let mut headings = Headings::new();
    for (class, heading, word, rank) in CLASSES {
        for of in credits.get(class).into_iter().flatten() {
            let [tracks, printed] = [&of.scope, &of.printed].map(|scope| sources.on(scope));
            let behind = sources.behind(class, of, &tracks, &printed);
            if of.is_band {
                bands.insert(&of.keys);
            }
            let labels = labels(&behind, words);
            let releases: Vec<Identifier> = behind.releases(&labels).collect();
            let (assists, is_company) = if labels.is_empty() {
                (behind.assists(words), behind.is_company())
            } else {
                let is_company = labels.iter().all(|of| of.is_company);
                (labels.iter().all(|of| of.assists), is_company)
            };
            let (heading, word) = if heading == SOUND && assists {
                let word = format!("Assistant {}", word.to_ascii_lowercase());
                (Heading::Assistants, word)
            } else {
                (heading, word.to_owned())
            };
            let labels = labels.into_iter().map(|of| (of.role, of.rank, of.tier));
            let mut roles: Vec<(EntryRole, Rank, Tier)> = labels.collect();
            if roles.is_empty() {
                let role = EntryRole {
                    text: word,
                    tracks: tracks.clone(),
                    basis: BTreeSet::from([of.basis]),
                    implied: true,
                };
                roles.push((role, rank, Tier::Unnamed));
            }
            let people = headings.entry(heading).or_default();
            let placed = people.entry(&of.keys).or_insert_with(|| Placed {
                rank: Rank::Helping,
                tier: Tier::Unnamed,
                entry: entry_of(of, lineup),
            });
            for (role, rank, tier) in roles {
                placed.rank = rank.min(placed.rank);
                placed.tier = tier.min(placed.tier);
                placed.entry.add(role);
            }
            let entry = &mut placed.entry;
            entry.is_company &= is_company;
            entry.releases.extend(releases);
            entry.tracks.extend(tracks);
        }
    }

    // Nobody needs to be told that a band performs where others do on at least
    // half of its tracks.
    if let Some(people) = headings.get_mut(&Heading::Performers) {
        let named = people
            .iter()
            .map(|(keys, of)| (keys, &of.entry))
            .filter(|(keys, of)| !bands.contains(*keys) && !of.placeholder && !of.is_company);
        let named: Tracks = named.flat_map(|(_, of)| of.tracks.clone()).collect();
        let all = sources.on(&Scope::Album);
        people.retain(|keys, Placed { entry: of, .. }| {
            let on = if of.tracks.is_empty() {
                &all
            } else {
                &of.tracks
            };
            let is_redundant = 2 * on.intersection(&named).count() >= on.len()
                && of.roles.iter().all(|role| role.implied);
            !bands.contains(keys) || !is_redundant
        });
    }

    let lead = take_lead(&mut headings, lineup, &bands);
    headings.retain(|_, people| !people.is_empty());
    let sections = headings.into_iter().map(|(heading, people)| {
        let mut people: Vec<Placed> = people.into_values().collect();
        for Placed { entry, .. } in &mut people {
            entry.is_company |= company::is_company_name(&entry.name, heading, has_mbid(entry));
        }
        people.sort_by_cached_key(|Placed { rank, tier, entry }| {
            let rank = (heading == SOUND).then_some(*rank);
            let tier = (heading == Heading::Performers).then_some(*tier);
            let known = signals.get(&entry.keys).copied().unwrap_or_default();
            let known = (
                Reverse(known.artist_albums),
                Reverse(known.credited_albums),
                Reverse(known.has_portrait && entry.may_have_portrait()),
            );
            let (tracks, name) = by_tracks(entry);
            (rank, tier, tracks, known, name)
        });
        Section {
            heading,
            entries: people.into_iter().map(|of| of.entry).collect(),
        }
    });
    let (first, later) = sections.partition(|of| of.heading.is_first());
    Page {
        tracks: titles.len(),
        lead,
        first,
        later,
    }
}

/// Takes whoever leads the page from under the first headings, with all that they did
/// there. A band never leads its own album: its members do.
fn take_lead(headings: &mut Headings, lineup: &BandLineup, bands: &BTreeSet<&[Key]>) -> Vec<Entry> {
    let mut lead: BTreeMap<&[Key], Entry> = BTreeMap::new();
    for (_, people) in headings.iter_mut().filter(|(of, _)| of.is_first()) {
        people.retain(|keys, of| {
            let stays = bands.contains(keys) || of.entry.placeholder || !lineup.leads(keys);
            if !stays {
                let entry = of.entry.clone();
                match lead.get_mut(keys) {
                    Some(known) => known.join(entry),
                    None => drop(lead.insert(keys, entry)),
                }
            }
            stays
        });
    }
    let mut lead: Vec<Entry> = lead.into_values().collect();
    lead.sort_by_cached_key(by_tracks);
    lead
}

/// What puts an entry before another: the most tracks, and then its name.
fn by_tracks(of: &Entry) -> (Reverse<usize>, (Option<String>, Vec<Key>)) {
    let name = (name_form(&of.name), of.keys.clone());
    (Reverse(of.tracks.len()), name)
}

fn has_mbid(of: &Entry) -> bool {
    let mut keys = of.keys.iter();
    keys.any(|key| matches!(key, Key::Id(id) if id.scheme == "musicbrainz:artist"))
}

/// Somebody, before anything that they did.
fn entry_of(of: &Credited, lineup: &BandLineup) -> Entry {
    Entry {
        keys: of.keys.clone(),
        name: of.name.clone(),
        roles: Vec::new(),
        tracks: BTreeSet::new(),
        same_name: of.same_name,
        placeholder: of.placeholder,
        is_company: true,
        band_member: !of.is_band && lineup.has_member(&of.keys),
        releases: BTreeSet::new(),
    }
}

impl Sources<'_> {
    /// The tracks of a scope that has the listener's.
    fn on(&self, scope: &Scope) -> Tracks {
        match scope {
            Scope::Album => (0..self.tracks).collect(),
            Scope::Tracks(tracks) => tracks.iter().copied().collect(),
        }
    }

    /// What was said of somebody in a class, by whatever credited them.
    fn behind<'s>(
        &'s self,
        class: &'s str,
        of: &'s Credited,
        tracks: &'s Tracks,
        printed: &'s Tracks,
    ) -> Behind<'s> {
        let said = |from: Evidence, (release, lines): &'s (&Release, Lines)| {
            let here = |of: &&SourceCredit| of.evidence == from && of.release == release.id;
            let places: BTreeSet<usize> =
                of.credits.iter().filter(here).map(|of| of.place).collect();
            let credits = places.into_iter().filter_map(|at| release.credits.get(at));
            let credits = credits.filter(|credit| credit.class == class);
            let roles = credits.filter_map(|credit| {
                let on = lines.place(&credit.scope)?;
                Some((&credit.role, self.on(&scope(on))))
            });
            Said {
                release: &release.id,
                roles: roles.collect(),
            }
        };
        let editions = self.editions.iter().filter(|(_, lines)| match of.basis {
            Basis::Compatible => lines.all,
            Basis::Editions => true,
            Basis::Recordings => false,
        });
        Behind {
            class,
            tracks,
            printed,
            basis: of.basis,
            editions: editions.map(|of| said(Evidence::Edition, of)).collect(),
            recordings: self
                .recordings
                .as_ref()
                .map(|of| said(Evidence::Recordings, of)),
        }
    }
}

#[cfg(test)]
mod tests;
