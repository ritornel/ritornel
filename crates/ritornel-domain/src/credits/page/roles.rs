//! What somebody did in one class of work, in words, by a vote among the
//! credits behind it.

use std::cmp::Reverse;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use super::super::{Basis, Identifier, Role, STUDIO};
use super::EntryRole;
use super::company::is_company_role;
use super::words::{Kind, Marks, Rank, Terms, Words};

/// The listener's tracks, by place from 0.
pub(super) type Tracks = BTreeSet<usize>;

/// What one release credits somebody with in one class.
pub(super) struct Said<'a> {
    /// Which release it is. Its scheme tells whose words these are.
    pub(super) release: &'a Identifier,
    /// Each role, on the listener's tracks, in the order given.
    pub(super) roles: Vec<(&'a Role, Tracks)>,
}

/// The credits behind somebody in one class.
pub(super) struct Behind<'a> {
    pub(super) class: &'a str,
    /// The tracks that they are credited on.
    pub(super) tracks: &'a Tracks,
    /// Those that the editions have them on.
    pub(super) printed: &'a Tracks,
    /// What credited them.
    pub(super) basis: Basis,
    /// What each edition says that credited them, if editions did.
    pub(super) editions: Vec<Said<'a>>,
    /// What the evidence of recordings says.
    pub(super) recordings: Option<Said<'a>>,
}

impl Behind<'_> {
    /// Whether whatever credited them has only a company's roles, also where no role of
    /// theirs is printed because the editions disagree.
    pub(super) fn is_company(&self) -> bool {
        let said = self.editions.iter().chain(&self.recordings);
        let mut roles = said.flat_map(|said| &said.roles).peekable();
        roles.peek().is_some() && roles.all(|(role, _)| is_company_role(&role.name))
    }

    /// Whether whatever credited them has only an assistant's roles, also where no role
    /// of theirs is printed because the editions word it differently.
    pub(super) fn assists(&self, words: &Words) -> bool {
        let said = self.editions.iter().chain(&self.recordings);
        let mut marks = said.flat_map(|said| {
            let words = words.of(&said.release.scheme);
            let roles = said.roles.iter();
            roles.map(|(role, _)| words.read(role, self.class).1)
        });
        let assists = |marks: Marks| marks.iter().any(|mark| mark.assists());
        marks.next().is_some_and(assists) && marks.all(assists)
    }

    /// The releases that these labels are from. The evidence of recordings counts
    /// where it alone credited them, named a role, or has them on more tracks.
    pub(super) fn releases(&self, labels: &[Label]) -> impl Iterator<Item = Identifier> {
        let named = labels
            .iter()
            .any(|of| of.role.basis.contains(&Basis::Recordings));
        let is_wider = self.tracks != self.printed;
        let is_recorded = self.basis == Basis::Recordings || named || is_wider;
        let recordings = self.recordings.iter().filter(move |_| is_recorded);
        let saying = self.editions.iter().chain(recordings);
        let saying = saying.filter(|said| !said.roles.is_empty());
        saying.map(|said| said.release.clone())
    }
}

/// One role, as it is printed, with what decides its place.
pub(super) struct Label {
    pub(super) role: EntryRole,
    pub(super) rank: Rank,
    pub(super) tier: Tier,
    /// Whether it is an assistant's work, as a second engineer's is.
    pub(super) assists: bool,
    /// Whether only a company has this role.
    pub(super) is_company: bool,
}

/// The order of roles among performers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Tier {
    /// An instrument, a voice or another part in the performance.
    Part,
    /// What was done for it: arranging, conducting or programming.
    Arranging,
    /// No more than that they performed.
    Unnamed,
}

impl Tier {
    /// Of a role by the name that its source has for it.
    fn of(role: &str, marks: &Marks) -> Self {
        const ARRANGING: [&str; 5] = [
            "arrang",
            "chorus master",
            "conduct",
            "orchestrat",
            "program",
        ];
        let role = role.to_ascii_lowercase();
        if ARRANGING.iter().any(|part| role.contains(part)) {
            Self::Arranging
        } else if role == "performer" && marks.is_empty() {
            Self::Unnamed
        } else {
            Self::Part
        }
    }
}

