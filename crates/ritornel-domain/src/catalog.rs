//! From bound items to a catalog: releases, track appearances, release
//! groups, artists and credits, and what each of them shows. See "Catalog
//! projection and displayed metadata" in docs/internals/identity.md.
//!
//! Everything here is recomputed from the claims on every run and mapped
//! back onto the rows that exist via member-anchored identity, so that a
//! run over an unchanged library asks for no change.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::Hash;

/// The version of how claims become releases, discs and credits, beside
/// the policy's. A library last resolved by another is resolved again.
pub const CATALOG_VERSION: i64 = 12;

use crate::extract::{Facts, parse_date};
use crate::identify::names;
use crate::key::{
    ArtistIdKey, CreditKey, DecisionKey, EntityKey, Key, KeyTag, RecordingKey, ReleaseGroupKey,
    ReleaseKey, SourceItemKey, TrackKey,
};
use crate::library::{
    AppearanceOut, ArtistKeyKind, ArtistOut, CreditOut, CreditedArtist, GroupOut, Item, ItemOut,
    Kind, Library, MetadataEdit, RecordingOut, Ref, ReleaseOut, Resolution, Successor,
    follow_merge,
};
use crate::normalize::{NORMALIZER_VERSION, core, normalize, normalize_by};
use crate::reconcile::{self, ArtistRef, ArtistRows, CopiedTrack, NameIds};
use crate::resolve::{Policy, RecKey, fold};

/// The name of the album artist of an album whose tracks have different
/// artists and no album artist tag.
const VARIOUS: &str = "Various Artists";

/// The name an album none of whose files names an artist is shown under, as
/// other players show it. It is only shown: the album is formed and grouped
/// as one of Various Artists, as it was before it had a name of its own. A
/// file tagged with this name is the same artist.
const UNKNOWN: &str = "Unknown Artist";

/// Whether a file names no artist at all, neither its track's nor its
/// album's, by name or by ID.
fn names_no_artist(facts: &Facts) -> bool {
    facts.artist.is_empty()
        && facts.artists.is_empty()
        && facts.artist_mbids.is_empty()
        && facts.album_artist.is_empty()
        && facts.album_artists.is_empty()
        && facts.album_artist_mbids.is_empty()
}

/// The most common of some values, and among equals the one seen first.
/// The values come in first-seen order of their items.
pub(crate) fn pick<T: Clone + Eq + Hash>(values: impl IntoIterator<Item = T>) -> Option<T> {
    let mut counts: Vec<(T, usize)> = Vec::new();
    let mut index: HashMap<T, usize> = HashMap::new();
    for value in values {
        match index.get(&value).and_then(|at| counts.get_mut(*at)) {
            Some(entry) => entry.1 += 1,
            None => {
                index.insert(value.clone(), counts.len());
                counts.push((value, 1));
            }
        }
    }
    let most = counts.iter().map(|(_, count)| *count).max()?;
    counts
        .into_iter()
        .find(|(_, count)| *count == most)
        .map(|(value, _)| value)
}

/// Who an artist is: a MusicBrainz ID, or else a normalised name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum ArtistKey {
    Mbid(String),
    Name(String),
}

/// The IDs that the tags and the matches give an artist.
fn ids_of<'a>(
    key: &'a ArtistKey,
    tagged: &'a HashMap<String, HashSet<String>>,
    matched: &NameIds<'a>,
) -> BTreeSet<&'a str> {
    match key {
        ArtistKey::Mbid(id) => BTreeSet::from([id.as_str()]),
        ArtistKey::Name(name) => {
            let tagged = tagged.get(name).into_iter().flatten();
            let ids = tagged.map(String::as_str).chain(matched.all(name));
            ids.collect()
        }
    }
}

/// A credit as the tags give it, before its artists are rows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CreditSpec {
    text: String,
    names: Vec<(ArtistKey, String, String)>,
    sort: Option<String>,
}

/// The join phrases between `names` in `text`, a credit as written: the
/// first name begins it, the last ends it, and the others follow in order
/// between, each where it splits no word, so a name found inside an
/// earlier join phrase or word is not taken for it. `None` when the names
/// do not make up the text, or one is empty.
fn joins_in(text: &str, names: &[String]) -> Option<Vec<String>> {
    let (first, last) = (names.first()?, names.last()?);
    if names.iter().any(String::is_empty) {
        return None;
    }
    let rest = text.strip_prefix(first.as_str())?;
    if names.len() == 1 {
        return rest.is_empty().then(Vec::new);
    }
    let mut rest = rest.strip_suffix(last.as_str())?;
    // A letter or digit of a script that parts its words with spaces; CJK,
    // from U+2E80, does not, so a join phrase there may touch a name.
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() && c < '\u{2e80}');
    let mut before = first.as_str();
    let mut joins = Vec::new();
    for name in names.iter().skip(1).take(names.len() - 2) {
        let at = rest.match_indices(name.as_str()).find_map(|(at, _)| {
            let prev = rest.get(..at)?.chars().next_back();
            let next = rest.get(at + name.len()..)?.chars().next();
            let prev = prev.or_else(|| before.chars().next_back());
            let next = next.or_else(|| last.chars().next());
            let splits = (word(prev) && word(name.chars().next()))
                || (word(name.chars().next_back()) && word(next));
            (!splits).then_some(at)
        })?;
        joins.push(rest.get(..at)?.to_owned());
        rest = rest.get(at + name.len()..)?;
        before = name;
    }
    joins.push(rest.to_owned());
    Some(joins)
}

/// The names in a list tag (`ARTISTS`, `ALBUMARTISTS`) that ID3v2.3 wrote
/// as one value joined by `/`, as Picard writes it there. It is split only
/// when there are as many pieces as IDs, more than one, and the pieces make
/// up the credit as written (`text`) with join phrases between them, so a
/// name with a slash of its own stays whole.
fn split_list(list: &[String], mbids: &[String], text: &str) -> Option<Vec<String>> {
    let [one] = list else { return None };
    let pieces: Vec<String> = one
        .split('/')
        .map(|piece| piece.trim().to_owned())
        .collect();
    let fits = mbids.len() > 1 && pieces.len() == mbids.len();
    (fits && joins_in(text, &pieces).is_some()).then_some(pieces)
}

/// The credit a tag's values (the credit as written), its list tag's names
/// (`ARTISTS`, `ALBUMARTISTS`) and its MusicBrainz IDs make. Artist strings
/// are not parsed. With IDs, each ID is one artist, named by the list or
/// the values when either has one name per ID. Without, each name of a
/// list of several is one artist, or else each value is. With no values,
/// the list is the credit. Join phrases are read from the credit as
/// written, and are `", "` where they cannot be.
fn credit(
    values: &[String],
    list: &[String],
    mbids: &[String],
    sort: Option<&String>,
) -> Option<CreditSpec> {
    let values = if values.is_empty() { list } else { values };
    let text = match values {
        [] => return None,
        [one] => one.clone(),
        several => several.join(", "),
    };
    let split = split_list(list, mbids, &text);
    let list = split.as_deref().unwrap_or(list);
    let (named, ids): (&[String], &[String]) = if !mbids.is_empty() && list.len() == mbids.len() {
        (list, mbids)
    } else if !mbids.is_empty() && values.len() == mbids.len() {
        (values, mbids)
    } else if mbids.is_empty() && list.len() > 1 {
        (list, &[])
    } else {
        (values, &[])
    };
    let joins = if values.len() == 1 {
        joins_in(&text, named)
    } else {
        None
    };
    let names: Vec<(ArtistKey, String, String)> = named
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let key = match ids.get(index) {
                Some(mbid) => ArtistKey::Mbid(mbid.clone()),
                None => ArtistKey::Name(normalize(name)),
            };
            let join = match joins.as_ref().and_then(|joins| joins.get(index)) {
                Some(join) => join.clone(),
                None if index + 1 < named.len() => ", ".to_owned(),
                None => String::new(),
            };
            (key, name.clone(), join)
        })
        .collect();
    let text = if values.len() == 1 {
        text
    } else {
        names
            .iter()
            .map(|(_, name, join)| format!("{name}{join}"))
            .collect()
    };
    Some(CreditSpec {
        text,
        sort: sort.filter(|_| names.len() == 1).cloned(),
        names,
    })
}

/// Indexed origin and emptied member memory for one entity kind.
pub(crate) struct MemoryIndex<K: Copy + Eq + Hash + Ord> {
    origin_set: HashSet<(K, SourceItemKey)>,
    origin_by_item: HashMap<SourceItemKey, Vec<K>>,
    emptied_by_item: HashMap<SourceItemKey, Vec<(K, i64)>>,
    emptied_rev: HashMap<K, i64>,
}

impl<T: KeyTag> MemoryIndex<Key<T>> {
    pub(crate) fn new(library: &Library, kind: Kind) -> Self {
        let mut origin_set = HashSet::new();
        let mut origin_by_item: HashMap<SourceItemKey, Vec<Key<T>>> = HashMap::new();
        for ((k, entity), items) in &library.origin_memory {
            if *k == kind {
                let key = Key::from_raw(entity.raw());
                for &item in items {
                    if origin_set.insert((key, item)) {
                        origin_by_item.entry(item).or_default().push(key);
                    }
                }
            }
        }
        let mut emptied_by_item: HashMap<SourceItemKey, Vec<(Key<T>, i64)>> = HashMap::new();
        let mut emptied_rev: HashMap<Key<T>, i64> = HashMap::new();
        for ((k, entity), (rev, items)) in &library.emptied_memory {
            if *k == kind {
                let key = Key::from_raw(entity.raw());
                emptied_rev.insert(key, *rev);
                let mut seen = HashSet::new();
                for &item in items {
                    if seen.insert(item) {
                        emptied_by_item.entry(item).or_default().push((key, *rev));
                    }
                }
            }
        }
        Self {
            origin_set,
            origin_by_item,
            emptied_by_item,
            emptied_rev,
        }
    }

    /// Best eligible remembered entity for a single `item`, preferring entities
    /// carrying owner input, then emptied memory (newest revision first), then
    /// origin memory, breaking ties by lowest key.
    pub(crate) fn best_remembered(
        &self,
        item: SourceItemKey,
        owners: &HashSet<Key<T>>,
        allow: impl Fn(Key<T>) -> bool,
    ) -> Option<Key<T>> {
        let mut candidates: BTreeMap<Key<T>, (bool, i64, bool)> = BTreeMap::new();
        for &(row, rev) in self.emptied_by_item.get(&item).into_iter().flatten() {
            if allow(row) {
                let entry = candidates.entry(row).or_insert((true, rev, false));
                entry.0 = true;
                entry.1 = entry.1.max(rev);
            }
        }
        for &row in self.origin_by_item.get(&item).into_iter().flatten() {
            if allow(row) {
                candidates.entry(row).or_insert((false, 0, true)).2 = true;
            }
        }
        candidates
            .into_iter()
            .max_by(|a, b| {
                let rank = |(r, (e, rev, o)): &(Key<T>, (bool, i64, bool))| {
                    (owners.contains(r), *e, *rev, *o)
                };
                rank(a).cmp(&rank(b)).then(b.0.cmp(&a.0))
            })
            .map(|(row, _)| row)
    }

    /// Whether `item` is a native member of live `entity` rather than a guest
    /// remembered in some other currently-empty entity's `emptied_memory`.
    fn is_native(
        &self,
        entity: Key<T>,
        item: SourceItemKey,
        live: &HashSet<Key<T>>,
        merges: &HashMap<Key<T>, Key<T>>,
    ) -> bool {
        self.origin_set.contains(&(entity, item))
            || !self.emptied_by_item.get(&item).is_some_and(|others| {
                others.iter().any(|(other, _)| {
                    *other != entity
                        && !live.contains(other)
                        && follow_merge(merges, *other) == *other
                })
            })
    }

    /// The highest-revision empty owner entity remembering `item`, when `item`
    /// is not in `current`'s origin memory.
    fn emptied_owner_for(
        &self,
        current: Key<T>,
        item: SourceItemKey,
        live: &HashSet<Key<T>>,
        merges: &HashMap<Key<T>, Key<T>>,
        owners: &HashSet<Key<T>>,
    ) -> Option<Key<T>> {
        if self.origin_set.contains(&(current, item)) {
            return None;
        }
        self.emptied_by_item
            .get(&item)?
            .iter()
            .copied()
            .filter(|(other, _)| {
                *other != current
                    && !live.contains(other)
                    && follow_merge(merges, *other) == *other
                    && owners.contains(other)
            })
            .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
            .map(|(other, _)| other)
    }
}

/// Entities of `kind` carrying a standing owner merge target or metadata edit.
pub(crate) fn owner_entities<T: KeyTag>(
    edits: &[MetadataEdit],
    kind: Kind,
    merges: &HashMap<Key<T>, Key<T>>,
) -> HashSet<Key<T>> {
    let mut owners: HashSet<Key<T>> = merges
        .keys()
        .map(|&row| follow_merge(merges, row))
        .collect();
    for edit in edits {
        if edit.kind == kind {
            owners.insert(follow_merge(merges, Key::from_raw(edit.entity.raw())));
        }
    }
    owners
}

