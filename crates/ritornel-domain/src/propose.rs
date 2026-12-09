//! Album proposals: what MusicBrainz's replies about a library's discs
//! propose each disc is, and the tag values a yes would put on its files.
//! See "Album proposals" in docs/internals/corrections.md.
//!
//! Proposals are derived, as plays are: a pure function of the disc
//! layouts, the current replies and the files' facts, versioned by
//! [`PROPOSER_VERSION`]. A proposal's ID is computed from its kind and its
//! anchor, the first-seen file it is about, so deriving again gives the
//! same proposal.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_contract::hex;
use sha1::{Digest, Sha1};

use crate::extract::{PRIMARY_TYPES, parse_date};
use crate::key::{LookupReplyKey, SourceItemKey};
use crate::library::{Item, Library, Noes};
use crate::values::{Origin, Value};
use crate::{Facts, Policy};

/// The version of how proposals are worked out. 2: the discs of an album
/// are proposed as one release of it, too. 3: a disc joined to the first
/// takes its whole album credit, listed names and sort name included.
pub const PROPOSER_VERSION: u32 = 3;

/// One layout of one folder's files, as the proposer reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscLayout {
    /// Its disc ID.
    pub disc_id: String,
    /// Whether it may not be the disc's.
    pub provisional: bool,
    /// How the layouts of its disc ID were found, every copy of it in the
    /// library included, as a proposal shows them: each method with the
    /// sidecar revision it was read from.
    pub found: String,
    /// The source items it places, in the order of their positions. Empty
    /// for a layout whose positions fit no file, such as a drive's log of
    /// a rip whose files lost their gaps.
    pub items: Vec<SourceItemKey>,
    /// The position on the disc of each of those items, from 1: its track.
    pub positions: Vec<u32>,
}

/// One folder's layouts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderDiscs {
    /// The folder, with its root, as [`Item::folder`] names it.
    pub folder: String,
    /// Its layouts.
    pub layouts: Vec<DiscLayout>,
}

/// What the current reply about a disc says of one release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyRelease {
    /// The reply it is read from, by the caller's key.
    pub reply: LookupReplyKey,
    /// The release's MusicBrainz ID.
    pub release: String,
    /// Its album: the release group's MusicBrainz ID.
    pub group: String,
    /// The album's title.
    pub group_title: Option<String>,
    /// Who the album is credited to, as written.
    pub artist: String,
    /// The album's kind, as MusicBrainz writes it.
    pub primary_type: Option<String>,
    /// When the album first came out.
    pub first_date: Option<String>,
    /// The release's own title, which may name its edition.
    pub title: Option<String>,
    /// When the release came out.
    pub date: Option<String>,
    /// Where it came out.
    pub country: Option<String>,
    /// How many media it has.
    pub media: Option<u32>,
    /// Which of the release's media the disc is, from 1.
    pub positions: Vec<u32>,
}

/// What a yes to a candidate would change, worked out cheaply. A preview
/// says exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Change {
    /// Only an ID.
    Knows,
    /// A kind or a first date as well.
    Gains,
    /// Files join or part: an album title, a credit or a disc number.
    Moves,
}

impl Change {
    /// The change as it is stored.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Knows => "knows",
            Self::Gains => "gains",
            Self::Moves => "moves",
        }
    }
}

/// One album a disc may be on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The release group's MusicBrainz ID.
    pub release_group: String,
    /// Its title.
    pub title: Option<String>,
    /// Who it is credited to.
    pub artist: String,
    /// Its kind, as tags name it: `album`, `single`, `ep`.
    pub primary_type: Option<String>,
    /// When it first came out, as a date tag holds one.
    pub first_date: Option<String>,
    /// How many of the replies' releases are of it.
    pub releases: u32,
    /// What a yes would change.
    pub change: Change,
    /// The values a yes would put on the files.
    pub values: Vec<Value>,
    /// The files of the disc a yes joins this one onto, the album's first,
    /// when it joins it to another: what the yes puts together, and where
    /// it takes the album's title and credit from.
    pub onto: Vec<SourceItemKey>,
    /// For an edition: the release's MusicBrainz ID. Its title and date
    /// are then the release's own, not the album's.
    pub release: Option<String>,
    /// For an edition: where the release came out.
    pub country: Option<String>,
    /// For an edition: how many media the release has.
    pub media: Option<u32>,
}

