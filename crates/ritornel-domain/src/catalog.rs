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
///
/// 1: a name with no ID written as one artist's sort name is that artist.
/// 2: a disc marker before an album title's bracketed notes is a disc.
/// 3: an album none of whose files names an artist is shown as Unknown
///    Artist's, not Various Artists', and is formed and grouped as before.
/// 4: a track appearance several files share shows what they claim in
///    first-seen order, whichever of them held it before.
/// 5: the tag values answers put on files are read above the files' own,
///    and a join they give passes the guard on releases that carry input.
/// 6: release display ties follow first-seen order after grouping, and
///    retired files supply no evidence for disc inference.
pub const CATALOG_VERSION: i64 = 6;

use crate::extract::{Facts, parse_date};
use crate::key::{
    ArtistIdKey, AudioAssetKey, CreditKey, DecisionKey, EntityKey, ImageKey, Key, KeyTag,
    RecordingKey, ReleaseGroupKey, ReleaseKey, SourceItemKey, TrackKey,
};
use crate::library::{
    AppearanceOut, ArtistKeyKind, ArtistOut, CreditOut, GroupOut, Item, ItemOut, Kind, Library,
    MetadataEdit, RecordingOut, Ref, ReleaseOut, Resolution, Successor, follow_merge,
};
use crate::normalize::{NORMALIZER_VERSION, core, normalize, normalize_by};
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
        && facts.album_artist_mbids.is_empty()
}

/// The most common of some values, and among equals the one seen first.
/// The values come in first-seen order of their items.
fn pick<T: Clone + Eq + Hash>(values: impl IntoIterator<Item = T>) -> Option<T> {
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

fn title_of(facts: &Facts) -> Option<String> {
    facts.title.clone().or_else(|| facts.title_inferred.clone())
}

fn dormant_track_credit_spec(facts: &Facts) -> Option<CreditSpec> {
    credit(
        &facts.artist,
        &facts.artists,
        &facts.artist_mbids,
        facts.artist_sort.as_ref(),
    )
}

fn dormant_release_credit_spec(facts: &Facts) -> Option<CreditSpec> {
    facts.album.as_ref()?;
    let aa_mbids = if facts.album_artist_mbids.is_empty() && facts.album_artist == facts.artist {
        &facts.artist_mbids
    } else {
        &facts.album_artist_mbids
    };
    credit(
        &facts.album_artist,
        &[],
        aa_mbids,
        facts.album_artist_sort.as_ref(),
    )
    .or_else(|| {
        if names_no_artist(facts) {
            credit(&[UNKNOWN.to_owned()], &[], &[], None)
        } else if !facts.artist.is_empty() && facts.artists.is_empty() {
            credit(
                &facts.artist,
                &[],
                &facts.artist_mbids,
                facts.artist_sort.as_ref(),
            )
        } else {
            let name = facts
                .artist_text()
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| VARIOUS.to_owned());
            credit(&[name], &[], &[], None)
        }
    })
}

/// A credit as the tags give it, before its artists are rows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CreditSpec {
    text: String,
    names: Vec<(ArtistKey, String, String)>,
    sort: Option<String>,
}