/// A role as one source has it. Roles of two sources are two roles, also when
/// they are spelled alike.
type Task<'a> = (&'a str, Terms);

/// One release's roles, by task: what it says of each, on which tracks, and
/// at which place.
type Sheet<'a> = BTreeMap<Task<'a>, Vec<(Marks, &'a Tracks, usize)>>;

/// How many roles of somebody in one class are put in the order that editions
/// print them in. Each is compared with every other for that. No album has
/// nearly as many, and an entry of the page lists fewer.
const MOST_COMPARED: usize = 200;

/// Words that may mean what more exact ones do, as they are printed. Of both the
/// exact one is kept. Alone they stay, as a "Bass" may be a double bass.
const LOOSE: [(&str, &str); 2] = [("Bass", "Bass guitar"), ("Voice", "Vocals")];

/// Roles with what is said of each, and on which tracks.
type Standing<'a> = BTreeMap<(Task<'a>, Marks), Tracks>;

/// What somebody did, most tracks first, then in the order that editions
/// print. Roles on the same tracks stay together. Empty when nobody says more
/// than that they took part.
pub(super) fn labels(behind: &Behind<'_>, words: &Words) -> Vec<Label> {
    let word = |(scheme, terms): &Task| words.of(scheme).word(terms, behind.class);
    let names = |task: &Task| word(task).kind == Kind::Task;
    let editions = behind.editions.iter();
    let editions = editions.map(|said| sheet(said, behind.class, words));
    let sheets: Vec<Sheet> = editions.filter(|sheet| !sheet.is_empty()).collect();
    // Those that say on which tracks go before any that do not know.
    let placed: Vec<Sheet> = sheets.iter().map(placed).collect();
    let placed: Vec<Sheet> = placed.into_iter().filter(|of| !of.is_empty()).collect();

    let mut standing = Standing::new();
    for task in vote(&placed, names).chain(vote(&sheets, names)) {
        for (marks, tracks) in marked(task, &sheets) {
            standing.insert((task.clone(), marks), tracks);
        }
    }
    limit(&mut standing, behind.printed);
    let recorded = behind.recordings.as_ref();
    let recorded = recorded.map(|said| sheet(said, behind.class, words));
    let by_recordings = behind.basis == Basis::Recordings;
    let mut found = Standing::new();
    // Work on one edition is for the editions to name, where they do.
    let is_studio = STUDIO.contains(&behind.class);
    if is_studio || !standing.keys().any(|(task, _)| names(task)) {
        for (task, said) in recorded.iter().flatten() {
            if by_recordings || names(task) {
                for (marks, tracks, _) in said {
                    let on = found.entry((task.clone(), marks.clone())).or_default();
                    on.extend(*tracks);
                }
            }
        }
        limit(&mut found, behind.tracks);
    }

    let mut printed: BTreeMap<String, Printed> = BTreeMap::new();
    let standing = standing.iter().map(|of| (of, behind.basis));
    let found = found.iter().map(|of| (of, Basis::Recordings));
    for ((variant, tracks), basis) in standing.chain(found) {
        let (task, marks) = variant;
        let worded = word(task);
        if worded.kind != Kind::Presence || !marks.is_empty() {
            let name = task.1.first().map_or("", String::as_str);
            let of = Printed {
                variants: BTreeSet::from([variant]),
                tracks: tracks.clone(),
                basis: BTreeSet::from([basis]),
                rank: worded.rank(marks),
                tier: Tier::of(name, marks),
                assists: marks.iter().any(|mark| mark.assists()),
                is_company: is_company_role(name),
            };
            match printed.entry(worded.label(marks)) {
                Entry::Vacant(entry) => _ = entry.insert(of),
                Entry::Occupied(mut entry) => entry.get_mut().join(of),
            }
        }
    }
    for (loose, exact) in LOOSE {
        if printed.contains_key(exact)
            && let Some(of) = printed.remove(loose)
            && let Some(known) = printed.get_mut(exact)
        {
            known.join(of);
        }
    }

    let mut compared: Vec<(&String, &Printed)> = printed.iter().collect();
    if compared.len() > MOST_COMPARED {
        compared.sort_by_cached_key(|(text, of)| {
            let first = sheets.iter().filter_map(|sheet| of.place(sheet)).min();
            (Reverse(of.tracks.len()), first.is_none(), first, *text)
        });
    }
    let others = compared.split_off(compared.len().min(MOST_COMPARED));
    let others: Vec<String> = others.into_iter().map(|(text, _)| text.clone()).collect();
    let places = sheets.iter().map(|sheet| {
        let places = compared.iter().map(|(_, of)| of.place(sheet));
        places.collect::<Vec<_>>()
    });
    let beats = beats(compared.len(), &places.collect::<Vec<_>>());
    // The best of those on the same tracks, and the first by alphabet.
    let mut groups: BTreeMap<&Tracks, (usize, &String)> = BTreeMap::new();
    for ((text, of), beats) in compared.iter().zip(&beats) {
        let (most, first) = groups.entry(&of.tracks).or_insert((*beats, text));
        (*most, *first) = ((*most).max(*beats), (*first).min(text));
    }
    let order = compared.into_iter().zip(beats).map(|((text, of), beats)| {
        let group = groups
            .get(&of.tracks)
            .map(|(most, first)| (Reverse(*most), *first));
        (Reverse(of.tracks.len()), group, Reverse(beats), text)
    });
    let mut order: Vec<_> = order.collect();
    order.sort_unstable();
    let order: Vec<String> = order.into_iter().map(|(.., text)| text.clone()).collect();
    let labels = order.into_iter().chain(others).filter_map(|text| {
        let of = printed.remove(&text)?;
        Some(Label {
            role: EntryRole {
                text,
                tracks: of.tracks,
                basis: of.basis,
                implied: false,
            },
            rank: of.rank,
            tier: of.tier,
            assists: of.assists,
            is_company: of.is_company,
        })
    });
    labels.collect()
}