/// What a proposal rests on: one layout of a disc and the reply about it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RestsOn {
    /// The layout's disc ID.
    pub disc_id: String,
    /// The current reply about it, by the caller's key.
    pub reply: LookupReplyKey,
    /// How the layouts of the disc ID were found, as shown.
    pub found: String,
}

/// One proposal: that one disc of the library is one album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    /// Its ID, computed from its kind and its anchor, and for an edition
    /// its album.
    pub id: [u8; 16],
    /// Its kind: `album`, or `edition`.
    pub kind: &'static str,
    /// The first-seen file it is about.
    pub anchor: SourceItemKey,
    /// The anchor of its group: the first-seen file among the discs whose
    /// likeliest candidate is the same album.
    pub group: SourceItemKey,
    /// The folder, as [`Item::folder`] names it.
    pub folder: String,
    /// Its subject: the files of the disc.
    pub items: Vec<SourceItemKey>,
    /// What it rests on: the disc's own layouts and replies, and those of
    /// the other discs its candidates' values were worked out with.
    pub rests_on: Vec<RestsOn>,
    /// Its candidates, the likeliest first.
    pub candidates: Vec<Candidate>,
    /// A digest of all of it: a yes names the fingerprint it was shown.
    pub fingerprint: String,
}

/// One release of an album, as a disc's replies name it: every position
/// any of them gives the disc on it.
struct Seen<'a> {
    release: &'a ReplyRelease,
    positions: BTreeSet<u32>,
}

/// One disc, as it is being proposed for.
struct Disc<'a> {
    folder: &'a str,
    items: Vec<SourceItemKey>,
    /// Each file's track on the disc, from its first layout that places it.
    tracks: HashMap<SourceItemKey, u32>,
    /// Whether every layout of the folder places each file at the same
    /// track.
    tracks_agree: bool,
    rests_on: Vec<RestsOn>,
    /// Each album its replies name, with its releases.
    albums: BTreeMap<&'a str, Vec<Seen<'a>>>,
}

impl Disc<'_> {
    /// The medium the disc is of an album: the one position every release
    /// of it that holds the disc gives, if they all give one and the same.
    fn position(&self, group: &str) -> Option<u32> {
        let releases = self.albums.get(group)?;
        let one = |seen: &Seen<'_>| match seen.positions.iter().collect::<Vec<_>>()[..] {
            [only] => Some(*only),
            _ => None,
        };
        let first = one(releases.first()?)?;
        releases
            .iter()
            .all(|seen| one(seen) == Some(first))
            .then_some(first)
    }
}

/// A kind as tags name it, if it is a primary kind.
fn kind(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    PRIMARY_TYPES.contains(&lower.as_str()).then_some(lower)
}