/// One cluster's live votes and source-item membership for [`keep_rows`].
struct ClusterVotes<K> {
    key: String,
    /// `(entity, native)` for each voting unit currently on a live entity.
    live_votes: Vec<(K, bool)>,
    /// All non-retired source items in this cluster.
    members: Vec<SourceItemKey>,
}

/// Ballot rank for [`keep_rows`]; field declaration order is the derived `Ord`
/// tie-breaking order.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct KeepRank {
    live: bool,
    owner: bool,
    has_native: bool,
    primary_votes: usize,
    secondary_votes: usize,
    preferred: bool,
    origin_votes: usize,
    emptied_rev: i64,
}

/// Gives each cluster the row that best preserves its identity: first live
/// rows its members sit on now (protecting owner-input rows and native
/// members ahead of guests from emptied rows, and of equals the one with the
/// files that the row was made for), then currently-empty rows
/// remembered by its members' origin or emptied memory. Each row goes to at
/// most one cluster.
fn keep_rows<K: Copy + Eq + Hash + Ord>(
    clusters: &[ClusterVotes<K>],
    live: &HashSet<K>,
    merges: &HashMap<K, K>,
    memory: &MemoryIndex<K>,
    owner_rows: &HashSet<K>,
    preferred: &HashSet<(K, usize)>,
    allow_empty: impl Fn(K, usize) -> bool,
) -> Vec<Option<K>> {
    let mut ballots: Vec<(KeepRank, K, usize)> = Vec::new();
    for (index, cluster) in clusters.iter().enumerate() {
        let mut live_counts: BTreeMap<K, (usize, usize)> = BTreeMap::new();
        for &(row, native) in &cluster.live_votes {
            let entry = live_counts.entry(row).or_default();
            entry.0 += 1;
            entry.1 += usize::from(native);
        }
        for (row, (total, native)) in live_counts {
            let has_native = native > 0;
            let founders = cluster.members.iter().map(|item| (row, *item));
            let rank = KeepRank {
                live: true,
                owner: owner_rows.contains(&row),
                has_native,
                primary_votes: if has_native { native } else { total },
                secondary_votes: total,
                preferred: preferred.contains(&(row, index)),
                origin_votes: founders.filter(|of| memory.origin_set.contains(of)).count(),
                emptied_rev: 0,
            };
            ballots.push((rank, row, index));
        }
        let mut mem_counts: BTreeMap<K, (usize, usize)> = BTreeMap::new();
        let mut unique_members = cluster.members.clone();
        unique_members.sort_unstable();
        unique_members.dedup();
        let eligible = |row: K| {
            !live.contains(&row) && follow_merge(merges, row) == row && allow_empty(row, index)
        };
        for item in unique_members {
            if let Some(entries) = memory.emptied_by_item.get(&item) {
                for &(row, _) in entries {
                    if eligible(row) {
                        mem_counts.entry(row).or_default().0 += 1;
                    }
                }
            }
            if let Some(entries) = memory.origin_by_item.get(&item) {
                for &row in entries {
                    if eligible(row) {
                        mem_counts.entry(row).or_default().1 += 1;
                    }
                }
            }
        }
        for (row, (emptied_votes, origin_votes)) in mem_counts {
            let rank = KeepRank {
                live: false,
                owner: owner_rows.contains(&row),
                has_native: true,
                primary_votes: emptied_votes.max(origin_votes),
                secondary_votes: emptied_votes,
                preferred: preferred.contains(&(row, index)),
                origin_votes,
                emptied_rev: memory.emptied_rev.get(&row).copied().unwrap_or(0),
            };
            ballots.push((rank, row, index));
        }
    }
    ballots.sort_by(|a, b| {
        let key = |index: usize| clusters.get(index).map(|c| c.key.as_str());
        b.0.cmp(&a.0)
            .then_with(|| key(a.2).cmp(&key(b.2)))
            .then(a.1.cmp(&b.1))
    });
    let mut kept: Vec<Option<K>> = vec![None; clusters.len()];
    let mut taken: HashSet<K> = HashSet::new();
    for (_, row, index) in ballots {
        if let Some(slot) = kept.get_mut(index)
            && slot.is_none()
            && taken.insert(row)
        {
            *slot = Some(row);
        }
    }
    kept
}

/// Derives flat 1-hop `entity_successor` mappings for one entity kind from
/// standing owner merges and currently-empty entities' remembered members.
fn derive_successors<T>(
    kind: Kind,
    existing_keys: impl IntoIterator<Item = Key<T>>,
    merges: &HashMap<Key<T>, Key<T>>,
    before_members: &HashMap<Key<T>, Vec<SourceItemKey>>,
    after_of_item: &HashMap<SourceItemKey, Ref<Key<T>>>,
    library: &Library,
) -> HashMap<Key<T>, Ref<Key<T>>>
where
    T: KeyTag,
    Key<T>: Into<EntityKey>,
{
    let live_after: HashSet<Key<T>> = after_of_item.values().filter_map(|r| r.row()).collect();
    let mut all_entities: BTreeSet<Key<T>> = existing_keys
        .into_iter()
        .chain(merges.keys().copied())
        .chain(before_members.keys().copied())
        .chain(
            library
                .origin_memory
                .keys()
                .chain(library.emptied_memory.keys())
                .filter(|(k, _)| *k == kind)
                .map(|(_, e)| Key::from_raw(e.raw())),
        )
        .collect();
    all_entities.retain(|e| follow_merge(merges, *e) == *e && !live_after.contains(e));

    let mut empty_succ: HashMap<Key<T>, Ref<Key<T>>> = HashMap::new();
    for entity in all_entities {
        let ek = (kind, entity.into());
        let remembered = [
            before_members.get(&entity).map(Vec::as_slice),
            library.emptied_memory.get(&ek).map(|(_, v)| v.as_slice()),
            library.origin_memory.get(&ek).map(Vec::as_slice),
        ]
        .into_iter()
        .flatten()
        .find(|items| !items.is_empty());
        let Some(items) = remembered else {
            continue;
        };
        let mut counts: BTreeMap<Ref<Key<T>>, usize> = BTreeMap::new();
        for item in items {
            if let Some(&raw_target) = after_of_item.get(item) {
                let target = match raw_target {
                    Ref::Row(row) => Ref::Row(follow_merge(merges, row)),
                    Ref::New(idx) => Ref::New(idx),
                };
                if target != Ref::Row(entity) {
                    *counts.entry(target).or_default() += 1;
                }
            }
        }
        if let Some((target, _)) = counts
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
        {
            empty_succ.insert(entity, target);
        }
    }

    let merged: Vec<(Key<T>, Ref<Key<T>>)> = merges
        .keys()
        .filter_map(|&src| {
            let root = follow_merge(merges, src);
            if root == src {
                return None;
            }
            let target = empty_succ.get(&root).copied().unwrap_or(Ref::Row(root));
            (target != Ref::Row(src)).then_some((src, target))
        })
        .collect();
    empty_succ.extend(merged);
    empty_succ
}

/// Resolves active owner metadata edits for `kind` through `successors`, with
/// higher `decision_id` winning when a live entity inherits edits from a
/// superseded entity.
fn resolve_edits<'a, T: KeyTag>(
    kind: Kind,
    edits: &'a [MetadataEdit],
    successors: &HashMap<Key<T>, Ref<Key<T>>>,
) -> HashMap<(Ref<Key<T>>, &'a str), String> {
    type Slot<'a, T> = (Ref<Key<T>>, &'a str);
    let mut best: HashMap<Slot<'a, T>, (DecisionKey, &'a str)> = HashMap::new();
    for edit in edits.iter().filter(|e| e.kind == kind) {
        let entity = Key::from_raw(edit.entity.raw());
        let target = successors.get(&entity).copied().unwrap_or(Ref::Row(entity));
        best.entry((target, edit.field.as_str()))
            .and_modify(|(id, value)| {
                if edit.decision_id >= *id {
                    *id = edit.decision_id;
                    *value = edit.value.as_str();
                }
            })
            .or_insert((edit.decision_id, edit.value.as_str()));
    }
    best.into_iter()
        .map(|(k, (_, value))| (k, value.to_owned()))
        .collect()
}

fn push_successors<K: Into<EntityKey>>(
    out: &mut Vec<Successor>,
    kind: Kind,
    map: HashMap<K, Ref<K>>,
) {
    out.extend(map.into_iter().map(|(entity, successor)| Successor {
        kind,
        entity: Ref::Row(entity.into()),
        successor: successor.map(Into::into),
    }));
}

/// One item the resolver may place: bound, and not held where it is.
struct Active<'a> {
    seq: usize,
    item: &'a Item,
    /// The index of its recording in the resolution.
    rec: usize,
    /// The recording its assignment names.
    assign: Ref<RecordingKey>,
    track_credit: Option<CreditSpec>,
    /// The album artist credit its claims give, which forms and groups
    /// releases.
    release_credit: Option<CreditSpec>,
    /// The album artist credit its release shows: `release_credit`, or
    /// Unknown Artist when no file of the release names an artist (and no
    /// other version of the record does, which is settled with the groups).
    shown_credit: Option<CreditSpec>,
    /// The index of its release in `releases`.
    release: Option<usize>,
    appearance: Option<usize>,
    /// The owner's assignment holds it where it is. Its claims are still
    /// projected onto what it is bound to.
    pinned: bool,
}

/// A release being formed.
struct Forming {
    key: String,
    members: Vec<usize>,
    r: Ref<ReleaseKey>,
}

fn common_parts(a: &str, b: &str) -> usize {
    a.split('/')
        .zip(b.split('/'))
        .take_while(|(a, b)| a == b)
        .count()
}

/// Splits the files that share an album artist and an album title into
/// releases. They are one release unless two of them in different folders
/// claim the same disc and track: then the folders that collide part, and a
/// folder that collides with nothing stays with the nearest one it fits.
fn split_by_folder(members: &[(usize, &Item)]) -> Vec<Vec<usize>> {
    type Position = (i64, i64);
    type Cluster<'a> = (Vec<&'a str>, HashSet<Position>, Vec<usize>);
    let mut folders: BTreeMap<&str, Vec<(usize, Position)>> = BTreeMap::new();
    for (index, item) in members {
        let slot = (item.facts.disc.unwrap_or(1), item.facts.track.unwrap_or(-1));
        folders
            .entry(item.folder.as_str())
            .or_default()
            .push((*index, slot));
    }
    let mut clusters: Vec<Cluster<'_>> = Vec::new();
    for (folder, files) in folders {
        let slots: HashSet<(i64, i64)> = files
            .iter()
            .map(|(_, slot)| *slot)
            .filter(|(_, track)| *track >= 0)
            .collect();
        let fits = clusters
            .iter()
            .enumerate()
            .filter(|(_, (_, taken, _))| taken.is_disjoint(&slots))
            .max_by_key(|(at, (names, _, _))| {
                let near = names
                    .iter()
                    .map(|name| common_parts(name, folder))
                    .max()
                    .unwrap_or(0);
                (near, std::cmp::Reverse(*at))
            })
            .map(|(at, _)| at);
        let indexes = files.iter().map(|(index, _)| *index);
        match fits.and_then(|at| clusters.get_mut(at)) {
            Some((names, taken, cluster)) => {
                names.push(folder);
                taken.extend(slots);
                cluster.extend(indexes);
            }
            None => clusters.push((vec![folder], slots, indexes.collect())),
        }
    }
    clusters
        .into_iter()
        .map(|(_, _, members)| members)
        .collect()
}

/// A part of a release split for files kept apart: its members, and the
/// sides of the pairs they are on.
type Part = (Vec<usize>, BTreeSet<(usize, bool)>);

/// The sides of the pairs a person kept apart that each file is on, by
/// the file: the pair's index, and which side.
pub(crate) fn apart_sides(library: &Library) -> HashMap<SourceItemKey, Vec<(usize, bool)>> {
    let mut sides: HashMap<SourceItemKey, Vec<(usize, bool)>> = HashMap::new();
    for (pair, (one, other)) in library.noes.apart.iter().enumerate() {
        for (side, items) in [(false, one), (true, other)] {
            for item in items {
                sides.entry(*item).or_default().push((pair, side));
            }
        }
    }
    sides
}

/// Whether two files are on opposite sides of a pair a person kept apart.
pub(crate) fn kept_apart(
    sides: &HashMap<SourceItemKey, Vec<(usize, bool)>>,
    one: SourceItemKey,
    other: SourceItemKey,
) -> bool {
    let (Some(one), Some(other)) = (sides.get(&one), sides.get(&other)) else {
        return false;
    };
    one.iter()
        .any(|(pair, side)| other.contains(&(*pair, !side)))
}

/// A release's members split so that no part holds both sides of a pair
/// kept apart, each member going with the first part it is not kept apart
/// from, by the sides `sides_of` gives it.
fn apart_parts<'a>(
    members: Vec<usize>,
    sides_of: impl Fn(usize) -> Option<&'a Vec<(usize, bool)>>,
) -> Vec<Vec<usize>> {
    let mut parts: Vec<Part> = Vec::new();
    for member in members {
        let mine: &[(usize, bool)] = sides_of(member).map_or(&[], Vec::as_slice);
        let fits = |(_, taken): &&mut Part| {
            mine.iter()
                .all(|(pair, side)| !taken.contains(&(*pair, !side)))
        };
        match parts.iter_mut().find(fits) {
            Some((members, taken)) => {
                members.push(member);
                taken.extend(mine);
            }
            None => parts.push((vec![member], mine.iter().copied().collect())),
        }
    }
    parts.into_iter().map(|(members, _)| members).collect()
}