/// The roles of a release.
fn sheet<'a>(said: &'a Said<'a>, class: &str, words: &Words) -> Sheet<'a> {
    let scheme = said.release.scheme.as_str();
    let words = words.of(scheme);
    let mut sheet = Sheet::new();
    for (place, (role, tracks)) in said.roles.iter().enumerate() {
        let (roles, marks) = words.read(role, class);
        for terms in roles {
            let said = sheet.entry((scheme, terms)).or_default();
            said.push((marks.clone(), tracks, place));
        }
    }
    sheet
}

/// The roles of a release that are on tracks it could make out.
fn placed<'a>(sheet: &Sheet<'a>) -> Sheet<'a> {
    let mut sheet = sheet.clone();
    sheet.retain(|_, said| {
        said.retain(|(_, tracks, _)| !tracks.is_empty());
        !said.is_empty()
    });
    sheet
}

/// How many of the others each of `count` labels goes before in more editions
/// than after, where each edition has the place of every label it gives.
fn beats(count: usize, editions: &[Vec<Option<usize>>]) -> Vec<usize> {
    let mut lead = vec![vec![0_isize; count]; count];
    for places in editions {
        for (lead, this) in lead.iter_mut().zip(places) {
            for (lead, other) in lead.iter_mut().zip(places) {
                if let (Some(this), Some(other)) = (this, other) {
                    *lead += other.cmp(this) as isize;
                }
            }
        }
    }
    let beaten = |lead: Vec<isize>| lead.into_iter().filter(|lead| *lead > 0).count();
    lead.into_iter().map(beaten).collect()
}

/// The roles that at least half of the editions give. One that names what
/// somebody did also stands when two editions agree on it, and they are half
/// of those that name anything: others may say no more than "Performer".
fn vote<'s, 'a>(
    sheets: &'s [Sheet<'a>],
    names: impl Fn(&Task<'a>) -> bool,
) -> impl Iterator<Item = &'s Task<'a>> {
    let mut votes: BTreeMap<&Task, usize> = BTreeMap::new();
    for task in sheets.iter().flat_map(BTreeMap::keys) {
        *votes.entry(task).or_default() += 1;
    }
    let naming = sheets.iter().filter(|sheet| sheet.keys().any(&names));
    let naming = naming.count();
    votes.into_iter().filter_map(move |(task, count)| {
        let half = 2 * count >= sheets.len();
        let agreed = count > 1 && 2 * count >= naming && names(task);
        (half || agreed).then_some(task)
    })
}