/// The discs of one folder: each set of files its layouts place, with the
/// layouts that place them. Layouts whose sets overlap are of one disc. A
/// layout that places no file belongs to the folder's one disc, if it has
/// only one; otherwise to none.
fn discs_of<'a>(
    folder: &'a FolderDiscs,
    replies: &'a HashMap<String, Vec<ReplyRelease>>,
    eligible: &HashMap<SourceItemKey, &Item>,
) -> Vec<Disc<'a>> {
    let usable = folder
        .layouts
        .iter()
        .filter(|layout| !layout.provisional && replies.contains_key(&layout.disc_id));
    let mut sets: Vec<(BTreeSet<SourceItemKey>, Vec<&DiscLayout>)> = Vec::new();
    let mut loose: Vec<&DiscLayout> = Vec::new();
    for layout in usable {
        let placed: BTreeSet<SourceItemKey> = layout
            .items
            .iter()
            .copied()
            .filter(|item| eligible.contains_key(item))
            .collect();
        if placed.is_empty() {
            loose.push(layout);
            continue;
        }
        let mut joined = (placed, vec![layout]);
        sets.retain(|(items, layouts)| {
            if items.is_disjoint(&joined.0) {
                return true;
            }
            joined.0.extend(items.iter().copied());
            joined.1.extend(layouts.iter().copied());
            false
        });
        sets.push(joined);
    }
    if let [(_, layouts)] = sets.as_mut_slice() {
        layouts.extend(loose);
    }
    let first_seen = |id: &SourceItemKey| {
        eligible
            .get(id)
            .map_or((i64::MAX, *id), |item| (item.first_seen_ms, *id))
    };
    sets.into_iter()
        .map(|(items, layouts)| {
            let mut items: Vec<SourceItemKey> = items.into_iter().collect();
            items.sort_by_key(first_seen);
            let mut albums: BTreeMap<&str, Vec<Seen<'_>>> = BTreeMap::new();
            let mut rests_on = Vec::new();
            let mut tracks: HashMap<SourceItemKey, u32> = HashMap::new();
            for layout in &layouts {
                for (item, position) in layout.items.iter().zip(&layout.positions) {
                    // A whole-disc image is at no track of its own.
                    if *position > 0 {
                        tracks.entry(*item).or_insert(*position);
                    }
                }
            }
            // Every layout of the folder, looked up or not, puts each file
            // at the same track, or makes it the whole disc in each.
            let mut placed: HashMap<SourceItemKey, u32> = HashMap::new();
            let tracks_agree = folder
                .layouts
                .iter()
                .filter(|layout| !layout.provisional)
                .flat_map(|layout| layout.items.iter().zip(&layout.positions))
                .filter(|(item, _)| items.contains(item))
                .all(|(item, position)| placed.entry(*item).or_insert(*position) == position);
            for layout in layouts {
                for release in replies.get(&layout.disc_id).into_iter().flatten() {
                    let seen = albums.entry(release.group.as_str()).or_default();
                    match seen
                        .iter_mut()
                        .find(|had| had.release.release == release.release)
                    {
                        Some(had) => had.positions.extend(release.positions.iter().copied()),
                        None => seen.push(Seen {
                            release,
                            positions: release.positions.iter().copied().collect(),
                        }),
                    }
                    let rest = RestsOn {
                        disc_id: layout.disc_id.clone(),
                        reply: release.reply,
                        found: layout.found.clone(),
                    };
                    if !rests_on.contains(&rest) {
                        rests_on.push(rest);
                    }
                }
            }
            Disc {
                folder: &folder.folder,
                items,
                tracks,
                tracks_agree,
                rests_on,
                albums,
            }
        })
        .collect()
}