/// The key of a part of a release split for files kept apart: the first
/// keeps the release's.
fn apart_key(key: &str, part: usize) -> String {
    if part == 0 {
        key.to_owned()
    } else {
        format!("{key}\u{1f}a{part}")
    }
}

/// Each row any of `sets` holds, to the least row joined with it through
/// them, by one set or a chain of them.
fn joined<'a, K: Copy + Eq + Hash + Ord + 'a>(
    sets: impl Iterator<Item = &'a Vec<K>>,
) -> HashMap<K, K> {
    fn root<K: Copy + Eq + Hash>(parent: &HashMap<K, K>, mut row: K) -> K {
        while let Some(&up) = parent.get(&row) {
            if up == row {
                break;
            }
            row = up;
        }
        row
    }
    let mut parent: HashMap<K, K> = HashMap::new();
    for set in sets {
        for row in set {
            parent.entry(*row).or_insert(*row);
        }
        for pair in set.windows(2) {
            if let [a, b] = pair {
                let (a, b) = (root(&parent, *a), root(&parent, *b));
                parent.insert(a.max(b), a.min(b));
            }
        }
    }
    parent
        .keys()
        .map(|row| (*row, root(&parent, *row)))
        .collect()
}

fn find(parents: &mut [usize], mut node: usize) -> usize {
    while let Some(parent) = parents.get(node).copied()
        && parent != node
    {
        node = parent;
    }
    node
}

fn union(parents: &mut [usize], a: usize, b: usize) {
    let (a, b) = (find(parents, a), find(parents, b));
    if let Some(slot) = parents.get_mut(a.max(b)) {
        *slot = a.min(b);
    }
}

/// The credit of a file's track artist, as its tags give it.
fn track_credit(facts: &Facts) -> Option<CreditSpec> {
    credit(
        &facts.artist,
        &facts.artists,
        &facts.artist_mbids,
        facts.artist_sort.as_ref(),
    )
}

/// The credit of a file's album artist, as its own tags give it.
fn album_credit(facts: &Facts) -> Option<CreditSpec> {
    credit(
        &facts.album_artist,
        &facts.album_artists,
        &facts.album_artist_mbids,
        facts.album_artist_sort.as_ref(),
    )
}

/// The album artist credit of each item that has an album: its album
/// artist tags, or else those of the rest of the album in its folder
/// ([`adopt_credits`]), or else the track credit its folder's files of that
/// album share ([`shared_credit`]), or else various.
fn release_credits(items: &[&Item]) -> Vec<Option<CreditSpec>> {
    let mut own: Vec<Option<CreditSpec>> =
        items.iter().map(|item| album_credit(&item.facts)).collect();
    adopt_credits(items, &mut own);
    type Shared = Option<(String, Vec<CreditSpec>)>;
    let mut shared: HashMap<(&str, String), Shared> = HashMap::new();
    for (item, own) in items.iter().zip(&own) {
        let (Some(album), None) = (&item.facts.album, own) else {
            continue;
        };
        let spec = track_credit(&item.facts);
        let written = spec
            .as_ref()
            .map(|spec| normalize(&spec.text))
            .unwrap_or_default();
        let entry = shared
            .entry((item.folder.as_str(), normalize(album)))
            .or_insert_with(|| Some((written.clone(), Vec::new())));
        match entry {
            Some((agreed, specs)) if *agreed == written => specs.extend(spec),
            _ => *entry = None,
        }
    }
    let shared: HashMap<(&str, String), Option<CreditSpec>> = shared
        .into_iter()
        .map(|(key, agreed)| (key, agreed.and_then(|(_, specs)| shared_credit(specs))))
        .collect();
    items
        .iter()
        .zip(own)
        .map(|(item, own)| {
            let album = item.facts.album.as_ref()?;
            own.or_else(|| {
                shared
                    .get(&(item.folder.as_str(), normalize(album)))
                    .cloned()
                    .flatten()
                    .or_else(|| credit(&[VARIOUS.to_owned()], &[], &[], None))
            })
        })
        .collect()
}

/// Gives a file that lacks an album artist that of its album's other files in
/// the folder, where these are more and all name the same one. A file before
/// track 1 whose album artist is [`UNKNOWN`] lacks one. Any other takes it only
/// if the files are plainly one album: their numbers make up whole discs, or the
/// album is of various artists and the file says it is on a compilation. A file
/// with the ID of another album artist takes none, and what an answer or a
/// correction gave a file stays.
fn adopt_credits(items: &[&Item], own: &mut [Option<CreditSpec>]) {
    let mut albums: BTreeMap<(&str, String), Vec<(usize, &Item)>> = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        if let Some(album) = &item.facts.album {
            let key = (item.folder.as_str(), normalize(album));
            albums.entry(key).or_default().push((index, item));
        }
    }
    let unknown = normalize(UNKNOWN);
    for members in albums.into_values() {
        let numbers = numbers_on_discs(&members);
        let mut lacking = Vec::new();
        let mut given = Vec::new();
        for ((index, item), (_, number)) in members.iter().zip(&numbers) {
            let is_held = item.held.contains(&"album_artist");
            match own.get(*index).and_then(Option::as_ref) {
                None if !is_held => lacking.push((*index, false, &item.facts)),
                Some(credit)
                    if !is_held && *number == Some(0) && normalize(&credit.text) == unknown =>
                {
                    lacking.push((*index, true, &item.facts));
                }
                Some(credit) => given.push(credit),
                None => {}
            }
        }
        if lacking.is_empty() || lacking.len() >= given.len() {
            continue;
        }
        let mut names = given.iter().map(|credit| normalize(&credit.text));
        let first = names.next();
        if names.any(|name| Some(name) != first) {
            continue;
        }
        let Some(credit) = shared_credit(given.into_iter().cloned().collect()) else {
            continue;
        };
        let ids = artist_ids(&credit);
        let is_various = names::is_various(&names::plain(&credit.text));
        let is_whole = are_whole_discs(&numbers);
        for (index, is_unknown, facts) in lacking {
            let is_another =
                !facts.album_artist_mbids.is_empty() && facts.album_artist_mbids != ids;
            if !is_another
                && (is_unknown || is_whole || is_various && facts.compilation)
                && let Some(own) = own.get_mut(index)
            {
                *own = Some(credit.clone());
            }
        }
    }
}

/// The disc and the track number of each of an album's files. One that names no
/// disc is on the first. A file before the first track is numbered 0. Some
/// rippers do that in its name alone and tag it as track 1, so it is one only
/// beside the disc's real track 1, and not where a correction gave the number.
fn numbers_on_discs(files: &[(usize, &Item)]) -> Vec<(i64, Option<i64>)> {
    let disc = |facts: &Facts| facts.disc.unwrap_or(1);
    let is_named_0 = |item: &Item| {
        (item.facts.track, item.facts.track_inferred) == (Some(1), Some(0))
            && !item.held.contains(&"track_number")
    };
    let firsts = files.iter().map(|(_, item)| item);
    let firsts = firsts.filter(|item| item.facts.track == Some(1) && !is_named_0(item));
    let with_first: BTreeSet<i64> = firsts.map(|item| disc(&item.facts)).collect();
    let numbered = files.iter().map(|(_, item)| {
        let disc = disc(&item.facts);
        let is_before = is_named_0(item) && with_first.contains(&disc);
        (disc, if is_before { Some(0) } else { item.facts.track })
    });
    numbered.collect()
}

/// Whether files are numbered as all of the tracks of one or more discs, each
/// once and from 1 with none missing. One before the first may be there too.
fn are_whole_discs(numbers: &[(i64, Option<i64>)]) -> bool {
    let mut discs: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    let each_once = numbers.iter().all(|(disc, number)| {
        let disc = discs.entry(*disc).or_default();
        number.is_some_and(|number| disc.insert(number))
    });
    each_once
        && discs.values().all(|tracks| {
            let numbered = tracks.iter().copied().filter(|number| *number != 0);
            (1..).zip(numbered).all(|(place, number)| place == number)
        })
}

/// The MusicBrainz IDs of the artists a credit names.
fn artist_ids(spec: &CreditSpec) -> Vec<&str> {
    let ids = spec.names.iter().filter_map(|(key, ..)| match key {
        ArtistKey::Mbid(id) => Some(id.as_str()),
        ArtistKey::Name(_) => None,
    });
    ids.collect()
}

/// The credit an album's files share, given each file's track credit, all
/// written alike, in first-seen order. Files whose credits name artists by
/// ID must name the same IDs, or they share none: a file with no IDs only
/// lacks them. Of the credits with IDs, or else of all, the most usual is
/// shared, and among equals the first-seen.
fn shared_credit(specs: Vec<CreditSpec>) -> Option<CreditSpec> {
    let (backed, bare): (Vec<CreditSpec>, Vec<CreditSpec>) = specs.into_iter().partition(|spec| {
        spec.names
            .iter()
            .any(|(key, ..)| matches!(key, ArtistKey::Mbid(_)))
    });
    let mut known = backed.iter().map(artist_ids);
    if let Some(first) = known.next()
        && known.any(|other| other != first)
    {
        return None;
    }
    pick(if backed.is_empty() { bare } else { backed })
}

/// Forms releases from items and their album artist credits: a release
/// MBID picks the release, and otherwise album artist and album title do,
/// split by folder where two folders claim the same disc and track. A
/// release MBID an answer gave is split so too, so two copies of one
/// edition said yes to stay two. Gives each release's key and the indexes of
/// its members. An item with no album is on none. The files of a disc set
/// (`sets`) are one release whatever they say.
fn form_releases(
    items: &[(usize, &Item, Option<&CreditSpec>)],
    sets: &HashMap<SourceItemKey, usize>,
) -> Vec<(String, Vec<usize>)> {
    let mut keyed: BTreeMap<String, Vec<(usize, &Item)>> = BTreeMap::new();
    let mut in_sets: BTreeMap<usize, (SourceItemKey, Vec<usize>)> = BTreeMap::new();
    for (index, item, spec) in items {
        let facts: &Facts = &item.facts;
        if let Some(set) = sets.get(&item.id) {
            let set = in_sets.entry(*set).or_insert_with(|| (item.id, Vec::new()));
            set.1.push(*index);
            continue;
        }
        let Some(album) = &facts.album else { continue };
        let key = match &facts.release_mbid {
            Some(mbid) => format!("m\u{1f}{mbid}"),
            None => format!(
                "t\u{1f}{}\u{1f}{}",
                spec.map(|credit| normalize(&credit.text))
                    .unwrap_or_default(),
                normalize(album)
            ),
        };
        keyed.entry(key).or_default().push((*index, item));
    }
    let sets = in_sets.into_values();
    let mut formed: Vec<_> = sets
        .map(|(first, members)| (format!("s\u{1f}{first}"), members))
        .collect();
    for (key, members) in keyed {
        let answered = members
            .iter()
            .any(|(_, item)| item.held.contains(&"mb_release"));
        if key.starts_with('m') && !answered {
            formed.push((key, members.into_iter().map(|(index, _)| index).collect()));
            continue;
        }
        for (part, members) in split_by_folder(&members).into_iter().enumerate() {
            formed.push((format!("{key}\u{1f}{part}"), members));
        }
    }
    formed
}

/// The disc set that each file of one is in, by its place in the library.
fn sets_of(library: &Library) -> HashMap<SourceItemKey, usize> {
    let sets = library.disc_sets.iter().enumerate();
    sets.flat_map(|(at, set)| {
        let files = set.discs.iter().flat_map(|(_, files)| files);
        files.map(move |file| (*file, at))
    })
    .collect()
}

/// The release each item's claims put it on, as the catalog forms releases
/// for files the resolver places, by the source item's key. The resolver
/// reads it to tell two tracks of one release apart before anything is
/// bound. An item with no album, or no audio, is on none.
pub fn release_keys(library: &Library) -> HashMap<SourceItemKey, String> {
    let items: Vec<&Item> = library
        .items
        .iter()
        .filter(|item| item.audio.is_some() && !item.retired)
        .collect();
    let credits = release_credits(&items);
    let listed: Vec<(usize, &Item, Option<&CreditSpec>)> = items
        .iter()
        .zip(&credits)
        .enumerate()
        .map(|(index, (item, spec))| (index, *item, spec.as_ref()))
        .collect();
    let sides = apart_sides(library);
    let mut keys = HashMap::new();
    for (key, members) in form_releases(&listed, &sets_of(library)) {
        let parts = apart_parts(members, |index| {
            items.get(index).and_then(|item| sides.get(&item.id))
        });
        for (part, members) in parts.into_iter().enumerate() {
            let key = apart_key(&key, part);
            for index in members {
                if let Some(item) = items.get(index) {
                    keys.insert(item.id, key.clone());
                }
            }
        }
    }
    keys
}

/// The names that a file credits without an ID, each as a key and as written.
fn untagged<'a>(active: &'a Active<'_>) -> impl Iterator<Item = (&'a str, &'a str)> {
    let specs = [&active.track_credit, &active.release_credit];
    let names = specs.into_iter().flatten().flat_map(|spec| &spec.names);
    names.filter_map(|(key, name, _)| match key {
        ArtistKey::Name(own) => Some((own.as_str(), name.as_str())),
        ArtistKey::Mbid(_) => None,
    })
}