/// The marks that a role has, each set of them on its own tracks. On a track
/// those stand that at least half of the editions with the role there give, or
/// else those that most give. To stand by its half, no mark at all takes more
/// than that, as an edition that prints none says nothing against one that does.
/// Where no edition can say on which tracks a set is, half of all those with the
/// role must give it.
fn marked(task: &Task<'_>, sheets: &[Sheet<'_>]) -> BTreeMap<Marks, Tracks> {
    let having: Vec<_> = sheets.iter().filter_map(|sheet| sheet.get(task)).collect();
    let mut given: BTreeMap<Option<usize>, BTreeMap<&Marks, BTreeSet<usize>>> = BTreeMap::new();
    for (edition, said) in having.iter().enumerate() {
        for (marks, tracks, _) in *said {
            let unknown = tracks.is_empty().then_some(None);
            for track in tracks.iter().copied().map(Some).chain(unknown) {
                let by = given.entry(track).or_default().entry(marks).or_default();
                by.insert(edition);
            }
        }
    }
    let mut marked: BTreeMap<Marks, Tracks> = BTreeMap::new();
    // The tracks that are not known come last.
    for (track, sets) in given.iter().rev() {
        let here: BTreeSet<_> = sets.values().flatten().collect();
        let here = track.map_or(having.len(), |_| here.len());
        let stands = |(marks, by): &(&&Marks, &BTreeSet<usize>)| {
            2 * by.len() > here || 2 * by.len() == here && !marks.is_empty()
        };
        let settled = sets.iter().any(|of| stands(&of)) || track.is_none() && !marked.is_empty();
        let most = sets.values().map(BTreeSet::len).max();
        for (marks, by) in sets {
            if stands(&(marks, by)) || !settled && Some(by.len()) == most {
                marked.entry((*marks).clone()).or_default().extend(track);
            }
        }
    }
    marked
}

/// Keeps roles within the tracks that the merge has somebody on. Where those
/// are not known, neither are those of any role. A role that is only on others
/// is left out.
fn limit(standing: &mut Standing<'_>, tracks: &Tracks) {
    standing.retain(|_, on| {
        let elsewhere = !tracks.is_empty() && !on.is_empty() && on.is_disjoint(tracks);
        on.retain(|track| tracks.contains(track));
        !elsewhere
    });
}

/// The roles that are printed alike.
struct Printed<'s, 'a> {
    variants: BTreeSet<&'s (Task<'a>, Marks)>,
    tracks: Tracks,
    basis: BTreeSet<Basis>,
    rank: Rank,
    tier: Tier,
    assists: bool,
    is_company: bool,
}

impl Printed<'_, '_> {
    /// Adds another that is printed alike. A role that its source's file does not
    /// list may read like one with a mark.
    fn join(&mut self, other: Self) {
        self.variants.extend(other.variants);
        self.tracks.extend(other.tracks);
        self.basis.extend(other.basis);
        self.rank = self.rank.min(other.rank);
        self.tier = self.tier.min(other.tier);
        self.assists &= other.assists;
        self.is_company &= other.is_company;
    }

    /// Where an edition first gives any of these roles: with the same marks, or
    /// else with others.
    fn place(&self, sheet: &Sheet<'_>) -> Option<usize> {
        let places = |same: bool| {
            let said = self
                .variants
                .iter()
                .filter_map(|(task, marks)| Some((sheet.get(task)?, marks)));
            let places = said.flat_map(|(said, marks)| {
                let said = said
                    .iter()
                    .filter(move |(given, ..)| !same || given == marks);
                said.map(|(.., place)| *place)
            });
            places.min()
        };
        places(true).or_else(|| places(false))
    }
}