/// The proposals the layouts, the replies and the files give. `public_ids`
/// gives each source item's public ID, which a proposal's ID is computed
/// from. A file whose album was answered is in none.
pub fn propose(
    library: &Library,
    folders: &[FolderDiscs],
    replies: &HashMap<String, Vec<ReplyRelease>>,
    public_ids: &HashMap<SourceItemKey, [u8; 16]>,
    policy: &Policy,
) -> Vec<Proposal> {
    // The files' facts as the catalog reads them, after the disc rules.
    let projected = crate::discs::apply(library, policy);
    let library = projected.as_ref().unwrap_or(library);
    let eligible: HashMap<SourceItemKey, &Item> = library
        .items
        .iter()
        .filter(|item| !item.retired)
        .map(|item| (item.id, item))
        .collect();
    // The album an answer gave a file, if one did. Such a file is in no
    // album proposal: until it is undone, the answer is what it is. Its disc
    // is still one of that album's discs, which the others are joined to.
    let noes = &library.noes;
    let answered = |id: &SourceItemKey| {
        eligible
            .get(id)
            .filter(|item| item.held.contains(&"mb_release_group"))
            .and_then(|item| item.facts.release_group_mbid.as_deref())
    };
    let first_seen = |id: &SourceItemKey| {
        eligible
            .get(id)
            .map_or((i64::MAX, *id), |item| (item.first_seen_ms, *id))
    };
    // A file that names neither its album nor any artist would take the
    // album's title from a yes and no credit, and show under no artist
    // with songs named for their files: a disc with such a file is not
    // proposed for until its songs and credit can be answered too.
    let unnamed = |id: &SourceItemKey| {
        eligible.get(id).is_some_and(|item| {
            item.facts.album.is_none()
                && item.facts.artist.is_empty()
                && item.facts.album_artist.is_empty()
        })
    };
    let discs: Vec<Disc<'_>> = folders
        .iter()
        .flat_map(|folder| discs_of(folder, replies, &eligible))
        .filter(|disc| !disc.albums.is_empty() && !disc.items.iter().any(unnamed))
        .collect();
    let mut proposals = Vec::new();
    for disc in &discs {
        let subject: Vec<SourceItemKey> = disc
            .items
            .iter()
            .copied()
            .filter(|id| answered(id).is_none() && !noes.stopped(*id, "album"))
            .collect();
        let Some(anchor) = subject.first().copied() else {
            continue;
        };
        let mut rests_on = disc.rests_on.clone();
        let mut candidates: Vec<Candidate> = Vec::new();
        for (group, seen) in &disc.albums {
            if noes.declined(&subject, group) {
                continue;
            }
            let pick = |value: fn(&ReplyRelease) -> Option<&String>| {
                seen.iter().find_map(|seen| value(seen.release)).cloned()
            };
            let mut candidate = Candidate {
                release_group: (*group).to_owned(),
                title: pick(|release| release.group_title.as_ref()),
                artist: seen
                    .first()
                    .map(|seen| seen.release.artist.clone())
                    .unwrap_or_default(),
                primary_type: pick(|release| release.primary_type.as_ref())
                    .and_then(|text| kind(&text)),
                first_date: pick(|release| release.first_date.as_ref())
                    .and_then(|date| parse_date(&date).map(|(date, _)| date)),
                releases: u32::try_from(seen.len()).unwrap_or(u32::MAX),
                change: Change::Knows,
                values: Vec::new(),
                onto: Vec::new(),
                release: None,
                country: None,
                media: None,
            };
            // Another disc an answer gave an album is of that album alone.
            let cluster: Vec<&Disc<'_>> = discs
                .iter()
                .filter(|other| {
                    other.albums.contains_key(group)
                        && (std::ptr::eq(*other, disc)
                            || (other
                                .items
                                .iter()
                                .filter_map(answered)
                                .all(|held| held == *group)
                                && !noes.apart(&disc.items, &other.items)
                                && !noes.declined(&other.items, group)
                                && !other.items.iter().any(|id| noes.stopped(*id, "album"))))
                })
                .collect();
            let (values, change, joined, onto) =
                values_for(disc, &subject, &cluster, &candidate, &eligible);
            candidate.onto = onto;
            for other in joined {
                for rest in &other.rests_on {
                    if !rests_on.contains(rest) {
                        rests_on.push(rest.clone());
                    }
                }
            }
            candidate.values = values;
            candidate.change = change;
            candidates.push(candidate);
        }
        candidates.sort_by(|a, b| {
            b.releases
                .cmp(&a.releases)
                .then_with(|| a.release_group.cmp(&b.release_group))
        });
        // Every album said no to: nothing is left to ask.
        if candidates.is_empty() {
            continue;
        }
        rests_on.sort();
        proposals.push(Proposal {
            id: proposal_id("album", public_ids.get(&anchor)),
            kind: "album",
            anchor,
            group: anchor,
            folder: disc.folder.to_owned(),
            items: subject,
            rests_on,
            candidates,
            fingerprint: String::new(),
        });
    }
    proposals.extend(editions(&discs, &eligible, public_ids, noes));
    // A group is every proposal whose likeliest candidate is the same
    // album, named by the first-seen anchor among them.
    let mut groups: HashMap<String, SourceItemKey> = HashMap::new();
    for proposal in &proposals {
        if let Some(top) = proposal.candidates.first() {
            let group = groups
                .entry(top.release_group.clone())
                .or_insert(proposal.anchor);
            if first_seen(&proposal.anchor) < first_seen(group) {
                *group = proposal.anchor;
            }
        }
    }
    for proposal in &mut proposals {
        if let Some(top) = proposal.candidates.first()
            && let Some(group) = groups.get(&top.release_group)
        {
            proposal.group = *group;
        }
        proposal.fingerprint = fingerprint(proposal, public_ids);
    }
    proposals
}