/// The credit a tag's values and its MusicBrainz IDs make. Artist strings
/// are not parsed: one string is one artist, a multi-valued tag gives one
/// artist per value, and with IDs each ID is one artist.
fn credit(
    values: &[String],
    list: &[String],
    mbids: &[String],
    sort: Option<&String>,
) -> Option<CreditSpec> {
    let text = match values {
        [] => return None,
        [one] => one.clone(),
        several => several.join(", "),
    };
    let named: Option<&[String]> = if mbids.is_empty() {
        None
    } else if list.len() == mbids.len() {
        Some(list)
    } else if values.len() == mbids.len() {
        Some(values)
    } else {
        None
    };
    let names: Vec<(ArtistKey, String, String)> = match named {
        Some(names) => {
            let mut rest = text.as_str();
            let mut joins: Vec<String> = Vec::new();
            let mut found = values.len() == 1;
            for (index, name) in names.iter().enumerate() {
                match rest.find(name.as_str()) {
                    Some(at) if found && (index > 0 || at == 0) => {
                        if index > 0 {
                            joins.push(rest.get(..at).unwrap_or("").to_owned());
                        }
                        rest = rest.get(at + name.len()..).unwrap_or("");
                    }
                    _ => found = false,
                }
            }
            if found && !rest.is_empty() {
                found = false;
            }
            names
                .iter()
                .zip(mbids)
                .enumerate()
                .map(|(index, (name, mbid))| {
                    let join = if index + 1 == names.len() {
                        String::new()
                    } else if found {
                        joins.get(index).cloned().unwrap_or_default()
                    } else {
                        ", ".to_owned()
                    };
                    (ArtistKey::Mbid(mbid.clone()), name.clone(), join)
                })
                .collect()
        }
        None => values
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let join = if index + 1 == values.len() { "" } else { ", " };
                (
                    ArtistKey::Name(normalize(name)),
                    name.clone(),
                    join.to_owned(),
                )
            })
            .collect(),
    };
    let text = if named.is_some() && values.len() != 1 {
        names
            .iter()
            .map(|(_, name, join)| format!("{name}{join}"))
            .collect()
    } else {
        text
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
        resolve: impl Fn(Key<T>) -> Option<Key<T>>,
    ) -> Option<Key<T>> {
        let mut candidates: BTreeMap<Key<T>, (bool, i64, bool)> = BTreeMap::new();
        for &(row, rev) in self.emptied_by_item.get(&item).into_iter().flatten() {
            if let Some(target) = resolve(row) {
                let entry = candidates.entry(target).or_insert((true, rev, false));
                entry.0 = true;
                entry.1 = entry.1.max(rev);
            }
        }
        for &row in self.origin_by_item.get(&item).into_iter().flatten() {
            if let Some(target) = resolve(row) {
                candidates.entry(target).or_insert((false, 0, true)).2 = true;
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
/// members ahead of guests from emptied rows), then currently-empty rows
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
            let rank = KeepRank {
                live: true,
                owner: owner_rows.contains(&row),
                has_native,
                primary_votes: if has_native { native } else { total },
                secondary_votes: total,
                preferred: preferred.contains(&(row, index)),
                origin_votes: 0,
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
        entity: entity.into(),
        successor: match successor {
            Ref::Row(key) => Ref::Row(key.into()),
            Ref::New(index) => Ref::New(index),
        },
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

/// The album artist credit of each item that has an album: its album
/// artist tag, or else the artist its folder's files of that album share,
/// or else various.
fn release_credits(items: &[&Item]) -> Vec<Option<CreditSpec>> {
    let mut shared: HashMap<(&str, String), Option<String>> = HashMap::new();
    for item in items {
        let facts = &item.facts;
        if let (Some(album), true) = (&facts.album, facts.album_artist.is_empty()) {
            let artist = facts.artist_text().unwrap_or_default();
            shared
                .entry((item.folder.as_str(), normalize(album)))
                .and_modify(|one| {
                    if one
                        .as_ref()
                        .is_some_and(|one| normalize(one) != normalize(&artist))
                    {
                        *one = None;
                    }
                })
                .or_insert(Some(artist));
        }
    }
    items
        .iter()
        .map(|item| {
            let facts = &item.facts;
            let album = facts.album.as_ref()?;
            credit(
                &facts.album_artist,
                &[],
                &facts.album_artist_mbids,
                facts.album_artist_sort.as_ref(),
            )
            .or_else(|| {
                let artist = shared
                    .get(&(item.folder.as_str(), normalize(album)))
                    .cloned()
                    .flatten()
                    .filter(|artist| !artist.is_empty())
                    .unwrap_or_else(|| VARIOUS.to_owned());
                credit(&[artist], &[], &[], None)
            })
        })
        .collect()
}

/// Forms releases from items and their album artist credits: a release
/// MBID picks the release, and otherwise album artist and album title do,
/// split by folder where two folders claim the same disc and track. A
/// release MBID an answer gave is split so too, so two copies of one
/// edition said yes to stay two. Gives each release's key and the indexes of
/// its members. An item with no album is on none.
fn form_releases(items: &[(usize, &Item, Option<&CreditSpec>)]) -> Vec<(String, Vec<usize>)> {
    let mut keyed: BTreeMap<String, Vec<(usize, &Item)>> = BTreeMap::new();
    for (index, item, spec) in items {
        let facts: &Facts = &item.facts;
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
    let mut formed = Vec::new();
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

/// The release each item's claims put it on, as the catalog forms releases
/// for files the resolver places, by the source item's key. The resolver
/// reads it to tell two tracks of one release apart before anything is
/// bound. An item with no album, or no audio, is on none.
pub(crate) fn release_keys(library: &Library) -> HashMap<SourceItemKey, String> {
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
    for (key, members) in form_releases(&listed) {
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
/// resolved, it reports no change: that is what `re-resolve --dry-run`
/// checks.
/// Resolves bound items, artists, credits, recordings, release groups,
/// releases, appearances, and successors from durable state.
pub fn resolve(library: &Library, policy: &Policy) -> Resolution {
    resolve_with_mode(library, policy, false)
}

/// Like [`resolve`], with `rebuild_derived = true` when reconstructing empty
/// derived catalog tables from durable evidence only.
pub fn resolve_with_mode(library: &Library, policy: &Policy, rebuild_derived: bool) -> Resolution {
    let implied = crate::discs::apply(library, policy);
    let library = implied.as_ref().unwrap_or(library);
    let folded = fold(library, policy);

    let rec_canon = |row: RecordingKey| follow_merge(&library.recording_merges, row);
    let track_canon = |row: TrackKey| follow_merge(&library.track_merges, row);
    let release_canon = |row: ReleaseKey| follow_merge(&library.release_merges, row);
    let artist_canon = |row: ArtistIdKey| follow_merge(&library.artist_merges, row);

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
        if let Some(app) = current.appearance {
            before_track_members.entry(app).or_default().push(item.id);
            if let Some((_, Some(rel))) = library.appearances.get(&app) {
                let rel_c = release_canon(*rel);
                before_release_members
                    .entry(rel_c)
                    .or_default()
                    .push(item.id);
                if let Some(existing) = library.releases.get(&rel_c) {
                    before_group_members
                        .entry(existing.group)
                        .or_default()
                        .push(item.id);
                }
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
            track_credit: credit(
                &facts.artist,
                &facts.artists,
                &facts.artist_mbids,
                facts.artist_sort.as_ref(),
            ),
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
    let unpinned: Vec<(usize, &Item, Option<&CreditSpec>)> = actives
        .iter()
        .enumerate()
        .filter(|(_, active)| !active.pinned)
        .map(|(index, active)| (index, active.item, active.release_credit.as_ref()))
        .collect();
    let mut forming: Vec<Forming> = form_releases(&unpinned)
        .into_iter()
        .map(|(key, members)| Forming {
            key,
            members,
            r: Ref::New(0),
        })
        .collect();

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
    let release_memory: MemoryIndex<ReleaseKey> = MemoryIndex::new(library, Kind::Release);

    let release_of = |item: &Item| -> Option<ReleaseKey> {
        let appearance = item.current.and_then(|current| current.appearance)?;
        if let Some((_, release)) = library.appearances.get(&appearance) {
            return (*release).map(release_canon);
        }
        rebuild_derived.then(|| {
            release_memory.best_remembered(item.id, &owner_releases, |row| Some(release_canon(row)))
        })?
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

    let live_releases_before: HashSet<ReleaseKey> =
        before_release_members.keys().copied().collect();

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
        if let Some(&first_owner) = (distinct_owners.len() > 1)
            .then(|| distinct_owners.iter().next())
            .flatten()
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
    for (release, row) in forming.iter_mut().zip(keep_rows(
        &release_votes,
        &live_releases_before,
        &library.release_merges,
        &release_memory,
        &owner_releases,
        &no_preferred_rel,
        |_, _| true,
    )) {
        release.r = row.map_or(Ref::New(usize::MAX), Ref::Row);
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
        if release.r == Ref::New(usize::MAX) {
            release.r = Ref::New(index);
        }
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
            let fits = |row: &TrackKey| match library.appearances.get(row) {
                Some((recording, release)) => {
                    let release = release.map(release_canon).map(Ref::Row);
                    Ref::Row(*recording) == active.assign && release == wanted_release
                }
                // Durable-only rebuild: placement holds the settled track appearance.
                None => {
                    rebuild_derived
                        && active.item.current.is_some_and(|c| {
                            c.appearance == Some(*row)
                                && Ref::Row(rec_canon(c.recording)) == active.assign
                        })
                }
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
                            (track_canon(row) == row && fits(&row)).then_some(row)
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

    // Artists: each MusicBrainz ID is one, and a name with no ID is the
    // artist of that exact normalised name.
    let mut artist_successors: HashMap<ArtistIdKey, Ref<ArtistIdKey>> = HashMap::new();
    for &src in library.artist_merges.keys() {
        let dst = artist_canon(src);
        if dst != src {
            artist_successors.insert(src, Ref::Row(dst));
        }
    }
    let artist_edits = resolve_edits(Kind::Artist, &library.edits, &artist_successors);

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
    let ArtistKeyMaps {
        mbid_owner,
        name_owner_current,
        mut old_name_owners,
        ..
    } = index_artist_keys(library);

    let mut protected_owners: HashMap<&ArtistKey, ArtistIdKey> = HashMap::new();
    for (key, entry) in &seen {
        let ArtistKey::Name(name) = key else {
            continue;
        };
        if let Some(&row) = name_owner_current.get(name.as_str()) {
            protected_owners.insert(key, row);
            continue;
        }
        if !old_name_owners.is_empty() {
            'outer: for (&ver, map) in &old_name_owners {
                for spelling in &entry.names {
                    if let Some(old) = normalize_by(ver, spelling)
                        && let Some(rows) = map.get(old.as_str())
                        && let Some(&row) = rows.front()
                    {
                        protected_owners.insert(key, row);
                        break 'outer;
                    }
                }
            }
        }
    }
    let protected_owner =
        |key: &ArtistKey| -> Option<ArtistIdKey> { protected_owners.get(key).copied() };

    let mut under: HashMap<String, Vec<(usize, &str)>> = HashMap::new();
    for (key, entry) in &seen {
        if let ArtistKey::Mbid(mbid) = key {
            let names: HashSet<String> = entry.names.iter().map(|name| normalize(name)).collect();
            for name in names {
                under
                    .entry(name)
                    .or_default()
                    .push((entry.names.len(), mbid.as_str()));
            }
        }
    }
    let credited_under = |key: &ArtistKey| -> Option<ArtistKey> {
        if let ArtistKey::Name(name) = key
            && let Some(ids) = under.get(name)
            && let Some((_, mbid)) = ids.iter().max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(a.1)))
        {
            if let Some(protected) = protected_owner(key)
                && mbid_owner.get(*mbid) != Some(&protected)
            {
                return None;
            }
            return Some(ArtistKey::Mbid((*mbid).to_owned()));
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
        if protected_owner(key).is_some()
            || !on_tracks.contains(key)
            || seen.get(key).is_some_and(|entry| !entry.sorts.is_empty())
        {
            return None;
        }
        match sorted_as.get(name)?.iter().collect::<Vec<_>>().as_slice() {
            [one] => Some((*one).clone()),
            _ => None,
        }
    };
    let stands_for = |key: &ArtistKey| -> ArtistKey {
        credited_under(key)
            .or_else(|| by_sort(key))
            .unwrap_or_else(|| key.clone())
    };
    let mut merged_artists: HashMap<ArtistKey, Seen> = HashMap::new();
    let mut ordered: Vec<(&ArtistKey, &Seen)> = seen.iter().collect();
    ordered.sort_by(|a, b| a.1.first.cmp(&b.1.first).then(a.0.cmp(b.0)));
    for (key, entry) in ordered {
        let merged = merged_artists
            .entry(stands_for(key))
            .or_insert_with(|| Seen {
                names: Vec::new(),
                sorts: Vec::new(),
                first: entry.first,
            });
        merged.first = merged.first.min(entry.first);
        let sort_written = credited_under(key).is_none() && by_sort(key).is_some();
        if matches!(key, ArtistKey::Mbid(_)) {
            merged.names.splice(0..0, entry.names.iter().cloned());
        } else if !sort_written {
            merged.names.extend(entry.names.iter().cloned());
        }
        merged.sorts.extend(entry.sorts.iter().cloned());
    }
    let mut artist_keys: Vec<(&ArtistKey, &Seen)> = merged_artists.iter().collect();
    artist_keys.sort_by(|a, b| a.1.first.cmp(&b.1.first).then(a.0.cmp(b.0)));

    let mut migrated: HashMap<&ArtistKey, ArtistIdKey> = HashMap::new();
    if !old_name_owners.is_empty() {
        let unnamed: Vec<(&ArtistKey, &Seen)> = artist_keys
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

    let mut artists: Vec<ArtistOut> = Vec::new();
    let mut artist_index: HashMap<ArtistKey, usize> = HashMap::new();
    let mut row_to_index: HashMap<ArtistIdKey, usize> = HashMap::new();
    let mut redirected_claims: BTreeMap<ArtistIdKey, (Vec<String>, Vec<String>)> = BTreeMap::new();
    for (key, entry) in artist_keys {
        let Some(name) = pick(entry.names.iter().cloned()) else {
            continue;
        };
        let match_name = match key {
            ArtistKey::Name(own) => own.clone(),
            ArtistKey::Mbid(_) => normalize(&name),
        };
        let (row, mbid, durable_key) = match key {
            ArtistKey::Mbid(mbid) => (
                mbid_owner.get(mbid.as_str()).copied(),
                Some(mbid.clone()),
                (ArtistKeyKind::Mbid, mbid.clone()),
            ),
            ArtistKey::Name(own) => {
                let row = name_owner_current
                    .get(own.as_str())
                    .copied()
                    .or_else(|| migrated.get(key).copied());
                (row, None, (ArtistKeyKind::Name, own.clone()))
            }
        };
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
        let r = row.map_or(Ref::New(artists.len()), Ref::Row);
        let name = artist_edits.get(&(r, "name")).cloned().unwrap_or(name);
        let at = artists.len();
        artist_index.insert(key.clone(), at);
        if let Some(row_id) = row {
            row_to_index.insert(row_id, at);
        }
        artists.push(ArtistOut {
            r,
            sort_name: pick(entry.sorts.iter().cloned()).unwrap_or_else(|| name.clone()),
            name,
            match_name,
            mbid,
            key: Some(durable_key),
        });
    }
    for (canon, (names, sorts)) in redirected_claims {
        if row_to_index.contains_key(&canon) {
            continue;
        }
        let r = Ref::Row(canon);
        let Some(name) = artist_edits
            .get(&(r, "name"))
            .cloned()
            .or_else(|| pick(names))
        else {
            continue;
        };
        let sort_name = pick(sorts).unwrap_or_else(|| name.clone());
        let match_name = normalize(&name);
        artists.push(ArtistOut {
            r,
            name,
            sort_name,
            match_name,
            mbid: None,
            key: None,
        });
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
        let spec = pick(
            members
                .iter()
                .filter_map(|active| active.release_credit.clone()),
        );
        let shown = pick(
            members
                .iter()
                .filter_map(|active| active.shown_credit.clone()),
        );
        let title = release_edits
            .get(&(release.r, "album"))
            .cloned()
            .or_else(|| {
                pick(
                    members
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
        formed.push(Formed {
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
    let chosen = |release: &ReleaseOut| match release.r {
        Ref::Row(row) => library
            .releases
            .get(&row)
            .and_then(|release| release.chosen_group),
        Ref::New(_) => None,
    };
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
            let Ref::Row(row) = release.r else {
                return None;
            };
            let existing = library.releases.get(&row)?;
            let current_group = existing.group;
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
    let comp_sides: std::cell::RefCell<Vec<BTreeSet<(usize, bool)>>> = std::cell::RefCell::new(
        formed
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
            .collect(),
    );
    let safe_union =
        |parents: &mut [usize], comp_owner: &mut [Option<ReleaseGroupKey>], a: usize, b: usize| {
            let (ra, rb) = (find(parents, a), find(parents, b));
            if ra == rb {
                return;
            }
            let (oa, ob) = (
                comp_owner.get(ra).copied().flatten(),
                comp_owner.get(rb).copied().flatten(),
            );
            if let (Some(g1), Some(g2)) = (oa, ob)
                && g1 != g2
            {
                return;
            }
            let mut comp_sides = comp_sides.borrow_mut();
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
    let union_pair = |parents: &mut [usize],
                      comp_owner: &mut [Option<ReleaseGroupKey>],
                      a: usize,
                      b: usize,
                      same_owner_only: bool| {
        if same_owner_only {
            let oa = comp_owner.get(find(parents, a)).copied().flatten();
            let ob = comp_owner.get(find(parents, b)).copied().flatten();
            if oa.is_none() || oa != ob {
                return;
            }
        }
        safe_union(parents, comp_owner, a, b);
    };
    for members in by_mbid.values() {
        for same_owner in [true, false] {
            for (at, &a) in members.iter().enumerate() {
                for &b in members.iter().skip(at + 1) {
                    union_pair(&mut parents, &mut comp_owner_group, a, b, same_owner);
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
        let comp_sides = comp_sides.borrow();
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
        let preferred = match r {
            Ref::Row(row) => library.groups.get(row).and_then(|g| g.preferred_release),
            Ref::New(_) => None,
        };
        let presentation = match r {
            Ref::Row(row) => library.groups.get(row).and_then(|g| g.presentation.clone()),
            Ref::New(_) => None,
        };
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

    let mut successors: Vec<Successor> = Vec::new();
    push_successors(&mut successors, Kind::Artist, artist_successors);
    push_successors(&mut successors, Kind::Recording, rec_successors);
    push_successors(&mut successors, Kind::ReleaseGroup, group_successors);
    push_successors(&mut successors, Kind::Release, release_successors);
    push_successors(&mut successors, Kind::TrackAppearance, track_successors);
    successors.sort();

    let mut placed: HashMap<usize, &Active<'_>> = HashMap::new();
    for active in &actives {
        placed.insert(active.seq, active);
    }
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
                    || decision.evidence.across_albums.is_some() != current.across_albums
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
            pinned: bound.pinned,
            blocked: bound.blocked,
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

struct ArtistKeyMaps<'a> {
    mbid_owner: HashMap<&'a str, ArtistIdKey>,
    name_owner_current: HashMap<&'a str, ArtistIdKey>,
    old_name_owners: BTreeMap<i64, HashMap<&'a str, VecDeque<ArtistIdKey>>>,
    artist_name_keys: HashMap<ArtistIdKey, Vec<&'a str>>,
}

fn index_artist_keys(library: &Library) -> ArtistKeyMaps<'_> {
    let mut maps = ArtistKeyMaps {
        mbid_owner: HashMap::new(),
        name_owner_current: HashMap::new(),
        old_name_owners: BTreeMap::new(),
        artist_name_keys: HashMap::new(),
    };
    for entry in &library.artist_keys {
        match entry.kind {
            ArtistKeyKind::Mbid => {
                maps.mbid_owner
                    .entry(entry.value.as_str())
                    .or_insert(entry.artist);
            }
            ArtistKeyKind::Name => {
                maps.artist_name_keys
                    .entry(entry.artist)
                    .or_default()
                    .push(entry.value.as_str());
                let stale = entry
                    .normalizer_version
                    .filter(|&version| version != NORMALIZER_VERSION)
                    .or(library.artist_keys_by);
                match stale {
                    Some(version) => maps
                        .old_name_owners
                        .entry(version)
                        .or_default()
                        .entry(entry.value.as_str())
                        .or_default()
                        .push_back(entry.artist),
                    None => {
                        maps.name_owner_current
                            .entry(entry.value.as_str())
                            .or_insert(entry.artist);
                    }
                }
            }
        }
    }
    maps
}

fn unique_copy<T: Copy>(set: &HashSet<T>) -> Option<T> {
    (set.len() == 1)
        .then(|| set.iter().next().copied())
        .flatten()
}

/// Picks the winning slice index in `revision_revs` (`rev` per candidate revision)
/// for a dormant entity snapshot, preferring the latest revision before `emptied_rev`
/// so intervening tag corrections survive, then falling back to `origin_rev` and
/// `current_idx`.
pub fn pick_dormant_revision(
    revision_revs: &[i64],
    origin_rev: Option<i64>,
    emptied_rev: Option<i64>,
    retired: bool,
    current_idx: Option<usize>,
) -> Option<usize> {
    let mut order: Vec<usize> = (0..revision_revs.len()).collect();
    order.sort_by_key(|&i| {
        std::cmp::Reverse((
            revision_revs.get(i).copied().unwrap_or(0),
            std::cmp::Reverse(i),
        ))
    });
    if let Some(erev) = emptied_rev {
        let mut prior = order
            .iter()
            .copied()
            .filter(|&i| revision_revs.get(i).is_some_and(|&r| r < erev));
        if let Some(idx) = prior.nth(usize::from(!retired)) {
            return Some(idx);
        }
    }
    if let Some(orev) = origin_rev
        && let Some(idx) = order
            .into_iter()
            .find(|&i| revision_revs.get(i).is_some_and(|&r| r <= orev))
    {
        return Some(idx);
    }
    current_idx
}

/// Durable item snapshot associated with a dormant catalog entity.
#[derive(Debug, Clone)]
pub struct DormantItemEvidence {
    pub source_item: SourceItemKey,
    pub audio: Option<AudioAssetKey>,
    pub facts: Facts,
    pub cover: Option<ImageKey>,
    pub first_seen_at_ms: i64,
    pub paired_recording: Option<RecordingKey>,
    pub paired_release: Option<ReleaseKey>,
    pub paired_group: Option<ReleaseGroupKey>,
    pub emptied_rev: Option<i64>,
}

/// Unprojected dormant/merged entities loaded from durable store state.
#[derive(Debug, Clone, Default)]
pub struct DormantEvidence {
    pub live_artists: Vec<ArtistIdKey>,
    pub live_credits: Vec<CreditKey>,
    pub artists: Vec<ArtistIdKey>,
    pub recordings: Vec<(RecordingKey, Option<DormantItemEvidence>)>,
    pub releases: Vec<(ReleaseKey, Option<DormantItemEvidence>)>,
    pub release_groups: Vec<ReleaseGroupKey>,
    pub tracks: Vec<(TrackKey, Vec<RecordingKey>, Option<DormantItemEvidence>)>,
    pub recording_merges: HashMap<RecordingKey, (RecordingKey, i64)>,
}

/// A newly synthesized `artist_credit` row for dormant catalog entities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DormantCreditOut {
    pub text: String,
    pub names: Vec<(ArtistIdKey, String, String)>,
}

/// Display fields for a dormant or merged `artist` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DormantArtistUpdate {
    pub id: ArtistIdKey,
    pub name: String,
    pub sort_name: String,
    pub match_name: String,
}

/// Display fields for a dormant or merged `recording` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DormantRecordingUpdate {
    pub id: RecordingKey,
    pub title: Option<String>,
    pub credit: Option<Ref<CreditKey>>,
}

/// Reconstructed dormant or merged `release` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DormantReleaseOut {
    pub id: ReleaseKey,
    pub group: ReleaseGroupKey,
    pub title: Option<String>,
    pub credit: Option<Ref<CreditKey>>,
    pub date: Option<String>,
    pub year: Option<i64>,
    pub image: Option<ImageKey>,
}

/// Display fields for a dormant `release_group` row that holds a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DormantGroupUpdate {
    pub id: ReleaseGroupKey,
    pub primary_type: Option<String>,
    pub secondary_types: Vec<String>,
    pub first_date: Option<String>,
    pub first_year: Option<i64>,
    pub display_release: ReleaseKey,
    pub presentation: Option<String>,
}

/// Reconstructed dormant `track` row preserving original `recording_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DormantTrackOut {
    pub id: TrackKey,
    pub recording: RecordingKey,
    pub release: Option<ReleaseKey>,
    pub title: Option<String>,
    pub credit: Option<Ref<CreditKey>>,
    pub disc: Option<i64>,
    pub track: Option<i64>,
    pub duration_ms: Option<i64>,
    pub added_at_ms: Option<i64>,
}

/// Domain resolution of dormant/retired/merged catalog rows during offline restore.
#[derive(Debug, Clone, Default)]
pub struct DormantResolution {
    pub new_credits: Vec<DormantCreditOut>,
    pub artists: Vec<DormantArtistUpdate>,
    pub recordings: Vec<DormantRecordingUpdate>,
    pub releases: Vec<DormantReleaseOut>,
    pub groups: Vec<DormantGroupUpdate>,
    pub tracks: Vec<DormantTrackOut>,
}

/// Resolves dormant/retired/merged entities from durable library evidence and the
/// live `Resolution`, failing closed when a required parent or pinned recording
/// cannot be proved consistently.
pub fn resolve_dormant(
    library: &Library,
    live: &Resolution,
    evidence: &DormantEvidence,
) -> Result<DormantResolution, &'static str> {
    if evidence.artists.is_empty()
        && evidence.recordings.is_empty()
        && evidence.releases.is_empty()
        && evidence.release_groups.is_empty()
        && evidence.tracks.is_empty()
    {
        return Ok(DormantResolution::default());
    }

    let artist_canon = |row: ArtistIdKey| follow_merge(&library.artist_merges, row);
    let release_canon = |row: ReleaseKey| follow_merge(&library.release_merges, row);
    let artist_edits = resolve_edits(Kind::Artist, &library.edits, &HashMap::new());
    let rec_edits = resolve_edits(Kind::Recording, &library.edits, &HashMap::new());
    let group_edits = resolve_edits(Kind::ReleaseGroup, &library.edits, &HashMap::new());
    let rel_edits = resolve_edits(Kind::Release, &library.edits, &HashMap::new());
    let track_edits = resolve_edits(Kind::TrackAppearance, &library.edits, &HashMap::new());

    let keys = index_artist_keys(library);
    let mut mbid_by_norm_name: HashMap<&str, Vec<ArtistIdKey>> = HashMap::new();
    for artist in &live.artists {
        if let Ref::Row(aid) = artist.r
            && artist.mbid.is_some()
        {
            mbid_by_norm_name
                .entry(artist.match_name.as_str())
                .or_default()
                .push(aid);
        }
    }
    let mut origin_artists_by_item: HashMap<SourceItemKey, Vec<ArtistIdKey>> = HashMap::new();
    for ((k, ent), items) in &library.origin_memory {
        if *k == Kind::Artist {
            let aid = ArtistIdKey::from_raw(ent.raw());
            for &it in items {
                origin_artists_by_item.entry(it).or_default().push(aid);
            }
        }
    }

    let resolve_artist =
        |key: &ArtistKey, raw_name: &str, origin_item: Option<SourceItemKey>| match key {
            ArtistKey::Mbid(mbid) => keys.mbid_owner.get(mbid.as_str()).copied(),
            ArtistKey::Name(norm) => {
                if let Some(it) = origin_item
                    && let Some(origin_aids) = origin_artists_by_item.get(&it)
                    && let Some(found) = origin_aids.iter().copied().find(|aid| {
                        keys.artist_name_keys
                            .get(aid)
                            .is_some_and(|vals| vals.iter().any(|&v| v == norm))
                    })
                {
                    return Some(found);
                }
                if let Some(&aid) = keys.name_owner_current.get(norm.as_str()) {
                    return Some(aid);
                }
                for (&ver, map) in &keys.old_name_owners {
                    if let Some(old) = normalize_by(ver, raw_name)
                        && let Some(&aid) = map.get(old.as_str()).and_then(VecDeque::front)
                    {
                        return Some(aid);
                    }
                }
                mbid_by_norm_name
                    .get(norm.as_str())
                    .filter(|mids| mids.len() == 1)
                    .and_then(|mids| mids.first().copied())
            }
        };

    let mut out = DormantResolution::default();
    let dormant_artist_set: HashSet<ArtistIdKey> = evidence.artists.iter().copied().collect();
    let mut resolved_artists: HashMap<ArtistIdKey, DormantArtistUpdate> = HashMap::new();
    let mut touch_artist = |aid: ArtistIdKey, raw_name: &str, sort: Option<&String>| {
        if dormant_artist_set.contains(&aid) && !resolved_artists.contains_key(&aid) {
            let name = artist_edits
                .get(&(Ref::Row(aid), "name"))
                .cloned()
                .unwrap_or_else(|| raw_name.to_owned());
            let sort_name = sort.cloned().unwrap_or_else(|| name.clone());
            let match_name = normalize(&name);
            resolved_artists.insert(
                aid,
                DormantArtistUpdate {
                    id: aid,
                    name,
                    sort_name,
                    match_name,
                },
            );
        }
    };

    type CreditRowKey = (String, Vec<(ArtistIdKey, String, String)>);
    let mut existing_credits: HashMap<CreditRowKey, CreditKey> = HashMap::new();
    for credit in library.credits.iter().rev() {
        existing_credits.insert((credit.text.clone(), credit.names.clone()), credit.id);
    }
    let live_artist_id = |idx: usize| -> Option<ArtistIdKey> {
        evidence
            .live_artists
            .get(idx)
            .copied()
            .or_else(|| live.artists.get(idx)?.r.row())
    };
    for (idx, credit) in live.credits.iter().enumerate() {
        let Some(cid) = evidence
            .live_credits
            .get(idx)
            .copied()
            .or_else(|| credit.r.row())
        else {
            continue;
        };
        let names: Option<Vec<_>> = credit
            .names
            .iter()
            .map(|(aidx, shown, join)| Some((live_artist_id(*aidx)?, shown.clone(), join.clone())))
            .collect();
        if let Some(names) = names {
            existing_credits.insert((credit.text.clone(), names), cid);
        }
    }
    let mut new_credit_index: HashMap<CreditRowKey, usize> = HashMap::new();
    let mut ensure_credit =
        |spec: &CreditSpec, origin_item: Option<SourceItemKey>| -> Option<Ref<CreditKey>> {
            let mut names = Vec::with_capacity(spec.names.len());
            for (key, raw_name, join) in &spec.names {
                let aid = resolve_artist(key, raw_name, origin_item)?;
                let sort = (spec.names.len() == 1)
                    .then_some(spec.sort.as_ref())
                    .flatten();
                touch_artist(aid, raw_name, sort);
                let shown = artist_edits
                    .get(&(Ref::Row(aid), "name"))
                    .cloned()
                    .unwrap_or_else(|| raw_name.clone());
                names.push((aid, shown, join.clone()));
            }
            let text = if names.len() == 1 {
                names.first().map_or_else(String::new, |p| p.1.clone())
            } else {
                spec.text.clone()
            };
            let key = (text, names);
            if let Some(&cid) = existing_credits.get(&key) {
                return Some(Ref::Row(cid));
            }
            if let Some(&idx) = new_credit_index.get(&key) {
                return Some(Ref::New(idx));
            }
            let idx = out.new_credits.len();
            out.new_credits.push(DormantCreditOut {
                text: key.0.clone(),
                names: key.1.clone(),
            });
            new_credit_index.insert(key, idx);
            Some(Ref::New(idx))
        };

    // Index canonical artist IDs for release-key / group-key matching.
    let canonical_artists_of = |spec: Option<&CreditSpec>, item: Option<SourceItemKey>| {
        spec.into_iter()
            .flat_map(|s| s.names.iter())
            .map(|(key, raw_name, _)| resolve_artist(key, raw_name, item).map(artist_canon))
            .collect::<Option<Vec<_>>>()
    };
    let live_credit_artists = |credit_idx: Option<usize>| -> Vec<ArtistIdKey> {
        let Some(c) = credit_idx.and_then(|i| live.credits.get(i)) else {
            return Vec::new();
        };
        c.names
            .iter()
            .filter_map(|(aidx, _, _)| live_artist_id(*aidx).map(artist_canon))
            .collect()
    };

    type TitleArtistKey = (String, Vec<ArtistIdKey>);
    type ReleaseSlot = (ReleaseKey, Option<String>);
    let mut group_by_key: HashMap<TitleArtistKey, HashSet<ReleaseGroupKey>> = HashMap::new();
    let mut group_by_mbid: HashMap<&str, HashSet<ReleaseGroupKey>> = HashMap::new();
    let mut releases_by_key: HashMap<TitleArtistKey, Vec<ReleaseSlot>> = HashMap::new();
    let mut live_group_of_release: HashMap<ReleaseKey, ReleaseGroupKey> = HashMap::new();
    for rel in &live.releases {
        let Ref::Row(rel_id) = rel.r else { continue };
        let Some(rg_id) = live.groups.get(rel.group).and_then(|g| g.r.row()) else {
            continue;
        };
        live_group_of_release.insert(rel_id, rg_id);
        let artists = live_credit_artists(rel.credit);
        if let Some(title) = rel.title.as_deref() {
            let key = (normalize(title), artists);
            group_by_key.entry(key.clone()).or_default().insert(rg_id);
            releases_by_key
                .entry(key)
                .or_default()
                .push((rel_id, rel.date.clone()));
        }
    }
    let mut release_folders: HashMap<ReleaseKey, HashSet<&str>> = HashMap::new();
    let mut release_by_mbid: HashMap<&str, HashSet<ReleaseKey>> = HashMap::new();
    let mut rec_by_audio: HashMap<AudioAssetKey, HashSet<RecordingKey>> = HashMap::new();
    let mut rec_by_mbid: HashMap<&str, HashSet<RecordingKey>> = HashMap::new();
    let live_items_by_id: HashMap<SourceItemKey, &Item> =
        library.items.iter().map(|it| (it.id, it)).collect();
    let contradicted_albums = crate::discs::contradicted_albums(library);
    let effective_facts = |ev: Option<&DormantItemEvidence>| -> Option<Facts> {
        let mut f = ev?.facts.clone();
        if crate::resolve::Policy::current().disc_from_album_title {
            let held = ev.and_then(|e| live_items_by_id.get(&e.source_item));
            let keep_title = held.is_some_and(|i| i.held.contains(&"album"));
            let keep_disc = held.is_some_and(|i| i.held.contains(&"disc_number"));
            crate::discs::apply_album_disc_title(
                &mut f,
                &contradicted_albums,
                keep_title,
                keep_disc,
            );
        }
        Some(f)
    };
    let app_by_row: HashMap<TrackKey, usize> = live
        .appearances
        .iter()
        .enumerate()
        .filter_map(|(i, a)| a.r.row().map(|r| (r, i)))
        .collect();
    for item_out in &live.items {
        let Some(raw_item) = live_items_by_id.get(&item_out.item) else {
            continue;
        };
        if let Some(rec_id) = match item_out.recording {
            Some(Ref::Row(r)) => Some(r),
            Some(Ref::New(idx)) => live.recordings.get(idx).and_then(|r| r.r.row()),
            None => None,
        } {
            if let Some(audio) = raw_item.audio {
                rec_by_audio.entry(audio).or_default().insert(rec_id);
            }
            if let Some(mbid) = raw_item.facts.recording_mbid.as_deref() {
                rec_by_mbid.entry(mbid).or_default().insert(rec_id);
            }
        }
        let Some(app_idx) = item_out.appearance.and_then(|r| match r {
            Ref::Row(k) => app_by_row.get(&k).copied(),
            Ref::New(i) => Some(i),
        }) else {
            continue;
        };
        let Some(rel_idx) = live.appearances.get(app_idx).and_then(|a| a.release) else {
            continue;
        };
        let Some(rel) = live.releases.get(rel_idx) else {
            continue;
        };
        let Some(rg_id) = live.groups.get(rel.group).and_then(|g| g.r.row()) else {
            continue;
        };
        if let Some(mbid) = raw_item.facts.release_group_mbid.as_deref() {
            group_by_mbid.entry(mbid).or_default().insert(rg_id);
        }
        if let Ref::Row(rel_id) = rel.r {
            release_folders
                .entry(rel_id)
                .or_default()
                .insert(raw_item.folder.as_str());
            if let Some(mbid) = raw_item.facts.release_mbid.as_deref() {
                release_by_mbid.entry(mbid).or_default().insert(rel_id);
            }
        }
        if let Some(raw_album) = raw_item.facts.album.as_deref() {
            let artists = live_credit_artists(rel.credit);
            group_by_key
                .entry((normalize(raw_album), artists))
                .or_default()
                .insert(rg_id);
        }
    }

    // 1. Dormant recordings (with untagged filename-inferred title support).
    let mut rec_by_key: HashMap<TitleArtistKey, Vec<RecordingKey>> = HashMap::new();
    for rec in &live.recordings {
        if let (Ref::Row(rid), Some(title)) = (rec.r, rec.title.as_deref()) {
            rec_by_key
                .entry((normalize(title), live_credit_artists(rec.credit)))
                .or_default()
                .push(rid);
        }
    }
    for (rec_id, item) in &evidence.recordings {
        let facts = item.as_ref().map(|i| &i.facts);
        let origin_item = item.as_ref().map(|i| i.source_item);
        let title = rec_edits
            .get(&(Ref::Row(*rec_id), "title"))
            .cloned()
            .or_else(|| facts.and_then(title_of));
        let spec = facts.and_then(dormant_track_credit_spec);
        let credit = spec.as_ref().and_then(|s| ensure_credit(s, origin_item));
        if let (Some(t), Some(artists)) = (
            title.as_deref(),
            canonical_artists_of(spec.as_ref(), origin_item),
        ) {
            rec_by_key
                .entry((normalize(t), artists))
                .or_default()
                .push(*rec_id);
        }
        out.recordings.push(DormantRecordingUpdate {
            id: *rec_id,
            title,
            credit,
        });
    }

    // 2. Dormant releases (two-pass so release_merges targets resolve even if both are dormant).
    let mut dormant_group_of_release: HashMap<ReleaseKey, ReleaseGroupKey> = HashMap::new();
    let mut pending_releases: Vec<&(ReleaseKey, Option<DormantItemEvidence>)> =
        evidence.releases.iter().collect();
    let dormant_release_facts: HashMap<ReleaseKey, Facts> = evidence
        .releases
        .iter()
        .filter_map(|(rel_id, item)| effective_facts(item.as_ref()).map(|f| (*rel_id, f)))
        .collect();
    for pass in 0..2 {
        let mut unresolved = Vec::new();
        for slot in pending_releases {
            let &(rel_id, ref item) = slot;
            let facts = dormant_release_facts.get(&rel_id);
            let origin_item = item.as_ref().map(|i| i.source_item);
            let spec = facts.and_then(dormant_release_credit_spec);
            let key_opt = facts
                .and_then(|f| f.album.as_deref())
                .zip(canonical_artists_of(spec.as_ref(), origin_item))
                .map(|(album, artists)| (normalize(album), artists));
            let group_id = library
                .releases
                .get(&rel_id)
                .and_then(|r| r.chosen_group)
                .or_else(|| item.as_ref().and_then(|i| i.paired_group))
                .or_else(|| {
                    facts
                        .and_then(|f| f.release_group_mbid.as_deref())
                        .and_then(|mbid| group_by_mbid.get(mbid))
                        .and_then(unique_copy)
                })
                .or_else(|| {
                    key_opt
                        .as_ref()
                        .and_then(|k| group_by_key.get(k))
                        .and_then(unique_copy)
                })
                .or_else(|| {
                    let canon = release_canon(rel_id);
                    (canon != rel_id)
                        .then(|| {
                            live_group_of_release
                                .get(&canon)
                                .or_else(|| dormant_group_of_release.get(&canon))
                                .copied()
                        })
                        .flatten()
                });
            let Some(rg_id) = group_id else {
                if pass == 0 {
                    unresolved.push(slot);
                    continue;
                }
                return Err("dormant release has no provable release_group");
            };
            dormant_group_of_release.insert(rel_id, rg_id);
            if let Some(mbid) = facts.and_then(|f| f.release_group_mbid.as_deref()) {
                group_by_mbid.entry(mbid).or_default().insert(rg_id);
            }
            let edit = |field: &str| rel_edits.get(&(Ref::Row(rel_id), field)).cloned();
            let title = edit("album").or_else(|| facts.and_then(|f| f.album.clone()));
            let (date, year) = dated(edit("date").or_else(|| {
                facts
                    .and_then(|f| f.date.as_deref())
                    .and_then(parse_date)
                    .map(|(d, _)| d)
            }));
            let credit = spec.as_ref().and_then(|s| ensure_credit(s, origin_item));
            if let Some(key) = key_opt {
                group_by_key.entry(key).or_default().insert(rg_id);
            }
            if let (Some(t), Some(artists)) = (
                title.as_deref(),
                canonical_artists_of(spec.as_ref(), origin_item),
            ) {
                let rkey = (normalize(t), artists);
                group_by_key.entry(rkey.clone()).or_default().insert(rg_id);
                releases_by_key
                    .entry(rkey)
                    .or_default()
                    .push((rel_id, date.clone()));
            }
            out.releases.push(DormantReleaseOut {
                id: rel_id,
                group: rg_id,
                title,
                credit,
                date,
                year,
                image: item.as_ref().and_then(|i| i.cover),
            });
        }
        pending_releases = unresolved;
        if pending_releases.is_empty() {
            break;
        }
    }

    // 3. Dormant release groups that actually contain at least one dormant release.
    let mut releases_of_group: HashMap<ReleaseGroupKey, Vec<&DormantReleaseOut>> = HashMap::new();
    for rel in &out.releases {
        releases_of_group.entry(rel.group).or_default().push(rel);
    }
    for &rg_id in &evidence.release_groups {
        let Some(group_rels) = releases_of_group.get(&rg_id) else {
            continue;
        };
        let preferred = library.groups.get(&rg_id).and_then(|g| g.preferred_release);
        let display_rel = preferred
            .and_then(|p| group_rels.iter().copied().find(|r| r.id == p))
            .or_else(|| group_rels.iter().copied().min_by_key(|r| r.id));
        let Some(display_rel) = display_rel else {
            continue;
        };
        let facts = dormant_release_facts.get(&display_rel.id);
        let edit = |field: &str| group_edits.get(&(Ref::Row(rg_id), field)).cloned();
        let primary_type =
            edit("primary_type").or_else(|| facts.and_then(|f| f.primary_type.clone()));
        let secondary_types = facts.map(|f| f.secondary_types.clone()).unwrap_or_default();
        let earliest = group_rels.iter().filter_map(|r| r.date.clone()).min();
        let (first_date, first_year) = dated(
            edit("original_date")
                .or_else(|| {
                    facts
                        .and_then(|f| f.original_date.as_deref())
                        .and_then(parse_date)
                        .map(|(d, _)| d)
                })
                .or(earliest),
        );
        let presentation = library
            .groups
            .get(&rg_id)
            .and_then(|g| g.presentation.clone());
        out.groups.push(DormantGroupUpdate {
            id: rg_id,
            primary_type,
            secondary_types,
            first_date,
            first_year,
            display_release: display_rel.id,
            presentation,
        });
    }

    // 4. Dormant tracks (pinned FK pairs first, then origin/emptied/fact evidence).
    for (tid, pinned_recs, item) in &evidence.tracks {
        let mut distinct_pinned = Vec::new();
        for &rec in pinned_recs {
            if !distinct_pinned.contains(&rec) {
                distinct_pinned.push(rec);
            }
        }
        if distinct_pinned.len() > 1 {
            return Err("dormant track has conflicting pinned recordings");
        }
        let pinned_rec = distinct_pinned.first().copied();
        let eff_facts = effective_facts(item.as_ref());
        let facts = eff_facts.as_ref();
        let origin_item = item.as_ref().map(|i| i.source_item);
        let track_spec = facts.and_then(dormant_track_credit_spec);
        let title = track_edits
            .get(&(Ref::Row(*tid), "title"))
            .cloned()
            .or_else(|| facts.and_then(title_of));
        let raw_recording = pinned_rec
            .or_else(|| item.as_ref().and_then(|i| i.paired_recording))
            .or_else(|| {
                rec_by_audio
                    .get(&item.as_ref()?.audio?)
                    .and_then(unique_copy)
            })
            .or_else(|| {
                rec_by_mbid
                    .get(facts?.recording_mbid.as_deref()?)
                    .and_then(unique_copy)
            })
            .or_else(|| {
                let artists = canonical_artists_of(track_spec.as_ref(), origin_item)?;
                let matches = rec_by_key.get(&(normalize(title.as_deref()?), artists))?;
                (matches.len() == 1)
                    .then(|| matches.first().copied())
                    .flatten()
            })
            .ok_or("dormant track has no provable recording")?;
        let mut recording = raw_recording;
        if pinned_rec.is_none()
            && let Some(erev) = item.as_ref().and_then(|i| i.emptied_rev)
        {
            let mut hops = 0usize;
            while let Some(&(next, mrev)) = evidence.recording_merges.get(&recording)
                && mrev <= erev
                && next != recording
                && hops <= evidence.recording_merges.len()
            {
                recording = next;
                hops += 1;
            }
        }

        let rel_spec = facts.and_then(dormant_release_credit_spec);
        let release = item
            .as_ref()
            .and_then(|i| i.paired_release)
            .or_else(|| {
                release_by_mbid
                    .get(facts?.release_mbid.as_deref()?)
                    .and_then(unique_copy)
            })
            .or_else(|| {
                let album = facts.and_then(|f| f.album.as_deref())?;
                let artists = canonical_artists_of(rel_spec.as_ref(), origin_item)?;
                let candidates = releases_by_key.get(&(normalize(album), artists))?;
                if candidates.len() == 1 {
                    return candidates.first().map(|(r, _)| *r);
                }
                if let Some(folder) = origin_item
                    .and_then(|it| live_items_by_id.get(&it))
                    .map(|i| i.folder.as_str())
                {
                    let folder_hits: Vec<ReleaseKey> = candidates
                        .iter()
                        .filter(|(r, _)| {
                            release_folders.get(r).is_some_and(|fs| fs.contains(folder))
                        })
                        .map(|(r, _)| *r)
                        .collect();
                    if folder_hits.len() == 1 {
                        return folder_hits.first().copied();
                    }
                }
                let want_date = facts
                    .and_then(|f| f.date.as_deref())
                    .and_then(parse_date)
                    .map(|(d, _)| d);
                let dated_hits: Vec<ReleaseKey> = candidates
                    .iter()
                    .filter(|(_, d)| *d == want_date)
                    .map(|(r, _)| *r)
                    .collect();
                (dated_hits.len() == 1)
                    .then(|| dated_hits.first().copied())
                    .flatten()
            });

        let credit = track_spec
            .as_ref()
            .and_then(|s| ensure_credit(s, origin_item));
        out.tracks.push(DormantTrackOut {
            id: *tid,
            recording,
            release,
            title,
            credit,
            disc: facts.and_then(|f| f.disc),
            track: facts.and_then(|f| f.track),
            duration_ms: facts.and_then(|f| f.duration_ms),
            added_at_ms: item.as_ref().map(|i| i.first_seen_at_ms),
        });
    }

    // 5. Remaining dormant artists (explicit edits only; never synthesize from normalized keys).
    for &aid in &evidence.artists {
        if let Some(upd) = resolved_artists.remove(&aid) {
            out.artists.push(upd);
            continue;
        }
        if let Some(name) = artist_edits.get(&(Ref::Row(aid), "name")).cloned() {
            let match_name = normalize(&name);
            out.artists.push(DormantArtistUpdate {
                id: aid,
                sort_name: name.clone(),
                name,
                match_name,
            });
        }
    }

    Ok(out)
}