/// A date and its year, when the claim holds one.
fn dated(value: Option<String>) -> (Option<String>, Option<i64>) {
    match value.as_deref().and_then(parse_date) {
        Some((date, year)) => (Some(date), Some(year)),
        None => (None, None),
    }
}

/// Resolves a library: binds every item to a recording by the policy, forms
/// the catalog its claims describe, derives `entity_successor`, and projects
/// what each entity shows.
///
/// It is pure, and it reads the current assignments and member memory only
/// to preserve identity across changes. Run on a library it has just
/// resolved, it reports no change.
pub fn resolve(library: &Library, policy: &Policy) -> Resolution {
    let implied = crate::discs::apply(library, policy);
    let library = implied.as_ref().unwrap_or(library);
    let folded = fold(library, policy);

    let rec_canon = |row: RecordingKey| follow_merge(&library.recording_merges, row);
    let track_canon = |row: TrackKey| follow_merge(&library.track_merges, row);
    let release_canon = |row: ReleaseKey| follow_merge(&library.release_merges, row);

    // Live file membership before this resolve (non-retired items only), used
    // to detect newly-emptied entities and derive their immediate successors.
    let mut before_rec_members: HashMap<RecordingKey, Vec<SourceItemKey>> = HashMap::new();
    let mut before_track_members: HashMap<TrackKey, Vec<SourceItemKey>> = HashMap::new();
    let mut before_release_members: HashMap<ReleaseKey, Vec<SourceItemKey>> = HashMap::new();
    let mut before_group_members: HashMap<ReleaseGroupKey, Vec<SourceItemKey>> = HashMap::new();
    let mut existing_recordings: HashSet<RecordingKey> = HashSet::new();
    for item in &library.items {
        let Some(current) = item.current else {
            continue;
        };
        existing_recordings.insert(current.recording);
        existing_recordings.insert(rec_canon(current.recording));
        if item.retired {
            continue;
        }
        before_rec_members
            .entry(current.recording)
            .or_default()
            .push(item.id);
        let rel = current.release.or_else(|| {
            current
                .appearance
                .and_then(|app| library.appearances.get(&app)?.1)
        });
        if let Some(app) = current.appearance {
            before_track_members.entry(app).or_default().push(item.id);
        }
        if let Some(rel) = rel {
            let rel_c = release_canon(rel);
            before_release_members
                .entry(rel_c)
                .or_default()
                .push(item.id);
            let grp = library
                .releases
                .get(&rel_c)
                .map(|existing| existing.group)
                .or(current.release_group);
            if let Some(grp) = grp {
                before_group_members.entry(grp).or_default().push(item.id);
            }
        }
    }

    // Recordings: one for each the fold bound an item to.
    let mut recordings: Vec<RecordingOut> = folded
        .recs
        .iter()
        .enumerate()
        .map(|(index, key)| RecordingOut {
            r: match key {
                RecKey::Row(row) => Ref::Row(*row),
                RecKey::Founded(_) => Ref::New(index),
            },
            title: None,
            credit: None,
            projected: false,
        })
        .collect();

    let mut after_rec_of_item: HashMap<SourceItemKey, Ref<RecordingKey>> = HashMap::new();
    let mut frozen_items: Vec<&Item> = Vec::new();
    let mut actives: Vec<Active<'_>> = Vec::new();
    for (seq, (item, bound)) in library.items.iter().zip(&folded.items).enumerate() {
        let final_rec = match bound.rec.and_then(|rec| recordings.get(rec)) {
            Some(recording) => Some(recording.r),
            None => item
                .current
                .map(|current| Ref::Row(rec_canon(current.recording))),
        };
        if !item.retired
            && let Some(rec_ref) = final_rec
        {
            after_rec_of_item.insert(item.id, rec_ref);
        }
        if !item.retired && bound.frozen && !bound.pinned {
            frozen_items.push(item);
        }
        let Some(rec) = bound.rec.filter(|_| !bound.frozen || bound.pinned) else {
            continue;
        };
        let Some(recording) = recordings.get(rec) else {
            continue;
        };
        let facts = &item.facts;
        actives.push(Active {
            seq,
            item,
            rec,
            assign: bound.keep_row.map_or(recording.r, Ref::Row),
            track_credit: track_credit(facts),
            release_credit: None,
            shown_credit: None,
            release: None,
            appearance: None,
            pinned: bound.pinned,
        });
    }

    let rec_successors = derive_successors(
        Kind::Recording,
        existing_recordings,
        &library.recording_merges,
        &before_rec_members,
        &after_rec_of_item,
        library,
    );
    let rec_edits = resolve_edits(Kind::Recording, &library.edits, &rec_successors);

    let credits = release_credits(&actives.iter().map(|active| active.item).collect::<Vec<_>>());
    for (active, spec) in actives.iter_mut().zip(credits) {
        active.release_credit = spec;
    }
    let sets = sets_of(library);
    let unpinned: Vec<(usize, &Item, Option<&CreditSpec>)> = actives
        .iter()
        .enumerate()
        .filter(|(_, active)| !active.pinned)
        .map(|(index, active)| (index, active.item, active.release_credit.as_ref()))
        .collect();
    let mut forming: Vec<Forming> = form_releases(&unpinned, &sets)
        .into_iter()
        .map(|(key, members)| Forming {
            key,
            members,
            r: Ref::New(0),
        })
        .collect();

    let release_of = |item: &Item| -> Option<ReleaseKey> {
        let current = item.current?;
        let release = current.release.or_else(|| {
            let appearance = current.appearance?;
            library.appearances.get(&appearance)?.1
        })?;
        Some(release_canon(release))
    };

    // Standing owner release merges keep merged formations together.
    let merged: HashSet<ReleaseKey> = library
        .release_merges
        .keys()
        .filter_map(|&row| {
            let canon = release_canon(row);
            (canon != row).then_some(canon)
        })
        .collect();
    if !merged.is_empty() {
        let mut parents: Vec<usize> = (0..forming.len()).collect();
        let mut holder: HashMap<ReleaseKey, usize> = HashMap::new();
        for (at, release) in forming.iter().enumerate() {
            for member in &release.members {
                let Some(canonical) = actives
                    .get(*member)
                    .and_then(|active| release_of(active.item))
                else {
                    continue;
                };
                if merged.contains(&canonical) {
                    let first = *holder.entry(canonical).or_insert(at);
                    union(&mut parents, first, at);
                }
            }
        }
        let mut joined: BTreeMap<usize, Forming> = BTreeMap::new();
        for (at, release) in std::mem::take(&mut forming).into_iter().enumerate() {
            match joined.entry(find(&mut parents, at)) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(release);
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    let into = entry.get_mut();
                    into.key = into.key.clone().min(release.key);
                    into.members.extend(release.members);
                    into.members.sort_unstable();
                }
            }
        }
        forming = joined.into_values().collect();
    }

    let mut owner_groups = owner_entities(&library.edits, Kind::ReleaseGroup, &HashMap::new());
    owner_groups.extend(
        library
            .groups
            .iter()
            .filter(|(_, g)| g.presentation.is_some() || g.preferred_release.is_some())
            .map(|(row, _)| *row),
    );
    let mut owner_releases = owner_entities(&library.edits, Kind::Release, &library.release_merges);
    owner_releases.extend(
        library
            .releases
            .iter()
            .filter(|(_, ex)| ex.chosen_group.is_some() || owner_groups.contains(&ex.group))
            .map(|(&rel_row, _)| release_canon(rel_row)),
    );

    let live_releases_before: HashSet<ReleaseKey> =
        before_release_members.keys().copied().collect();
    let release_memory: MemoryIndex<ReleaseKey> = MemoryIndex::new(library, Kind::Release);

    // Automatic release formation never silently collapses two distinct
    // releases that BOTH carry owner input. Releases a standing answer put
    // together count as one.
    let joined_releases = joined(library.answer_joins.iter().map(|join| &join.releases));
    let owner_of = |rel: ReleaseKey| {
        let rel = release_canon(rel);
        joined_releases.get(&rel).copied().unwrap_or(rel)
    };
    let effective_owner_release = |item: &Item| -> Option<ReleaseKey> {
        let rel = release_of(item)?;
        if let Some(emptied_owner) = release_memory.emptied_owner_for(
            rel,
            item.id,
            &live_releases_before,
            &library.release_merges,
            &owner_releases,
        ) {
            return Some(owner_of(emptied_owner));
        }
        owner_releases.contains(&rel).then(|| owner_of(rel))
    };
    let mut split_forming: Vec<Forming> = Vec::with_capacity(forming.len());
    for release in forming {
        let tagged: Vec<(usize, Option<ReleaseKey>)> = release
            .members
            .iter()
            .map(|&m| {
                (
                    m,
                    actives.get(m).and_then(|a| effective_owner_release(a.item)),
                )
            })
            .collect();
        let distinct_owners: BTreeSet<ReleaseKey> = tagged.iter().filter_map(|(_, o)| *o).collect();
        if let Some(&first_owner) = distinct_owners.first()
            && distinct_owners.len() > 1
        {
            let mut buckets: BTreeMap<ReleaseKey, Vec<usize>> = BTreeMap::new();
            for (member, owner) in tagged {
                buckets
                    .entry(owner.unwrap_or(first_owner))
                    .or_default()
                    .push(member);
            }
            for (owner_rel, members) in buckets {
                split_forming.push(Forming {
                    key: format!("{}\u{1f}o{owner_rel}", release.key),
                    members,
                    r: Ref::New(0),
                });
            }
        } else {
            split_forming.push(release);
        }
    }
    forming = split_forming;

    let sides = apart_sides(library);
    if !sides.is_empty() {
        let mut kept: Vec<Forming> = Vec::with_capacity(forming.len());
        for release in forming {
            let parts = apart_parts(release.members, |member| {
                actives
                    .get(member)
                    .and_then(|active| sides.get(&active.item.id))
            });
            for (part, members) in parts.into_iter().enumerate() {
                kept.push(Forming {
                    key: apart_key(&release.key, part),
                    members,
                    r: Ref::New(0),
                });
            }
        }
        forming = kept;
    }

    let no_preferred_rel: HashSet<(ReleaseKey, usize)> = HashSet::new();
    let release_votes: Vec<ClusterVotes<ReleaseKey>> = forming
        .iter()
        .map(|release| {
            let mut live_votes = Vec::new();
            let mut members = Vec::new();
            for &index in &release.members {
                let Some(active) = actives.get(index) else {
                    continue;
                };
                members.push(active.item.id);
                if let Some(rel) = release_of(active.item) {
                    let native = release_memory.is_native(
                        rel,
                        active.item.id,
                        &live_releases_before,
                        &library.release_merges,
                    );
                    live_votes.push((rel, native));
                }
            }
            ClusterVotes {
                key: release.key.clone(),
                live_votes,
                members,
            }
        })
        .collect();
    let rows = keep_rows(
        &release_votes,
        &live_releases_before,
        &library.release_merges,
        &release_memory,
        &owner_releases,
        &no_preferred_rel,
        |_, _| true,
    );
    for (index, (release, row)) in forming.iter_mut().zip(rows).enumerate() {
        release.r = row.map_or(Ref::New(index), Ref::Row);
    }
    // Each pinned file joins the release it is on, or holds it alone.
    for (index, active) in actives.iter().enumerate() {
        if !active.pinned {
            continue;
        }
        let Some(row) = release_of(active.item) else {
            continue;
        };
        match forming
            .iter_mut()
            .find(|release| release.r == Ref::Row(row))
        {
            Some(release) => release.members.push(index),
            None => forming.push(Forming {
                key: format!("p\u{1f}{row}"),
                members: vec![index],
                r: Ref::Row(row),
            }),
        }
    }
    let unknown = credit(&[UNKNOWN.to_owned()], &[], &[], None);
    for (index, release) in forming.iter_mut().enumerate() {
        release.members.sort_unstable();
        let nameless = release.members.iter().all(|member| {
            actives
                .get(*member)
                .is_some_and(|active| names_no_artist(&active.item.facts))
        });
        for member in &release.members {
            if let Some(active) = actives.get_mut(*member) {
                active.release = Some(index);
                active.shown_credit = if nameless {
                    unknown.clone()
                } else {
                    active.release_credit.clone()
                };
            }
        }
    }

    // Derive release successors before projecting release display edits.
    let mut after_release_of_item: HashMap<SourceItemKey, Ref<ReleaseKey>> = actives
        .iter()
        .filter_map(|a| Some((a.item.id, forming.get(a.release?)?.r)))
        .collect();
    after_release_of_item.extend(
        frozen_items
            .iter()
            .filter_map(|item| Some((item.id, Ref::Row(release_of(item)?)))),
    );
    let release_successors = derive_successors(
        Kind::Release,
        library.releases.keys().copied(),
        &library.release_merges,
        &before_release_members,
        &after_release_of_item,
        library,
    );
    let release_edits = resolve_edits(Kind::Release, &library.edits, &release_successors);

    // Appearances: keep current appearance if it fits, otherwise reclaim a
    // remembered appearance matching `(recording, release)`, or allocate one.
    let track_memory: MemoryIndex<TrackKey> = MemoryIndex::new(library, Kind::TrackAppearance);
    let owner_tracks = owner_entities(&library.edits, Kind::TrackAppearance, &library.track_merges);
    type Slot = (Ref<RecordingKey>, Option<usize>, Option<i64>, Option<i64>);
    let mut appearance_rows: Vec<(Ref<TrackKey>, Vec<usize>)> = Vec::new();
    let mut by_slot: HashMap<Slot, usize> = HashMap::new();
    let mut by_row: HashMap<TrackKey, usize> = HashMap::new();
    let slot_of = |active: &Active<'_>| -> Slot {
        (
            active.assign,
            active.release,
            active.item.facts.disc,
            active.item.facts.track,
        )
    };
    for pass in [true, false] {
        for (index, active) in actives.iter_mut().enumerate() {
            if active.appearance.is_some() {
                continue;
            }
            let slot = slot_of(active);
            let wanted_release = active
                .release
                .and_then(|at| forming.get(at))
                .map(|release| release.r);
            let fits = |row: &TrackKey| {
                library
                    .appearances
                    .get(row)
                    .is_some_and(|(recording, release)| {
                        let release = release.map(release_canon).map(Ref::Row);
                        Ref::Row(*recording) == active.assign && release == wanted_release
                    })
            };
            let held = if active.pinned {
                active.item.current.and_then(|current| current.appearance)
            } else {
                active
                    .item
                    .current
                    .and_then(|current| current.appearance)
                    .filter(&fits)
                    .or_else(|| {
                        track_memory.best_remembered(active.item.id, &owner_tracks, |row| {
                            track_canon(row) == row && fits(&row)
                        })
                    })
            };
            let at = match (pass, held) {
                (true, Some(row)) => *by_row.entry(row).or_insert_with(|| {
                    appearance_rows.push((Ref::Row(row), Vec::new()));
                    appearance_rows.len() - 1
                }),
                (true, None) => continue,
                (false, _) => match by_slot.get(&slot) {
                    Some(at) => *at,
                    None => {
                        appearance_rows.push((Ref::New(appearance_rows.len()), Vec::new()));
                        appearance_rows.len() - 1
                    }
                },
            };
            by_slot.entry(slot).or_insert(at);
            if let Some((_, members)) = appearance_rows.get_mut(at) {
                members.push(index);
            }
            active.appearance = Some(at);
        }
    }
    for (_, members) in &mut appearance_rows {
        members.sort_unstable();
    }

    // Derive track appearance successors before projecting display edits.
    let mut after_track_of_item: HashMap<SourceItemKey, Ref<TrackKey>> = actives
        .iter()
        .filter_map(|a| {
            let (r, _) = appearance_rows.get(a.appearance?)?;
            let target = match *r {
                Ref::Row(row) => Ref::Row(track_canon(row)),
                Ref::New(idx) => Ref::New(idx),
            };
            Some((a.item.id, target))
        })
        .collect();
    after_track_of_item.extend(
        frozen_items
            .iter()
            .filter_map(|item| Some((item.id, Ref::Row(track_canon(item.current?.appearance?))))),
    );
    let track_successors = derive_successors(
        Kind::TrackAppearance,
        library.appearances.keys().copied(),
        &library.track_merges,
        &before_track_members,
        &after_track_of_item,
        library,
    );
    let track_edits = resolve_edits(Kind::TrackAppearance, &library.edits, &track_successors);

    // The IDs that files give, and with which names, before a match adds any.
    let mut tagged_ids: HashSet<String> = HashSet::new();
    let mut tagged_names: HashMap<String, HashSet<String>> = HashMap::new();
    for active in &actives {
        let given = [&active.track_credit, &active.release_credit];
        for (key, name, _) in given.into_iter().flatten().flat_map(|spec| &spec.names) {
            if let ArtistKey::Mbid(id) = key {
                tagged_ids.insert(id.clone());
                let ids = tagged_names.entry(normalize(name)).or_default();
                ids.insert(id.clone());
            }
        }
    }
    // Who the artists of each release are by what it is matched to. This is of
    // the names as they are written, and never of what a redirect made of them.
    let credited: Vec<Option<&Vec<CreditedArtist>>> = forming
        .iter()
        .map(|release| {
            let matched = release.r.row().and_then(|row| library.matched.get(&row));
            let set = release.members.iter().find_map(|member| {
                let set = sets.get(&actives.get(*member)?.item.id)?;
                Some(&library.disc_sets.get(*set)?.release)
            });
            let id = matched.and_then(|of| of.release.as_ref()).or(set)?;
            library.credited.get(id)
        })
        .collect();
    let mut name_ids = NameIds::default();
    for active in &actives {
        let Some(artists) = active
            .release
            .and_then(|at| credited.get(at).copied().flatten())
        else {
            continue;
        };
        for (own, name) in untagged(active) {
            if let Some(id) = reconcile::credited_id(name, artists) {
                name_ids.add(own, id, active.seq);
            }
        }
    }
    // One name of several artists is each of them on the releases that are theirs.
    for active in &mut actives {
        let Some(artists) = active
            .release
            .and_then(|at| credited.get(at).copied().flatten())
        else {
            continue;
        };
        let specs = [
            &mut active.track_credit,
            &mut active.release_credit,
            &mut active.shown_credit,
        ];
        for (key, name, _) in specs.into_iter().flatten().flat_map(|spec| &mut spec.names) {
            let ArtistKey::Name(own) = &*key else {
                continue;
            };
            let tagged: Option<HashSet<&str>> = tagged_names
                .get(own)
                .map(|ids| ids.iter().map(String::as_str).collect());
            let others = name_ids.homonyms(own, tagged.as_ref());
            if let Some(id) = reconcile::credited_id(name, artists)
                && others.contains(&id)
            {
                *key = ArtistKey::Mbid(id.to_owned());
            }
        }
    }

    // Artists: each MusicBrainz ID is one, and a name with no ID is the
    // artist of that exact normalised name, unless its files' IDs or sort
    // names say who it is. A name that had a row by then keeps it, as a
    // redirect to that artist, so what a name stands for never depends on
    // which files came first.
    struct Seen {
        names: Vec<String>,
        sorts: Vec<String>,
        first: usize,
    }
    let mut seen: HashMap<ArtistKey, Seen> = HashMap::new();
    let mut on_tracks: HashSet<ArtistKey> = HashSet::new();
    for active in &actives {
        on_tracks.extend(
            active
                .track_credit
                .iter()
                .flat_map(|spec| spec.names.iter().map(|(key, _, _)| key.clone())),
        );
        let shown = Some(&active.shown_credit).filter(|shown| **shown != active.release_credit);
        for spec in [
            Some(&active.track_credit),
            Some(&active.release_credit),
            shown,
        ]
        .into_iter()
        .flatten()
        .flatten()
        {
            for (key, name, _) in &spec.names {
                let entry = seen.entry(key.clone()).or_insert_with(|| Seen {
                    names: Vec::new(),
                    sorts: Vec::new(),
                    first: active.seq,
                });
                entry.names.push(name.clone());
                entry.sorts.extend(spec.sort.clone());
            }
        }
    }
    // What a person merged, but for what they or the files keep apart.
    let mut tagged_rows: HashMap<ArtistRef, BTreeSet<&str>> = HashMap::new();
    for entry in &library.artist_keys {
        if entry.kind == ArtistKeyKind::Mbid && tagged_ids.contains(&entry.value) {
            let ids = tagged_rows.entry(Ref::Row(entry.artist)).or_default();
            ids.insert(entry.value.as_str());
        }
    }
    let mut artist_rows = ArtistRows::new(&library.noes.artists_apart, tagged_rows);
    let artist_merges = artist_rows.merged(&library.artist_merges);
    let artist_canon = |row: ArtistIdKey| follow_merge(&artist_merges, row);
    let mut mbid_owner: HashMap<&str, ArtistIdKey> = HashMap::new();
    // Rows with an ID of their own, or that a person merged one into.
    let mut identified: HashSet<ArtistIdKey> = HashSet::new();
    let mut name_owner_current: HashMap<&str, ArtistIdKey> = HashMap::new();
    let mut old_name_owners: BTreeMap<i64, HashMap<&str, VecDeque<ArtistIdKey>>> = BTreeMap::new();
    for entry in &library.artist_keys {
        match entry.kind {
            ArtistKeyKind::Mbid => {
                identified.extend([entry.artist, artist_canon(entry.artist)]);
                mbid_owner
                    .entry(entry.value.as_str())
                    .or_insert(entry.artist);
            }
            ArtistKeyKind::Name => {
                let stale_version = entry
                    .normalizer_version
                    .or(library.artist_keys_by)
                    .filter(|&version| version != NORMALIZER_VERSION);
                match stale_version {
                    Some(version) => {
                        old_name_owners
                            .entry(version)
                            .or_default()
                            .entry(entry.value.as_str())
                            .or_default()
                            .push_back(entry.artist);
                    }
                    None => {
                        name_owner_current
                            .entry(entry.value.as_str())
                            .or_insert(entry.artist);
                    }
                }
            }
        }
    }

    let mut ordered: Vec<(&ArtistKey, &Seen)> = seen.iter().collect();
    ordered.sort_by(|a, b| a.1.first.cmp(&b.1.first).then(a.0.cmp(b.0)));
    let mut migrated: HashMap<&ArtistKey, ArtistIdKey> = HashMap::new();
    if !old_name_owners.is_empty() {
        let unnamed: Vec<(&ArtistKey, &Seen)> = ordered
            .iter()
            .copied()
            .filter(|(key, _)| {
                matches!(key, ArtistKey::Name(own) if !name_owner_current.contains_key(own.as_str()))
            })
            .collect();
        for (&version, old_rows) in &mut old_name_owners {
            for (key, entry) in &unnamed {
                if migrated.contains_key(key) {
                    continue;
                }
                let ArtistKey::Name(own) = key else { continue };
                let unchanged = entry.names.iter().any(|spelling| {
                    normalize_by(version, spelling).as_deref() == Some(own.as_str())
                });
                if let Some(row) = unchanged
                    .then(|| old_rows.get_mut(own.as_str()).and_then(VecDeque::pop_front))
                    .flatten()
                {
                    migrated.insert(key, row);
                }
            }
            for (key, entry) in &unnamed {
                if migrated.contains_key(key) {
                    continue;
                }
                let mut votes: Vec<(String, usize, usize)> = Vec::new();
                for (at, spelling) in entry.names.iter().enumerate() {
                    let Some(old) = normalize_by(version, spelling) else {
                        continue;
                    };
                    match votes.iter_mut().find(|(key, _, _)| *key == old) {
                        Some(vote) => vote.1 += 1,
                        None => votes.push((old, 1, at)),
                    }
                }
                votes.sort_by(|a, b| b.1.cmp(&a.1).then(a.2.cmp(&b.2)));
                if let Some(row) = votes.iter().find_map(|(old, _, _)| {
                    old_rows.get_mut(old.as_str()).and_then(VecDeque::pop_front)
                }) {
                    migrated.insert(key, row);
                }
            }
        }
    }

    let row_of = |key: &ArtistKey| -> Option<ArtistIdKey> {
        match key {
            ArtistKey::Mbid(mbid) => mbid_owner.get(mbid.as_str()).copied(),
            ArtistKey::Name(name) => name_owner_current
                .get(name.as_str())
                .or_else(|| migrated.get(key))
                .copied(),
        }
    };
    // Whether what a name is known by may make it `target`. A row that a
    // person merged, also into a cycle, or that has an ID, is not moved by a
    // name.
    let may_stand_for = |key: &ArtistKey, target: &ArtistKey| -> bool {
        let Some(row) = row_of(key) else {
            return true;
        };
        let to = row_of(target);
        to == Some(row)
            || (artist_merges.get(&row).is_none_or(|&into| into == row)
                && !identified.contains(&row)
                && to.map(artist_canon) != Some(row))
    };

    // How many files give each name with the ID of a credited artist in their own
    // tags, and not by the credit of the album they are on.
    let mut under: HashMap<String, BTreeMap<String, usize>> = HashMap::new();
    for active in &actives {
        let given: HashSet<(String, String)> = [
            track_credit(&active.item.facts),
            album_credit(&active.item.facts),
        ]
        .into_iter()
        .flatten()
        .flat_map(|spec| spec.names)
        .filter(|(key, ..)| seen.contains_key(key))
        .filter_map(|(key, name, _)| match key {
            ArtistKey::Mbid(mbid) => Some((normalize(&name), mbid)),
            ArtistKey::Name(_) => None,
        })
        .collect();
        for (name, mbid) in given {
            *under.entry(name).or_default().entry(mbid).or_default() += 1;
        }
    }
    let credited_under = |key: &ArtistKey| -> Option<ArtistKey> {
        if let ArtistKey::Name(name) = key
            && let Some(ids) = under.get(name)
            && let Some((mbid, _)) = ids.iter().max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
        {
            let target = ArtistKey::Mbid(mbid.clone());
            return may_stand_for(key, &target).then_some(target);
        }
        None
    };
    let words = |key: &str| -> Vec<String> {
        let mut words: Vec<String> = key.split(' ').map(str::to_owned).collect();
        words.sort();
        words
    };
    let mut sorted_as: HashMap<String, BTreeSet<ArtistKey>> = HashMap::new();
    for (key, entry) in &seen {
        let names: HashSet<String> = entry.names.iter().map(|name| normalize(name)).collect();
        let claimant = credited_under(key).unwrap_or_else(|| key.clone());
        for sort in &entry.sorts {
            let sort = normalize(sort);
            let reordered = names.iter().any(|name| words(name) == words(&sort));
            if !names.contains(&sort) && reordered {
                sorted_as.entry(sort).or_default().insert(claimant.clone());
            }
        }
    }
    let by_sort = |key: &ArtistKey| -> Option<ArtistKey> {
        let ArtistKey::Name(name) = key else {
            return None;
        };
        if !on_tracks.contains(key) || seen.get(key).is_some_and(|entry| !entry.sorts.is_empty()) {
            return None;
        }
        match sorted_as.get(name)?.iter().collect::<Vec<_>>().as_slice() {
            [one] => may_stand_for(key, one).then(|| (*one).clone()),
            _ => None,
        }
    };
    // `X, The` is `The X` where the library has both, by whichever ID files give the
    // latter where that is one.
    let by_article = |key: &ArtistKey, entry: &Seen| -> Option<ArtistKey> {
        if matches!(key, ArtistKey::Mbid(_)) {
            return None;
        }
        let target = ArtistKey::Name(reconcile::article_first(&entry.names)?);
        if seen.contains_key(&target) {
            return Some(target);
        }
        let is_one = ids_of(&target, &tagged_names, &name_ids).len() == 1;
        is_one.then(|| credited_under(&target)).flatten()
    };
    // Compilations of `Various` or `VA` are by the artist that all others are by.
    let on_albums: HashMap<&ArtistKey, bool> = {
        let mut on: HashMap<&ArtistKey, bool> = HashMap::new();
        for release in &forming {
            let members = release.members.iter().filter_map(|at| actives.get(*at));
            let members: Vec<&Active<'_>> = members.collect();
            let artists: HashSet<String> = members
                .iter()
                .filter_map(|active| Some(normalize(&active.track_credit.as_ref()?.text)))
                .collect();
            let is_compilation =
                artists.len() > 1 || members.iter().all(|active| active.item.facts.compilation);
            for active in members {
                let names = active.release_credit.iter().flat_map(|spec| &spec.names);
                for (key, ..) in names {
                    *on.entry(key).or_insert(true) &= is_compilation;
                }
            }
        }
        on
    };
    let by_various = |key: &ArtistKey| -> Option<ArtistKey> {
        let ArtistKey::Name(own) = key else {
            return None;
        };
        let is_theirs = matches!(own.as_str(), "various" | "va")
            && !on_tracks.contains(key)
            && !tagged_names.contains_key(own)
            && on_albums.get(key) == Some(&true);
        is_theirs.then(|| ArtistKey::Name(normalize(VARIOUS)))
    };
    // Names with no ID of their own that their matches say are one artist, by that ID:
    // the artist who has it in the files, or else the name that is written as at the
    // service, or on the most files.
    let mut by_id: BTreeMap<&str, Vec<(&ArtistKey, &Seen)>> = BTreeMap::new();
    for (key, entry) in &ordered {
        if let ArtistKey::Name(own) = key
            && !tagged_names.contains_key(own)
            && let Some(id) = name_ids.only(own)
        {
            by_id.entry(id).or_default().push((*key, *entry));
        }
    }
    let service_names: HashSet<String> = credited
        .iter()
        .copied()
        .flatten()
        .flatten()
        .flat_map(|artist| [Some(&artist.name), artist.own_name.as_ref()])
        .flatten()
        .map(|name| normalize(name))
        .collect();
    let mut by_match: HashMap<&ArtistKey, ArtistKey> = HashMap::new();
    for (id, names) in &by_id {
        let are_kin = |one: &Seen, other: &Seen| {
            let one = one.names.first().zip(other.names.first());
            one.is_some_and(|(one, other)| reconcile::are_kin(one, other))
        };
        let tagged = ArtistKey::Mbid((*id).to_owned());
        for (key, entry) in names {
            let kin = names.iter().filter(|(_, other)| are_kin(entry, other));
            let best = kin.max_by_key(|(key, entry)| {
                let is_written = matches!(key, ArtistKey::Name(own) if service_names.contains(own));
                let first = std::cmp::Reverse((entry.first, *key));
                (is_written, entry.names.len(), first)
            });
            let by_tag = seen.get(&tagged).filter(|of| are_kin(entry, of));
            let target = match by_tag {
                Some(_) => Some(&tagged),
                None => best.map(|(key, _)| *key),
            };
            if let Some(target) = target.filter(|target| target != key) {
                by_match.insert(*key, target.clone());
            }
        }
    }
    // Whom each name stands for, by the ID in the files, or else by a sort name or a rule.
    // Those lead to no artist whom a person keeps apart from the name, or whose IDs are
    // others on the whole way there. A name that is only written otherwise comes last, as
    // it goes where the other name does.
    let mut standing: HashMap<ArtistKey, ArtistKey> = HashMap::new();
    // Those whose own spellings are not what the artist is called.
    let mut unlike: HashSet<&ArtistKey> = HashSet::new();
    let mut by_rule: HashSet<&ArtistKey> = HashSet::new();
    let mut unlisted: HashMap<ArtistKey, usize> = HashMap::new();
    let mut artist_ref = |key: &ArtistKey| {
        let next = unlisted.len();
        let new = || Ref::New(*unlisted.entry(key.clone()).or_insert(next));
        row_of(key).map_or_else(new, Ref::Row)
    };
    // A name that files give with an ID is that artist, whatever else is matched to it.
    for (key, _) in &ordered {
        let mut ids = ids_of(key, &tagged_names, &name_ids);
        if let Some(ArtistKey::Mbid(id)) = credited_under(key) {
            ids.retain(|of| *of == id);
        }
        artist_rows.tell(artist_ref(key), ids);
    }
    let written = |key: &ArtistKey, entry: &Seen| {
        let to = by_article(key, entry).or_else(|| by_various(key));
        to.filter(|to| may_stand_for(key, to))
    };
    let (last, first): (Vec<_>, Vec<_>) = ordered.iter().partition(|(key, entry)| {
        let is_told = credited_under(key).or_else(|| by_sort(key)).is_some();
        !is_told && written(key, entry).is_some()
    });
    for (key, entry) in first.into_iter().chain(last) {
        // One that leads back here is no other artist.
        let end = |to: &ArtistKey| {
            let end = follow_merge(&standing, to.clone());
            (end != *key).then_some(end)
        };
        if let Some(to) = credited_under(key) {
            let end = end(&to);
            if end.is_some_and(|end| artist_rows.join(artist_ref(key), artist_ref(&end))) {
                standing.insert(key.clone(), to);
            }
            continue;
        }
        let matched = || by_match.get(key).filter(|to| may_stand_for(key, to));
        let is_one = |key: &ArtistKey| ids_of(key, &tagged_names, &name_ids).len() < 2;
        let alike = [
            (by_sort(key), false),
            (written(key, entry), true),
            (matched().cloned(), true),
        ];
        let mut alike = alike.into_iter().filter_map(|(to, rule)| Some((to?, rule)));
        let found = alike.find(|(to, _)| {
            let end = end(to).filter(|_| is_one(key) && is_one(to));
            end.is_some_and(|end| artist_rows.join_alike(artist_ref(key), artist_ref(&end)))
        });
        if let Some((to, is_ruled)) = found {
            if is_ruled {
                by_rule.insert(key);
            }
            unlike.insert(key);
            standing.insert(key.clone(), to);
        }
    }
    let stands_for = |key: &ArtistKey| follow_merge(&standing, key.clone());
    let mut merged_artists: HashMap<ArtistKey, Seen> = HashMap::new();
    for &(key, entry) in &ordered {
        let merged = merged_artists
            .entry(stands_for(key))
            .or_insert_with(|| Seen {
                names: Vec::new(),
                sorts: Vec::new(),
                first: entry.first,
            });
        merged.first = merged.first.min(entry.first);
        if matches!(key, ArtistKey::Mbid(_)) {
            merged.names.splice(0..0, entry.names.iter().cloned());
        } else if !unlike.contains(key) {
            merged.names.extend(entry.names.iter().cloned());
        }
        merged.sorts.extend(entry.sorts.iter().cloned());
    }
    if let Some(various) = merged_artists.get_mut(&ArtistKey::Name(normalize(VARIOUS)))
        && various.names.is_empty()
    {
        various.names.push(VARIOUS.to_owned());
    }
    let mut artist_keys: Vec<(&ArtistKey, &Seen)> = merged_artists.iter().collect();
    artist_keys.sort_by(|a, b| a.1.first.cmp(&b.1.first).then(a.0.cmp(b.0)));

    let mut artists: Vec<ArtistOut> = Vec::new();
    let mut artist_index: HashMap<ArtistKey, usize> = HashMap::new();
    let mut row_to_index: HashMap<ArtistIdKey, usize> = HashMap::new();
    let mut redirected_claims: BTreeMap<ArtistIdKey, (Vec<String>, Vec<String>)> = BTreeMap::new();
    // After the artists, the rows of names that stand for one of them. A name that a
    // rule leads there has one from the start, for a person to keep it apart by.
    let redirected = ordered.iter().copied().filter(|(key, _)| {
        standing.contains_key(*key) && (row_of(key).is_some() || by_rule.contains(key))
    });
    for (key, entry) in artist_keys.into_iter().chain(redirected) {
        let Some(name) = pick(entry.names.iter().cloned()) else {
            continue;
        };
        let (match_name, mbid, durable_key) = match key {
            ArtistKey::Mbid(mbid) => (
                normalize(&name),
                Some(mbid.clone()),
                (ArtistKeyKind::Mbid, mbid.clone()),
            ),
            ArtistKey::Name(own) => (own.clone(), None, (ArtistKeyKind::Name, own.clone())),
        };
        let row = row_of(key);
        if let Some(row_id) = row {
            let canon = artist_canon(row_id);
            if canon != row_id {
                let claims = redirected_claims.entry(canon).or_default();
                claims.0.extend(entry.names.iter().cloned());
                claims.1.extend(entry.sorts.iter().cloned());
            }
        }
        if let Some(row_id) = row
            && let Some(&existing_at) = row_to_index.get(&row_id)
        {
            artist_index.insert(key.clone(), existing_at);
            continue;
        }
        let at = artists.len();
        artist_index.insert(key.clone(), at);
        if let Some(row_id) = row {
            row_to_index.insert(row_id, at);
        }
        artists.push(ArtistOut {
            r: row.map_or(Ref::New(at), Ref::Row),
            name,
            sort_name: pick(entry.sorts.iter().cloned()).unwrap_or_default(),
            match_name,
            mbid,
            key: Some(durable_key),
        });
    }
    for (canon, (names, sorts)) in redirected_claims {
        if row_to_index.contains_key(&canon) {
            continue;
        }
        let Some(name) = pick(names) else {
            continue;
        };
        artists.push(ArtistOut {
            r: Ref::Row(canon),
            match_name: normalize(&name),
            name,
            sort_name: pick(sorts).unwrap_or_default(),
            mbid: None,
            key: None,
        });
    }

    // Each redirect leads straight to the artist at its end, whether a
    // person merged them or a name stands for them.
    let mut redirects: HashMap<Ref<ArtistIdKey>, Ref<ArtistIdKey>> = artist_merges
        .iter()
        .filter(|(from, to)| from != to)
        .map(|(&from, &to)| (Ref::Row(from), Ref::Row(to)))
        .collect();
    let artist_of = |key: &ArtistKey| Some(artists.get(*artist_index.get(key)?)?.r);
    for (key, _) in &ordered {
        if standing.contains_key(*key)
            && let Some(to) = artist_of(&stands_for(key))
            && let Some(from) = row_of(key).map(Ref::Row).or_else(|| artist_of(key))
            && to != from
        {
            redirects.entry(from).or_insert(to);
        }
    }
    let led = redirects.keys().filter_map(|&from| {
        let to = follow_merge(&redirects, from);
        (to != from).then_some((from, to))
    });
    let (known, new): (Vec<_>, Vec<_>) = led.partition(|(from, _)| from.row().is_some());
    let artist_successors: HashMap<ArtistIdKey, Ref<ArtistIdKey>> = known
        .into_iter()
        .filter_map(|(from, to)| Some((from.row()?, to)))
        .collect();
    let artist_edits = resolve_edits(Kind::Artist, &library.edits, &artist_successors);
    for artist in &mut artists {
        if let Some(name) = artist_edits.get(&(artist.r, "name")) {
            artist.name.clone_from(name);
        }
        // With no sort name in the tags, the name is one.
        if artist.sort_name.is_empty() {
            artist.sort_name.clone_from(&artist.name);
        }
    }

    // Credits: values, the same wherever the same artists are credited the
    // same way.
    type Written<'a> = (&'a str, Vec<(ArtistIdKey, &'a str, &'a str)>);
    let mut existing: HashMap<Written<'_>, CreditKey> = HashMap::new();
    for credit in library.credits.iter().rev() {
        let names = credit
            .names
            .iter()
            .map(|(row, name, join)| (*row, name.as_str(), join.as_str()));
        existing.insert((credit.text.as_str(), names.collect()), credit.id);
    }
    let mut credits: Vec<CreditOut> = Vec::new();
    let mut credit_index: HashMap<CreditSpec, Option<usize>> = HashMap::new();
    let mut credit_of = |spec: &CreditSpec| -> Option<usize> {
        if let Some(at) = credit_index.get(spec) {
            return *at;
        }
        let names: Option<Vec<(usize, String, String)>> = spec
            .names
            .iter()
            .map(|(key, name, join)| {
                let at = artist_index.get(&stands_for(key))?;
                Some((*at, name.clone(), join.clone()))
            })
            .collect();
        let at = names.map(|names| {
            let rows: Option<Vec<(ArtistIdKey, &str, &str)>> = names
                .iter()
                .map(|(at, name, join)| match artists.get(*at)?.r {
                    Ref::Row(row) => Some((row, name.as_str(), join.as_str())),
                    Ref::New(_) => None,
                })
                .collect();
            let row = rows.and_then(|rows| existing.get(&(spec.text.as_str(), rows)).copied());
            let same = credits
                .iter()
                .position(|credit: &CreditOut| credit.text == spec.text && credit.names == names);
            same.unwrap_or_else(|| {
                credits.push(CreditOut {
                    r: row.map_or(Ref::New(credits.len()), Ref::Row),
                    text: spec.text.clone(),
                    names,
                });
                credits.len() - 1
            })
        });
        credit_index.insert(spec.clone(), at);
        at
    };

    let title_of = |facts: &Facts| facts.title.clone().or_else(|| facts.title_inferred.clone());
    let from_tags = |members: &[&Active<'_>]| -> Vec<String> {
        let tagged: Vec<String> = members
            .iter()
            .filter_map(|active| active.item.facts.title.clone())
            .collect();
        if tagged.is_empty() {
            members
                .iter()
                .filter_map(|active| title_of(&active.item.facts))
                .collect()
        } else {
            tagged
        }
    };
    let mut by_recording: BTreeMap<usize, Vec<&Active<'_>>> = BTreeMap::new();
    for active in &actives {
        by_recording.entry(active.rec).or_default().push(active);
    }
    for (rec, members) in &by_recording {
        let credit = pick(
            members
                .iter()
                .filter_map(|active| active.track_credit.clone()),
        )
        .and_then(|spec| credit_of(&spec));
        if let Some(recording) = recordings.get_mut(*rec) {
            recording.title = rec_edits
                .get(&(recording.r, "title"))
                .cloned()
                .or_else(|| pick(from_tags(members)));
            recording.credit = credit;
            recording.projected = true;
        }
    }

    let mut appearances: Vec<AppearanceOut> = Vec::new();
    let mut emitted_appearances: HashSet<TrackKey> = HashSet::new();
    let mut redirected_appearances: BTreeMap<TrackKey, Vec<&Active<'_>>> = BTreeMap::new();
    let mut make_appearance =
        |r: Ref<TrackKey>, members: &[&Active<'_>]| -> Option<AppearanceOut> {
            let first = members.first()?;
            let credit = pick(members.iter().filter_map(|a| a.track_credit.clone()))
                .and_then(|spec| credit_of(&spec));
            Some(AppearanceOut {
                r,
                recording: first.assign,
                release: first.release,
                title: track_edits
                    .get(&(r, "title"))
                    .cloned()
                    .or_else(|| pick(from_tags(members))),
                credit,
                disc: pick(members.iter().filter_map(|a| a.item.facts.disc)),
                track: pick(members.iter().filter_map(|a| a.item.facts.track)),
                duration_ms: pick(members.iter().filter_map(|a| a.item.facts.duration_ms)),
                added_at_ms: members.iter().map(|a| a.item.first_seen_ms).min(),
            })
        };
    for (r, members) in &appearance_rows {
        let members: Vec<&Active<'_>> = members.iter().filter_map(|i| actives.get(*i)).collect();
        let Some(out) = make_appearance(*r, &members) else {
            continue;
        };
        if let Ref::Row(row) = *r {
            emitted_appearances.insert(row);
            let canon = track_canon(row);
            if canon != row {
                redirected_appearances
                    .entry(canon)
                    .or_default()
                    .extend(members);
            }
        }
        appearances.push(out);
    }
    for (canon, mut members) in redirected_appearances {
        if emitted_appearances.contains(&canon) {
            continue;
        }
        members.sort_unstable_by_key(|active| active.seq);
        if let Some(out) = make_appearance(Ref::Row(canon), &members) {
            appearances.push(out);
        }
    }

    struct Formed<'a> {
        members: Vec<&'a Active<'a>>,
        recordings: HashSet<usize>,
        group_mbid: Option<String>,
        /// The album that its match is of, and its tracks to tell copies by.
        matched: Option<&'a str>,
        songs: Vec<CopiedTrack>,
        family: (String, String),
        claimed: Option<CreditSpec>,
        lossless: bool,
        tracks: usize,
        first: usize,
    }
    let mut releases: Vec<ReleaseOut> = Vec::new();
    let mut formed: Vec<Formed<'_>> = Vec::new();
    for release in &forming {
        let members: Vec<&Active<'_>> = release
            .members
            .iter()
            .filter_map(|index| actives.get(*index))
            .collect();
        // A disc set is called what its first disc is. Edits may keep it from being one
        // release, and one with none of that disc is called what its own files are.
        let set = members.iter().find_map(|active| sets.get(&active.item.id));
        let first_disc = set.and_then(|set| library.disc_sets.get(*set)?.discs.first());
        let is_first = |active: &&Active<'_>| {
            first_disc.is_some_and(|(_, files)| files.contains(&active.item.id))
        };
        let mut naming: Vec<&Active<'_>> = members.iter().copied().filter(is_first).collect();
        if naming.is_empty() {
            naming.clone_from(&members);
        }
        let spec = pick(
            naming
                .iter()
                .filter_map(|active| active.release_credit.clone()),
        );
        let shown = pick(
            naming
                .iter()
                .filter_map(|active| active.shown_credit.clone()),
        );
        let title = release_edits
            .get(&(release.r, "album"))
            .cloned()
            .or_else(|| {
                pick(
                    naming
                        .iter()
                        .filter_map(|active| active.item.facts.album.clone()),
                )
            });
        let (date, year) = dated(
            release_edits
                .get(&(release.r, "date"))
                .cloned()
                .or_else(|| {
                    pick(members.iter().filter_map(|active| {
                        active
                            .item
                            .facts
                            .date
                            .as_deref()
                            .and_then(parse_date)
                            .map(|(date, _)| date)
                    }))
                }),
        );
        let matched = release.r.row().and_then(|row| library.matched.get(&row));
        let mut songs: BTreeMap<Option<usize>, CopiedTrack> = BTreeMap::new();
        for active in &members {
            let facts = &active.item.facts;
            let title = title_of(facts)
                .map(|title| core(&title))
                .unwrap_or_default();
            let song = songs.entry(active.appearance);
            song.or_insert((title, facts.duration_ms));
        }
        formed.push(Formed {
            matched: matched.and_then(|of| of.album.as_deref()),
            songs: songs.into_values().collect(),
            recordings: members.iter().map(|active| active.rec).collect(),
            group_mbid: pick(
                members
                    .iter()
                    .filter_map(|active| active.item.facts.release_group_mbid.clone()),
            ),
            family: (
                spec.as_ref()
                    .map(|spec| normalize(&spec.text))
                    .unwrap_or_default(),
                title.as_deref().map(core).unwrap_or_default(),
            ),
            claimed: spec.clone().filter(|spec| Some(spec) != shown.as_ref()),
            lossless: members.iter().all(|active| active.item.lossless),
            tracks: members
                .iter()
                .filter_map(|active| active.appearance)
                .collect::<HashSet<_>>()
                .len(),
            first: members
                .iter()
                .map(|active| active.seq)
                .min()
                .unwrap_or(usize::MAX),
            members: members.clone(),
        });
        releases.push(ReleaseOut {
            r: release.r,
            group: 0,
            title,
            credit: shown.and_then(|spec| credit_of(&spec)),
            date,
            year,
            picture: pick(members.iter().filter_map(|active| active.item.cover)),
        });
    }

    // Release groups: owner choice, then shared release-group MBID, then same
    // album artist & title sharing >= half of the smaller release's recordings.
    let chosen = |release: &ReleaseOut| library.releases.get(&release.r.row()?)?.chosen_group;
    let mut parents: Vec<usize> = (0..releases.len()).collect();
    let mut by_album: BTreeMap<&str, Vec<ReleaseGroupKey>> = BTreeMap::new();
    for join in &library.answer_joins {
        by_album
            .entry(join.album.as_str())
            .or_default()
            .extend(&join.groups);
    }
    let joined_groups = joined(
        library
            .answer_joins
            .iter()
            .map(|join| &join.groups)
            .chain(by_album.values()),
    );
    let group_owner = |group: ReleaseGroupKey| joined_groups.get(&group).copied().unwrap_or(group);
    let live_groups_before: HashSet<ReleaseGroupKey> =
        before_group_members.keys().copied().collect();
    let no_group_merges: HashMap<ReleaseGroupKey, ReleaseGroupKey> = HashMap::new();
    let group_memory: MemoryIndex<ReleaseGroupKey> = MemoryIndex::new(library, Kind::ReleaseGroup);
    let mut comp_owner_group: Vec<Option<ReleaseGroupKey>> = releases
        .iter()
        .zip(&formed)
        .map(|(release, formed)| {
            let current_group = library.releases.get(&release.r.row()?)?.group;
            // If every member of this release came from an emptied owner-input
            // group, protect that owner group unless a standing answer joins it.
            let emptied_owner = formed
                .members
                .iter()
                .try_fold(None, |acc, active| {
                    let other = group_memory.emptied_owner_for(
                        current_group,
                        active.item.id,
                        &live_groups_before,
                        &no_group_merges,
                        &owner_groups,
                    )?;
                    match acc {
                        None => Some(Some(other)),
                        Some(prev) if prev == other => Some(Some(prev)),
                        Some(_) => None,
                    }
                })
                .flatten();
            if let Some(other) = emptied_owner {
                return Some(group_owner(other));
            }
            owner_groups
                .contains(&current_group)
                .then(|| group_owner(current_group))
        })
        .collect();
    let mut comp_sides: Vec<BTreeSet<(usize, bool)>> = formed
        .iter()
        .map(|formed| {
            formed
                .members
                .iter()
                .filter_map(|active| sides.get(&active.item.id))
                .flatten()
                .copied()
                .collect()
        })
        .collect();
    let mut union_pair = |parents: &mut [usize],
                          comp_owner: &mut [Option<ReleaseGroupKey>],
                          a: usize,
                          b: usize,
                          same_owner_only: bool| {
        let (ra, rb) = (find(parents, a), find(parents, b));
        if ra == rb {
            return;
        }
        let (oa, ob) = (
            comp_owner.get(ra).copied().flatten(),
            comp_owner.get(rb).copied().flatten(),
        );
        if same_owner_only && (oa.is_none() || oa != ob) {
            return;
        }
        if let (Some(g1), Some(g2)) = (oa, ob)
            && g1 != g2
        {
            return;
        }
        let both = comp_sides
            .get(ra)
            .zip(comp_sides.get(rb))
            .is_some_and(|(left, right)| {
                left.iter()
                    .any(|(pair, side)| right.contains(&(*pair, !side)))
            });
        if both {
            return;
        }
        let root = ra.min(rb);
        union(parents, ra, rb);
        if let Some(slot) = comp_owner.get_mut(root) {
            *slot = oa.or(ob);
        }
        let other = comp_sides.get(ra.max(rb)).cloned().unwrap_or_default();
        if let Some(slot) = comp_sides.get_mut(root) {
            slot.extend(other);
        }
    };
    let mut by_mbid: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut families: BTreeMap<&(String, String), Vec<usize>> = BTreeMap::new();
    for (index, (release, formed)) in releases.iter().zip(&formed).enumerate() {
        if chosen(release).is_some() {
            continue;
        }
        if let Some(mbid) = &formed.group_mbid {
            by_mbid.entry(mbid.as_str()).or_default().push(index);
        }
        families.entry(&formed.family).or_default().push(index);
    }
    // Files may give one album's ID to releases with no track in common, which are albums
    // of their own unless a person said what they are.
    let is_said = |of: &Formed<'_>| {
        let mut items = of.members.iter().map(|active| active.item);
        items.any(|item| item.held.contains(&"mb_release_group"))
    };
    let are_one_album = |a: usize, b: usize| {
        formed.get(a).zip(formed.get(b)).is_some_and(|(a, b)| {
            is_said(a) || is_said(b) || !reconcile::are_disjoint(&a.songs, &b.songs)
        })
    };
    for members in by_mbid.values() {
        for same_owner in [true, false] {
            for (at, &a) in members.iter().enumerate() {
                for &b in members.iter().skip(at + 1) {
                    if are_one_album(a, b) {
                        union_pair(&mut parents, &mut comp_owner_group, a, b, same_owner);
                    }
                }
            }
        }
    }
    for family in families.values() {
        for same_owner in [true, false] {
            for (at, &a) in family.iter().enumerate() {
                for &b in family.iter().skip(at + 1) {
                    let (Some(mine), Some(theirs)) = (formed.get(a), formed.get(b)) else {
                        continue;
                    };
                    let both = mine.recordings.intersection(&theirs.recordings).count();
                    let smaller = mine.recordings.len().min(theirs.recordings.len());
                    if smaller > 0 && both * 2 >= smaller {
                        union_pair(&mut parents, &mut comp_owner_group, a, b, same_owner);
                    }
                }
            }
        }
    }
    // Copies that are matched to one album, unless their files name two.
    let mut by_match: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, (release, formed)) in releases.iter().zip(&formed).enumerate() {
        if let Some(album) = formed.matched
            && chosen(release).is_none()
            && formed
                .group_mbid
                .as_deref()
                .is_none_or(|tagged| tagged == album)
        {
            by_match.entry(album).or_default().push(index);
        }
    }
    for members in by_match.values() {
        for same_owner in [true, false] {
            for (at, &a) in members.iter().enumerate() {
                for &b in members.iter().skip(at + 1) {
                    let both = formed.get(a).zip(formed.get(b));
                    if both.is_some_and(|(a, b)| reconcile::are_copies(&a.songs, &b.songs)) {
                        union_pair(&mut parents, &mut comp_owner_group, a, b, same_owner);
                    }
                }
            }
        }
    }
    let mut components: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut fixed: BTreeMap<ReleaseGroupKey, Vec<usize>> = BTreeMap::new();
    for (index, release) in releases.iter().enumerate() {
        match chosen(release) {
            Some(group) => fixed.entry(group).or_default().push(index),
            None => components
                .entry(find(&mut parents, index))
                .or_default()
                .push(index),
        }
    }
    let components: Vec<Vec<usize>> = components.into_values().collect();
    let sides_of = |members: &[usize]| -> BTreeSet<(usize, bool)> {
        members
            .iter()
            .filter_map(|index| comp_sides.get(*index))
            .flatten()
            .copied()
            .collect()
    };
    let fixed_sides: HashMap<ReleaseGroupKey, BTreeSet<(usize, bool)>> = fixed
        .iter()
        .map(|(group, members)| (*group, sides_of(members)))
        .collect();
    let comp_mine: Vec<BTreeSet<(usize, bool)>> = components.iter().map(|m| sides_of(m)).collect();
    let group_conflicts_fixed = |group: ReleaseGroupKey, comp_idx: usize| {
        let Some(mine) = comp_mine.get(comp_idx) else {
            return false;
        };
        fixed_sides.get(&group).is_some_and(|theirs| {
            mine.iter()
                .any(|(pair, side)| theirs.contains(&(*pair, !side)))
        })
    };
    let mut preferred_group_hits: HashSet<(ReleaseGroupKey, usize)> = HashSet::new();
    let group_votes: Vec<ClusterVotes<ReleaseGroupKey>> = components
        .iter()
        .enumerate()
        .map(|(comp_idx, members)| {
            let key = members
                .iter()
                .filter_map(|index| forming.get(*index))
                .map(|release| release.key.as_str())
                .min()
                .unwrap_or("")
                .to_owned();
            let mut live_votes = Vec::new();
            let mut item_members = Vec::new();
            for &index in members {
                let rel_items: Vec<SourceItemKey> = formed
                    .get(index)
                    .map(|f| f.members.iter().map(|a| a.item.id).collect())
                    .unwrap_or_default();
                item_members.extend(&rel_items);
                if let Some(Ref::Row(rel_row)) = releases.get(index).map(|release| release.r)
                    && let Some(existing) = library.releases.get(&rel_row)
                {
                    let group = existing.group;
                    if group_conflicts_fixed(group, comp_idx) {
                        continue;
                    }
                    if library.groups.get(&group).and_then(|g| g.preferred_release) == Some(rel_row)
                    {
                        preferred_group_hits.insert((group, comp_idx));
                    }
                    let native = rel_items.iter().any(|item_id| {
                        group_memory.is_native(
                            group,
                            *item_id,
                            &live_groups_before,
                            &no_group_merges,
                        )
                    });
                    live_votes.push((group, native));
                }
            }
            ClusterVotes {
                key,
                live_votes,
                members: item_members,
            }
        })
        .collect();
    let mut grouped: Vec<(Ref<ReleaseGroupKey>, Vec<usize>)> = Vec::new();
    let mut group_at: HashMap<ReleaseGroupKey, usize> = HashMap::new();
    for (members, row) in components.into_iter().zip(keep_rows(
        &group_votes,
        &live_groups_before,
        &no_group_merges,
        &group_memory,
        &owner_groups,
        &preferred_group_hits,
        |group, comp_idx| !group_conflicts_fixed(group, comp_idx),
    )) {
        match row {
            Some(row) => {
                group_at.insert(row, grouped.len());
                grouped.push((Ref::Row(row), members));
            }
            None => grouped.push((Ref::New(grouped.len()), members)),
        }
    }
    for (row, members) in fixed {
        match group_at.get(&row).and_then(|at| grouped.get_mut(*at)) {
            Some((_, group)) => group.extend(members),
            None => grouped.push((Ref::Row(row), members)),
        }
    }

    // Derive release group successors before projecting group display edits.
    let mut after_group_of_item: HashMap<SourceItemKey, Ref<ReleaseGroupKey>> = HashMap::new();
    for (r, members) in &grouped {
        for &rel_idx in members {
            if let Some(f) = formed.get(rel_idx) {
                for active in &f.members {
                    after_group_of_item.insert(active.item.id, *r);
                }
            }
        }
    }
    after_group_of_item.extend(frozen_items.iter().filter_map(|item| {
        let rel = release_of(item)?;
        Some((item.id, Ref::Row(library.releases.get(&rel)?.group)))
    }));
    let group_successors = derive_successors(
        Kind::ReleaseGroup,
        library.groups.keys().copied(),
        &no_group_merges,
        &before_group_members,
        &after_group_of_item,
        library,
    );
    let group_edits = resolve_edits(Kind::ReleaseGroup, &library.edits, &group_successors);

    let mut groups: Vec<GroupOut> = Vec::new();
    for (at, (r, members)) in grouped.iter().enumerate() {
        let mut ordered: Vec<usize> = members.clone();
        ordered.sort_unstable();
        let files = || {
            ordered
                .iter()
                .filter_map(|index| formed.get(*index))
                .flat_map(|formed| formed.members.iter())
                .map(|active| &active.item.facts)
        };
        let typed = || {
            files()
                .filter(|facts| facts.primary_type.is_some() || !facts.secondary_types.is_empty())
        };
        let primary_type = group_edits
            .get(&(*r, "primary_type"))
            .cloned()
            .or_else(|| pick(files().filter_map(|facts| facts.primary_type.clone())));
        let secondary_types =
            pick(typed().map(|facts| facts.secondary_types.clone())).unwrap_or_default();
        let original = group_edits
            .get(&(*r, "original_date"))
            .cloned()
            .or_else(|| {
                pick(files().filter_map(|facts| {
                    facts
                        .original_date
                        .as_deref()
                        .and_then(parse_date)
                        .map(|(date, _)| date)
                }))
            });
        let earliest = ordered
            .iter()
            .filter_map(|index| releases.get(*index)?.date.clone())
            .min();
        let (first_date, first_year) = dated(original.or(earliest));
        let existing = r.row().and_then(|row| library.groups.get(&row));
        let preferred = existing.and_then(|g| g.preferred_release);
        let presentation = existing.and_then(|g| g.presentation.clone());
        let display_release = ordered
            .iter()
            .find(|index| {
                preferred.is_some()
                    && releases.get(**index).map(|release| release.r) == preferred.map(Ref::Row)
            })
            .or_else(|| {
                ordered.iter().min_by_key(|index| {
                    let formed = formed.get(**index);
                    let date = releases
                        .get(**index)
                        .and_then(|release| release.date.clone());
                    (
                        !formed.is_some_and(|formed| formed.lossless),
                        std::cmp::Reverse(formed.map_or(0, |formed| formed.tracks)),
                        date.is_none(),
                        date,
                        formed.map_or(usize::MAX, |formed| formed.first),
                    )
                })
            })
            .copied();
        for index in members {
            if let Some(release) = releases.get_mut(*index) {
                release.group = at;
            }
        }
        groups.push(GroupOut {
            r: *r,
            display_release,
            presentation,
            primary_type,
            secondary_types,
            first_date,
            first_year,
        });
    }

    let named: HashSet<usize> = releases
        .iter()
        .zip(&formed)
        .filter(|(_, formed)| formed.claimed.is_none())
        .map(|(release, _)| release.group)
        .collect();
    for (release, formed) in releases.iter_mut().zip(&formed) {
        if let Some(claimed) = &formed.claimed
            && named.contains(&release.group)
        {
            release.credit = credit_of(claimed);
        }
    }

    let mut successors: Vec<Successor> = new
        .into_iter()
        .map(|(from, to)| Successor {
            kind: Kind::Artist,
            entity: from.map(EntityKey::from),
            successor: to.map(EntityKey::from),
        })
        .collect();
    push_successors(&mut successors, Kind::Artist, artist_successors);
    push_successors(&mut successors, Kind::Recording, rec_successors);
    push_successors(&mut successors, Kind::ReleaseGroup, group_successors);
    push_successors(&mut successors, Kind::Release, release_successors);
    push_successors(&mut successors, Kind::TrackAppearance, track_successors);
    successors.sort();

    let placed: HashMap<usize, &Active<'_>> =
        actives.iter().map(|active| (active.seq, active)).collect();
    let mut items = Vec::with_capacity(library.items.len());
    for (seq, (item, bound)) in library.items.iter().zip(folded.items).enumerate() {
        let current = item.current;
        let (recording, appearance) = match placed.get(&seq) {
            Some(active) => {
                let appearance = active
                    .appearance
                    .and_then(|at| appearance_rows.get(at))
                    .map(|(r, _)| *r);
                (Some(active.assign), appearance)
            }
            None => (
                current.map(|current| Ref::Row(current.recording)),
                current.and_then(|current| current.appearance).map(Ref::Row),
            ),
        };
        let review_changed = match (&bound.decision, current) {
            (Some(decision), Some(current)) => {
                decision.needs_review != current.needs_review
                    || decision.evidence.across_albums != current.across_albums
            }
            _ => false,
        };
        let changed = !bound.frozen
            && (bound.rec_changed
                || review_changed
                || appearance != current.and_then(|current| current.appearance).map(Ref::Row));
        let mut decision = bound.decision;
        if let (Some(decision), Some(rec)) = (decision.as_mut(), bound.withheld)
            && let Some(withheld) = decision.evidence.withheld.as_mut()
        {
            withheld.recording = recordings.get(rec).map(|out| out.r);
        }
        items.push(ItemOut {
            item: item.id,
            recording,
            appearance,
            decision,
            changed,
        });
    }
    Resolution {
        items,
        artists,
        credits,
        recordings,
        groups,
        releases,
        appearances,
        successors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROW: ReleaseGroupKey = ReleaseGroupKey::from_raw(1);

    /// Which of these clusters keeps a row that they share, made for the files 1
    /// and 2. Each is its key, how many votes it has for the row, and its files.
    fn keeper(clusters: &[(&str, usize, &[i64])]) -> Option<String> {
        let files = |files: &[i64]| -> Vec<SourceItemKey> {
            files.iter().copied().map(SourceItemKey::from_raw).collect()
        };
        let mut library = Library::default();
        let founded = (Kind::ReleaseGroup, ROW.into());
        library.origin_memory.insert(founded, files(&[1, 2]));
        let clusters = clusters.iter().map(|(key, votes, members)| ClusterVotes {
            key: (*key).to_owned(),
            live_votes: vec![(ROW, true); *votes],
            members: files(members),
        });
        let clusters: Vec<_> = clusters.collect();
        let kept = keep_rows(
            &clusters,
            &HashSet::from([ROW]),
            &HashMap::new(),
            &MemoryIndex::new(&library, Kind::ReleaseGroup),
            &HashSet::new(),
            &HashSet::new(),
            |_, _| true,
        );
        let mut kept = clusters
            .into_iter()
            .zip(kept)
            .filter(|(_, row)| row.is_some());
        let keeper = kept.next().map(|(cluster, _)| cluster.key);
        assert!(kept.next().is_none(), "one row goes to one cluster");
        keeper
    }

    /// Asks in both orders of the clusters and of the first one's files.
    fn keeps(one: (&str, usize, &[i64]), other: (&str, usize, &[i64])) -> String {
        let mut turned = one.2.to_vec();
        turned.reverse();
        let kept = keeper(&[one, other]).unwrap();
        assert_eq!(keeper(&[other, (one.0, one.1, &turned)]).unwrap(), kept);
        kept
    }

    #[test]
    fn tie_leaves_the_row_with_the_files_it_was_made_for() {
        assert_eq!(keeps(("z", 1, &[1, 2]), ("a", 1, &[3, 4, 5])), "z");
        assert_eq!(keeps(("z", 1, &[1, 2, 3]), ("a", 1, &[4])), "z");
    }

    #[test]
    fn more_votes_outweigh_the_files_a_row_was_made_for() {
        assert_eq!(keeps(("z", 1, &[1, 2]), ("a", 2, &[3, 4])), "a");
    }

    #[test]
    fn tie_with_as_many_founding_files_goes_by_the_key() {
        assert_eq!(keeps(("z", 1, &[1, 3]), ("a", 1, &[2, 4])), "a");
        assert_eq!(keeps(("z", 1, &[3]), ("a", 1, &[4])), "a");
    }
}