/// Edition proposals: for an album the library holds two or more discs of,
/// the releases of it that hold every one of them, each at a medium of its
/// own. A yes says which release the discs are, and puts each file's disc
/// and track on it. A file an answer gave a release is in none, and an
/// album some discs of which are the same medium of every release, such as
/// two copies of one disc, gets none.
fn editions(
    discs: &[Disc<'_>],
    eligible: &HashMap<SourceItemKey, &Item>,
    public_ids: &HashMap<SourceItemKey, [u8; 16]>,
    noes: &Noes,
) -> Vec<Proposal> {
    let held = |id: &SourceItemKey, field: &str| {
        eligible
            .get(id)
            .is_some_and(|item| item.held.contains(&field))
    };
    let first_seen = |id: &SourceItemKey| {
        eligible
            .get(id)
            .map_or((i64::MAX, *id), |item| (item.first_seen_ms, *id))
    };
    // Each album's discs. A disc an answer gave another album is not one
    // of this one's.
    let mut albums: BTreeMap<&str, Vec<&Disc<'_>>> = BTreeMap::new();
    for disc in discs {
        for group in disc.albums.keys() {
            let elsewhere = disc.items.iter().any(|id| {
                held(id, "mb_release_group")
                    && eligible
                        .get(id)
                        .and_then(|item| item.facts.release_group_mbid.as_deref())
                        != Some(*group)
            });
            // Nor is one said no to as this album, or asked no more about.
            let refused = noes.declined(&disc.items, group)
                || disc.items.iter().any(|id| noes.stopped(*id, "edition"));
            if !elsewhere && !refused {
                albums.entry(group).or_default().push(disc);
            }
        }
    }
    let mut proposals = Vec::new();
    for (group, members) in albums {
        // Discs whose layouts place a file at two tracks do not say which
        // track of the release it is.
        if members.len() < 2 || members.iter().any(|disc| !disc.tracks_agree) {
            continue;
        }
        // Discs kept apart are not one release.
        let kept_apart = members.iter().enumerate().any(|(at, one)| {
            members
                .iter()
                .skip(at + 1)
                .any(|other| noes.apart(&one.items, &other.items))
        });
        if kept_apart {
            continue;
        }
        let mut subject: Vec<SourceItemKey> = members
            .iter()
            .flat_map(|disc| disc.items.iter().copied())
            .filter(|id| !held(id, "mb_release") && !noes.stopped(*id, "edition"))
            .collect();
        subject.sort_by_key(first_seen);
        let Some(anchor) = subject.first().copied() else {
            continue;
        };
        // The medium each disc is of a release: one, if every reply about
        // it gives one.
        let medium = |disc: &Disc<'_>, release: &str| -> Option<u32> {
            let seen = disc
                .albums
                .get(group)?
                .iter()
                .find(|seen| seen.release.release == release)?;
            match seen.positions.iter().collect::<Vec<_>>()[..] {
                [only] => Some(*only),
                _ => None,
            }
        };
        let releases: BTreeSet<&str> = members
            .iter()
            .filter_map(|disc| disc.albums.get(group))
            .flatten()
            .map(|seen| seen.release.release.as_str())
            .collect();
        // The discs with files to say a release of, and those an answer
        // has already put on one.
        let (asked, settled): (Vec<&Disc<'_>>, Vec<&Disc<'_>>) = members
            .iter()
            .partition(|disc| disc.items.iter().any(|id| subject.contains(id)));
        let mut candidates = Vec::new();
        for release in releases {
            if noes.declined(&subject, release) {
                continue;
            }
            let Some(media): Option<Vec<u32>> =
                asked.iter().map(|disc| medium(disc, release)).collect()
            else {
                continue;
            };
            let distinct: BTreeSet<&u32> = media.iter().collect();
            if distinct.len() != media.len() {
                continue;
            }
            // A disc already said is put with these when it is another
            // medium of the same release, and one said to be another
            // release rules this one out. One this release does not hold
            // is not of it, and one that is the same medium as a disc of
            // these makes these another copy, put with none of the first's.
            let said: Vec<(&&Disc<'_>, u32)> = settled
                .iter()
                .filter(|disc| disc.items.iter().any(|id| held(id, "mb_release")))
                .filter_map(|disc| Some((disc, medium(disc, release)?)))
                .collect();
            let copy = said.iter().any(|(_, number)| distinct.contains(number));
            let mut onto: Vec<SourceItemKey> = Vec::new();
            let mut other_release = false;
            for (disc, _) in said.iter().filter(|_| !copy) {
                other_release |= disc.items.iter().any(|id| {
                    eligible
                        .get(id)
                        .and_then(|item| item.facts.release_mbid.as_deref())
                        != Some(release)
                });
                onto.extend(disc.items.iter().copied());
            }
            let discs = asked.len() + if copy { 0 } else { said.len() };
            if other_release || discs < 2 {
                continue;
            }
            onto.sort_unstable();
            let Some(about) = members
                .iter()
                .filter_map(|disc| disc.albums.get(group))
                .flatten()
                .find(|seen| seen.release.release == release)
                .map(|seen| seen.release)
            else {
                continue;
            };
            let mut values = Vec::new();
            let mut change = Change::Knows;
            for (disc, number) in asked.iter().zip(&media) {
                for id in disc.items.iter().filter(|id| subject.contains(id)) {
                    let Some(item) = eligible.get(id) else {
                        continue;
                    };
                    let track = disc.tracks.get(id).copied();
                    let facts = &item.facts;
                    if facts.release_mbid.as_deref() != Some(release)
                        || facts.disc != Some(i64::from(*number))
                        || track.is_some_and(|track| facts.track != Some(i64::from(track)))
                    {
                        change = Change::Moves;
                    }
                    let mut say = |field, value: String| {
                        values.push(Value {
                            item: *id,
                            field,
                            ordinal: 0,
                            value: Some(value),
                            origin: Origin::Catalog,
                        });
                    };
                    say("mb_release", release.to_owned());
                    say("disc_number", number.to_string());
                    if let Some(track) = track {
                        say("track_number", track.to_string());
                    }
                }
            }
            values.sort();
            candidates.push(Candidate {
                release_group: group.to_owned(),
                title: about.title.clone(),
                artist: about.artist.clone(),
                primary_type: about.primary_type.as_deref().and_then(kind),
                first_date: about
                    .date
                    .as_deref()
                    .and_then(parse_date)
                    .map(|(date, _)| date),
                releases: 1,
                change,
                values,
                onto,
                release: Some(release.to_owned()),
                country: about.country.clone(),
                media: about.media,
            });
        }
        if candidates.is_empty() {
            continue;
        }
        let mut rests_on: Vec<RestsOn> = members
            .iter()
            .flat_map(|disc| disc.rests_on.iter().cloned())
            .collect();
        rests_on.sort();
        rests_on.dedup();
        let folder = members
            .iter()
            .find(|disc| disc.items.contains(&anchor))
            .map_or("", |disc| disc.folder);
        proposals.push(Proposal {
            // Of the album too: the same discs may be proposed as a release
            // of each of two albums.
            id: proposal_id(&format!("edition {group}"), public_ids.get(&anchor)),
            kind: "edition",
            anchor,
            group: anchor,
            folder: folder.to_owned(),
            items: subject,
            rests_on,
            candidates,
            fingerprint: String::new(),
        });
    }
    proposals
}

impl Noes {
    /// Whether a no stops these files being asked about for `kind`: a
    /// stop on an album proposal stops its editions too, which rest on a
    /// yes to the album.
    fn stopped(&self, item: SourceItemKey, kind: &str) -> bool {
        self.stop_asking.iter().any(|(stopped, items)| {
            stopped
                .as_deref()
                .is_none_or(|stopped| stopped == kind || (stopped, kind) == ("album", "edition"))
                && items.contains(&item)
        })
    }

    /// Whether `candidate` was said no to for most of these files: a no
    /// still applies to a subject that has changed while most of it
    /// carries it.
    fn declined(&self, subject: &[SourceItemKey], candidate: &str) -> bool {
        let said: BTreeSet<SourceItemKey> = self
            .not_candidate
            .iter()
            .filter(|(declined, _)| declined == candidate)
            .flat_map(|(_, items)| items.iter().copied())
            .collect();
        let covered = subject.iter().filter(|id| said.contains(id)).count();
        covered > 0 && covered * 2 >= subject.len()
    }

    /// Whether files of `one` and of `other` were kept apart.
    fn apart(&self, one: &[SourceItemKey], other: &[SourceItemKey]) -> bool {
        let any = |items: &[SourceItemKey], side: &[SourceItemKey]| {
            items.iter().any(|item| side.contains(item))
        };
        self.apart.iter().any(|(left, right)| {
            (any(one, left) && any(other, right)) || (any(one, right) && any(other, left))
        })
    }
}

/// A proposal's ID: a digest of its kind and its anchor's public ID.
pub fn proposal_id(kind: &str, anchor: Option<&[u8; 16]>) -> [u8; 16] {
    let mut hash = Sha1::new();
    hash.update(b"ritornel proposal\0");
    hash.update(kind.as_bytes());
    hash.update([0]);
    hash.update(anchor.copied().unwrap_or_default());
    let digest = hash.finalize();
    let mut id = [0u8; 16];
    for (to, from) in id.iter_mut().zip(digest.iter()) {
        *to = *from;
    }
    id
}

/// A digest of everything a proposal shows: its folder, its group, its
/// files, what it rests on, and every candidate with its values.
fn fingerprint(proposal: &Proposal, public_ids: &HashMap<SourceItemKey, [u8; 16]>) -> String {
    let mut hash = Sha1::new();
    hash.update(proposal.id);
    hash.update(proposal.folder.as_bytes());
    hash.update([0]);
    hash.update(public_ids.get(&proposal.group).copied().unwrap_or_default());
    for item in &proposal.items {
        hash.update(public_ids.get(item).copied().unwrap_or_default());
    }
    for rest in &proposal.rests_on {
        hash.update(rest.disc_id.as_bytes());
        hash.update(rest.reply.raw().to_be_bytes());
        hash.update(rest.found.as_bytes());
        hash.update([0]);
    }
    // Each field by itself, a text with its length, so that no two
    // candidates hash alike and a change to how one prints changes nothing.
    let text = |hash: &mut Sha1, text: Option<&str>| match text {
        Some(text) => {
            hash.update([1]);
            hash.update((text.len() as u64).to_be_bytes());
            hash.update(text.as_bytes());
        }
        None => hash.update([0]),
    };
    let file = |item: &SourceItemKey| public_ids.get(item).copied().unwrap_or_default();
    for candidate in &proposal.candidates {
        // Every field, so that one added is hashed or named here.
        let Candidate {
            release_group,
            title,
            artist,
            primary_type,
            first_date,
            releases,
            change,
            values,
            onto,
            release,
            country,
            media,
        } = candidate;
        text(&mut hash, Some(release_group));
        text(&mut hash, title.as_deref());
        text(&mut hash, Some(artist));
        text(&mut hash, primary_type.as_deref());
        text(&mut hash, first_date.as_deref());
        hash.update(releases.to_be_bytes());
        text(&mut hash, Some(change.as_str()));
        hash.update((values.len() as u64).to_be_bytes());
        for value in values {
            hash.update(file(&value.item));
            text(&mut hash, Some(value.field));
            hash.update(value.ordinal.to_be_bytes());
            text(&mut hash, value.value.as_deref());
            text(&mut hash, Some(value.origin.name()));
        }
        hash.update((onto.len() as u64).to_be_bytes());
        for item in onto {
            hash.update(file(item));
        }
        text(&mut hash, release.as_deref());
        text(&mut hash, country.as_deref());
        match media {
            Some(media) => {
                hash.update([1]);
                hash.update(media.to_be_bytes());
            }
            None => hash.update([0]),
        }
    }
    hex::encode(&hash.finalize())
}

/// An album title and its credit, every field of it: names as written and
/// listed, sort name and IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Credit<'a> {
    album: &'a String,
    artist: &'a [String],
    artists: &'a [String],
    sort: &'a Option<String>,
    mbids: &'a [String],
}

impl<'a> Credit<'a> {
    /// Who the credit names: everything but its sort name.
    fn who(&self) -> (&'a String, &'a [String], &'a [String], &'a [String]) {
        (self.album, self.artist, self.artists, self.mbids)
    }
}

fn credit_of(facts: &Facts) -> Option<Credit<'_>> {
    Some(Credit {
        album: facts.album.as_ref()?,
        artist: &facts.album_artist,
        artists: &facts.album_artists,
        sort: &facts.album_artist_sort,
        mbids: &facts.album_artist_mbids,
    })
}

/// The values a yes to `candidate` would put on `subject`, the disc's
/// files no answer gave an album, what that would change, and the other discs it was worked out with. Every file
/// gets the album's ID, and its kind and first date where the catalogue
/// knows them. Where other discs of the library are on the same album, each
/// as one medium of it and no two as the same, the yes joins them: each
/// file gets its disc's number, and the files of every disc but the first
/// take the first disc's album title and its whole credit, listed names,
/// sort name and IDs included, where their own differ. A file with no
/// album title gets the album's.
fn values_for<'a, 'b>(
    disc: &Disc<'_>,
    subject: &[SourceItemKey],
    cluster: &[&'b Disc<'a>],
    candidate: &Candidate,
    items: &HashMap<SourceItemKey, &Item>,
) -> (Vec<Value>, Change, Vec<&'b Disc<'a>>, Vec<SourceItemKey>) {
    let group = candidate.release_group.as_str();
    let mut values = Vec::new();
    let mut change = Change::Knows;
    let mut say =
        |item: SourceItemKey, field: &'static str, ordinal: u32, value: Option<&str>, origin| {
            values.push(Value {
                item,
                field,
                ordinal,
                value: value.map(str::to_owned),
                origin,
            });
        };
    let positions: Vec<Option<u32>> = cluster.iter().map(|other| other.position(group)).collect();
    let distinct: BTreeSet<u32> = positions.iter().flatten().copied().collect();
    let joins = cluster.len() > 1 && distinct.len() == cluster.len();
    let first = cluster
        .iter()
        .zip(&positions)
        .min_by_key(|(_, at)| **at)
        .map(|(other, _)| *other);
    // The first disc's album title and credit, as the catalog reads them:
    // its files' most usual, and among equals the first-seen file's.
    let kept: Option<Credit<'_>> = first.and_then(|first| {
        let mut members: Vec<&Item> = first
            .items
            .iter()
            .filter_map(|id| items.get(id).copied())
            .collect();
        members.sort_by_key(|item| (item.first_seen_ms, item.id));
        let credits: Vec<Credit<'_>> = members
            .iter()
            .filter_map(|item| credit_of(&item.facts))
            .collect();
        // Who the album is credited to is voted on first, as the catalog
        // forms it; its sort name is then that of the first-seen file
        // credited so.
        let won = crate::catalog::pick(credits.iter().map(Credit::who))?;
        credits.into_iter().find(|credit| credit.who() == won)
    });
    let source = first.is_some_and(|first| std::ptr::eq(first, disc));
    let year = |date: Option<&str>| date.and_then(parse_date).map(|(_, year)| year);
    for id in subject {
        let Some(item) = items.get(id) else {
            continue;
        };
        let facts = &item.facts;
        // Another album ID, or one that would put this disc's tile with
        // another's without joining them, moves files.
        if facts
            .release_group_mbid
            .as_deref()
            .is_some_and(|had| had != group)
            || (cluster.len() > 1 && !joins)
        {
            change = Change::Moves;
        }
        say(*id, "mb_release_group", 0, Some(group), Origin::Catalog);
        if let Some(kind) = &candidate.primary_type {
            if facts.primary_type.as_ref() != Some(kind) {
                change = change.max(Change::Gains);
            }
            say(*id, "primary_type", 0, Some(kind), Origin::Catalog);
        }
        if let Some(date) = &candidate.first_date {
            if year(facts.original_date.as_deref()) != year(Some(date)) {
                change = change.max(Change::Gains);
            }
            say(*id, "original_date", 0, Some(date), Origin::Catalog);
        }
        if joins && let Some(number) = disc.position(group) {
            if facts.disc != Some(i64::from(number)) {
                change = Change::Moves;
            }
            say(
                *id,
                "disc_number",
                0,
                Some(&number.to_string()),
                Origin::Catalog,
            );
            if let Some(kept) = kept
                && !source
                && credit_of(facts) != Some(kept)
            {
                change = Change::Moves;
                say(*id, "album", 0, Some(kept.album), Origin::Library);
                // The credit's fields are taken together, each given or
                // cleared, so no name or ID of the disc's own stays.
                for (field, given, had) in [
                    ("album_artist", kept.artist, &facts.album_artist[..]),
                    ("album_artists", kept.artists, &facts.album_artists),
                    (
                        "album_artist_sort",
                        kept.sort.as_slice(),
                        facts.album_artist_sort.as_slice(),
                    ),
                    ("mb_album_artist", kept.mbids, &facts.album_artist_mbids),
                ] {
                    for (ordinal, value) in (0..).zip(given) {
                        say(*id, field, ordinal, Some(value), Origin::Library);
                    }
                    if given.is_empty() && !had.is_empty() {
                        say(*id, field, 0, None, Origin::Library);
                    }
                }
                continue;
            }
        }
        if facts.album.is_none()
            && let Some(title) = &candidate.title
        {
            change = Change::Moves;
            say(*id, "album", 0, Some(title), Origin::Catalog);
        }
    }
    values.sort();
    let joined = if joins { cluster.to_vec() } else { Vec::new() };
    let onto = match first {
        Some(first) if joins && !source => {
            let mut items = first.items.clone();
            items.sort_unstable();
            items
        }
        _ => Vec::new(),
    };
    (values, change, joined, onto)
}

#[cfg(test)]
#[path = "propose_tests.rs"]
mod tests;
