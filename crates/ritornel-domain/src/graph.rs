//! Incremental catalog resolution. Follow recording candidates, release and disc
//! claims, existing entity membership, and standing curation from the edited
//! items. An artist shared by two albums contributes display evidence without
//! bringing the other album's recordings into the pass.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use crate::catalog::{
    ArtistKey, ArtistMention, SubsetContext, UNKNOWN, VARIOUS, resolve_with_context, sorted_words,
};
use crate::discs::{disc_in_title, sibling_key};
use crate::key::{
    ArtistIdKey, AudioAssetKey, EntityKey, Key, KeyTag, ReleaseKey, SourceItemKey, TrackKey,
};
use crate::library::{ArtistKeyKind, Item, Kind, Library, Noes, Resolution};
use crate::normalize::{NORMALIZER_VERSION, normalize};
use crate::resolve::{AliasPairs, Policy, TimedAlias};

/// Graph B coupling key connecting items that may influence each other during
/// disc inference, recording fold, or release/group formation (no artist-only edges).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CouplingKey {
    Audio(AudioAssetKey),
    RecMbid(String),
    Title(String),
    TitleCore(String),
    Folder(String),
    RawDiscAlbum(String),
    SiblingFolder(String, String, String),
    RelMbid(String),
    ReleaseAlbumKey(String, String),
    GroupMbid(String),
    Entity(Kind, EntityKey),
    Apart(usize),
}

/// Scope of items and entities recomputed by one [`ClusterIndex::resolve_dirty`] call.
#[derive(Debug, Clone, Default)]
pub struct DirtyScope {
    /// Whether this pass resolved the entire library.
    pub full: bool,
    /// Source items resolved in this pass, in global first-seen order.
    pub items: Vec<SourceItemKey>,
    /// Existing entities whose successor edges were recomputed in a scoped pass.
    pub entities: HashSet<(Kind, EntityKey)>,
    /// Existing track appearances covered by a scoped pass.
    pub appearances: HashSet<TrackKey>,
}

/// Post-commit artist/alias index delta returned by [`ClusterIndex::resolve_dirty`].
/// Apply via [`ClusterIndex::apply_committed`] after the projection commits.
#[derive(Debug, Default)]
pub struct ClusterCommitState {
    pub(crate) item_artists: Vec<(SourceItemKey, Vec<ArtistMention>)>,
    pub(crate) artist_stands_for: HashMap<ArtistKey, ArtistKey>,
    pub(crate) item_learned_aliases: AliasPairs,
}

/// Output of one [`ClusterIndex::resolve_dirty`] pass.
#[derive(Debug)]
pub struct ResolvedCluster {
    pub resolution: Resolution,
    pub scope: DirtyScope,
    pub commit_state: ClusterCommitState,
}

/// Resident Graph B coupling index and per-item artist summary.
#[derive(Debug, Default, Clone)]
pub struct ClusterIndex {
    policy: Option<Policy>,
    seeded: bool,
    standing_aliases: Vec<(Kind, String, String)>,
    item_pos: HashMap<SourceItemKey, usize>,
    item_keys: HashMap<SourceItemKey, Vec<CouplingKey>>,
    key_items: HashMap<CouplingKey, BTreeSet<SourceItemKey>>,
    mem_by_item: HashMap<SourceItemKey, Vec<(Kind, EntityKey)>>,
    item_mentions: HashMap<SourceItemKey, Vec<ArtistMention>>,
    artist_mentions: HashMap<ArtistNode, BTreeSet<(SourceItemKey, usize)>>,
    artist_stands_for: HashMap<ArtistKey, ArtistKey>,
    item_learned_aliases: AliasPairs,
}

/// Before and after projections over the same items, for a curation preview.
#[derive(Debug)]
pub struct Simulation {
    pub before: Resolution,
    pub after: Resolution,
    pub scope: DirtyScope,
}

struct ClusterSlice {
    library: Library,
    scope: DirtyScope,
    dirty_items: HashSet<SourceItemKey>,
    global_seqs: Vec<usize>,
    external_aliases: Vec<TimedAlias>,
    external_artists: Vec<ArtistMention>,
}

impl ClusterSlice {
    fn resolve(&self, policy: &Policy) -> (Resolution, ClusterCommitState) {
        let ctx = SubsetContext {
            global_seqs: &self.global_seqs,
            external_aliases: &self.external_aliases,
            external_artists: &self.external_artists,
        };
        resolve_with_context(&self.library, policy, Some(&ctx))
    }
}

impl DirtyScope {
    fn full(library: &Library) -> Self {
        Self {
            full: true,
            items: library.items.iter().map(|i| i.id).collect(),
            ..Self::default()
        }
    }
}

fn item_coupling_keys(item: &Item, library: &Library, policy: &Policy) -> Vec<CouplingKey> {
    let mut keys = Vec::new();
    let facts = &item.facts;
    if let Some(audio) = item.audio {
        keys.push(CouplingKey::Audio(audio));
    }
    if let Some(mbid) = &facts.recording_mbid {
        keys.push(CouplingKey::RecMbid(mbid.clone()));
    }
    // Even a distant title match can appear in the evidence or set the runner-up gap.
    // Leave distance scoring (including inferred disc titles) to the full resolver.
    if let Some(title) = &facts.title {
        keys.push(CouplingKey::Title(policy.matching_key(normalize(title))));
        keys.push(CouplingKey::TitleCore(policy.matching_core(title)));
    }
    if !item.folder.is_empty() {
        keys.push(CouplingKey::Folder(item.folder.clone()));
    }
    if let Some(raw_album) = &facts.album {
        let stripped = disc_in_title(raw_album).map(|(t, _)| t);
        if stripped.is_some() {
            keys.push(CouplingKey::RawDiscAlbum(raw_album.clone()));
        }
        let various = normalize(VARIOUS);
        let track_aa = facts.artist_text().map(|artist| normalize(&artist));
        for album in [Some(raw_album.as_str()), stripped.as_deref()]
            .into_iter()
            .flatten()
        {
            let (parent, norm_album, norm_aa) = sibling_key(&item.folder, album, facts);
            keys.push(CouplingKey::SiblingFolder(
                parent,
                norm_album.clone(),
                norm_aa.clone(),
            ));
            if !facts.album_artist.is_empty() {
                keys.push(CouplingKey::ReleaseAlbumKey(norm_aa, norm_album));
            } else {
                keys.push(CouplingKey::ReleaseAlbumKey(
                    various.clone(),
                    norm_album.clone(),
                ));
                if let Some(artist) = &track_aa {
                    keys.push(CouplingKey::ReleaseAlbumKey(artist.clone(), norm_album));
                }
            }
        }
    }
    if let Some(mbid) = &facts.release_mbid {
        keys.push(CouplingKey::RelMbid(mbid.clone()));
    }
    if let Some(mbid) = &facts.release_group_mbid {
        keys.push(CouplingKey::GroupMbid(mbid.clone()));
    }
    if let Some(current) = item.current {
        keys.push(CouplingKey::Entity(
            Kind::Recording,
            current.recording.into(),
        ));
        if let Some(app) = current.appearance {
            keys.push(CouplingKey::Entity(Kind::TrackAppearance, app.into()));
            if let Some(&(rec, rel)) = library.appearances.get(&app) {
                keys.push(CouplingKey::Entity(Kind::Recording, rec.into()));
                if let Some(rel) = rel {
                    keys.push(CouplingKey::Entity(Kind::Release, rel.into()));
                    if let Some(ex) = library.releases.get(&rel) {
                        keys.push(CouplingKey::Entity(Kind::ReleaseGroup, ex.group.into()));
                        if let Some(chosen) = ex.chosen_group {
                            keys.push(CouplingKey::Entity(Kind::ReleaseGroup, chosen.into()));
                        }
                    }
                }
            }
        }
    }
    keys
}

/// Links supplied by owner decisions and previously learned title aliases.
#[derive(Default)]
struct CurationGraph {
    key_links: HashMap<CouplingKey, Vec<CouplingKey>>,
    key_items: HashMap<CouplingKey, Vec<SourceItemKey>>,
    item_keys: HashMap<SourceItemKey, Vec<CouplingKey>>,
}

impl CurationGraph {
    fn link(&mut self, a: CouplingKey, b: CouplingKey) {
        if a != b {
            self.key_links.entry(a.clone()).or_default().push(b.clone());
            self.key_links.entry(b).or_default().push(a);
        }
    }

    fn link_merges<T: KeyTag>(&mut self, kind: Kind, merges: &HashMap<Key<T>, Key<T>>)
    where
        EntityKey: From<Key<T>>,
    {
        for (&src, &dst) in merges {
            self.link(
                CouplingKey::Entity(kind, src.into()),
                CouplingKey::Entity(kind, dst.into()),
            );
        }
    }

    fn link_chain<T: KeyTag>(&mut self, kind: Kind, ids: &[Key<T>])
    where
        EntityKey: From<Key<T>>,
    {
        for pair in ids.windows(2) {
            if let [a, b] = pair {
                self.link(
                    CouplingKey::Entity(kind, (*a).into()),
                    CouplingKey::Entity(kind, (*b).into()),
                );
            }
        }
    }

    fn attach(&mut self, key: CouplingKey, item: SourceItemKey) {
        self.key_items.entry(key.clone()).or_default().push(item);
        self.item_keys.entry(item).or_default().push(key);
    }

    fn from_library(library: &Library, policy: &Policy, learned: &AliasPairs) -> Self {
        let mut g = Self::default();
        g.link_merges(Kind::Recording, &library.recording_merges);
        g.link_merges(Kind::TrackAppearance, &library.track_merges);
        g.link_merges(Kind::Release, &library.release_merges);
        for &(item, rec) in &library.exclusions {
            g.attach(CouplingKey::Entity(Kind::Recording, rec.into()), item);
        }

        for join in &library.answer_joins {
            g.link_chain(Kind::Release, &join.releases);
            g.link_chain(Kind::ReleaseGroup, &join.groups);
            for group in &join.groups {
                g.link(
                    CouplingKey::GroupMbid(join.album.clone()),
                    CouplingKey::Entity(Kind::ReleaseGroup, (*group).into()),
                );
            }
        }
        for (idx, (left, right)) in library.noes.apart.iter().enumerate() {
            for &item in left.iter().chain(right) {
                g.attach(CouplingKey::Apart(idx), item);
            }
        }
        for (kind, a, b) in library
            .aliases
            .iter()
            .chain(learned.values().flat_map(|s| s.iter()))
        {
            if *kind == Kind::Recording {
                g.link(
                    CouplingKey::Title(policy.matching_key(a.clone())),
                    CouplingKey::Title(policy.matching_key(b.clone())),
                );
            }
        }
        g
    }
}

struct ExpandedCluster {
    dirty_items: HashSet<SourceItemKey>,
    seqs: Vec<usize>,
    scope_entities: HashSet<(Kind, EntityKey)>,
    appearances: HashSet<TrackKey>,
    dirty_artists: HashSet<ArtistIdKey>,
}

#[derive(Debug, PartialEq, Eq, Hash, Clone)]
enum ArtistNode {
    Key(ArtistKey),
    Words(Vec<String>),
    Row(ArtistIdKey),
}

impl ArtistMention {
    fn nodes(&self) -> impl Iterator<Item = ArtistNode> {
        std::iter::once(ArtistNode::Key(self.key.clone())).chain(
            std::iter::once(&self.name)
                .chain(&self.sort)
                .map(|text| ArtistNode::Words(sorted_words(&normalize(text)))),
        )
    }
}

impl ClusterIndex {
    /// Builds a coupling index without running a full resolution.
    /// The first [`resolve_dirty`](Self::resolve_dirty) pass will run one full
    /// resolution and seed the artist/alias summaries from its output.
    pub fn from_coupling(library: &Library, policy: &Policy) -> Self {
        let mut index = Self::default();
        index.rebuild_coupling(library, policy);
        index
    }

    /// Builds a seeded index via one full resolution (used when tests or read
    /// paths need artist summaries before a projection cycle commits).
    pub fn build(library: &Library, policy: &Policy) -> (Self, Resolution) {
        let (resolution, state) = resolve_with_context(library, policy, None);
        let mut index = Self::from_coupling(library, policy);
        index.seed_from_full(state);
        (index, resolution)
    }

    /// Whether artist/alias summaries have been seeded from a full resolve.
    pub fn is_seeded(&self) -> bool {
        self.seeded
    }

    /// Seeds summaries from a full resolve of the inputs used to build this index.
    pub fn seed_from_full(&mut self, commit_state: ClusterCommitState) {
        self.item_mentions.clear();
        self.artist_mentions.clear();
        for (id, mentions) in commit_state.item_artists {
            self.index_item_mentions(id, mentions);
        }
        self.artist_stands_for = commit_state.artist_stands_for;
        self.item_learned_aliases = commit_state.item_learned_aliases;
        self.seeded = true;
    }

    /// Position of `id` in `library.items`, if present.
    pub fn item_pos(&self, id: SourceItemKey) -> Option<usize> {
        self.item_pos.get(&id).copied()
    }

    /// Refreshes cached `SourceItemKey -> index` positions after `library.items`
    /// grows or re-sorts.
    pub fn refresh_positions(&mut self, library: &Library) {
        let retained = library
            .items
            .iter()
            .filter_map(|item| self.item_pos(item.id));
        if retained.clone().count() != self.item_pos.len() || !retained.is_sorted() {
            self.seeded = false;
        }
        self.item_pos = library
            .items
            .iter()
            .enumerate()
            .map(|(seq, item)| (item.id, seq))
            .collect();
    }

    fn index_item(&mut self, item: &Item, library: &Library, policy: &Policy) {
        let keys = item_coupling_keys(item, library, policy);
        for key in &keys {
            self.key_items
                .entry(key.clone())
                .or_default()
                .insert(item.id);
        }
        self.item_keys.insert(item.id, keys);
    }

    fn rebuild_memory_index(&mut self, library: &Library) {
        self.mem_by_item.clear();
        for (&key, items) in &library.origin_memory {
            for &item in items {
                self.mem_by_item.entry(item).or_default().push(key);
            }
        }
        for (&key, (_, items)) in &library.emptied_memory {
            for &item in items {
                self.mem_by_item.entry(item).or_default().push(key);
            }
        }
    }

    /// Recomputes per-item Graph B coupling keys for `item_ids`, returning all
    /// previously coupled neighbor items so clusters losing an item stay dirty.
    pub fn reindex_items(
        &mut self,
        library: &Library,
        policy: &Policy,
        item_ids: &[SourceItemKey],
    ) -> Vec<SourceItemKey> {
        let curation = CurationGraph::from_library(library, policy, &self.item_learned_aliases);
        let keys: HashSet<_> = item_ids
            .iter()
            .filter_map(|id| self.item_keys.get(id))
            .flatten()
            .collect();
        let mut old_neighbors = BTreeSet::new();
        for key in keys {
            for peer in
                std::iter::once(key).chain(curation.key_links.get(key).into_iter().flatten())
            {
                old_neighbors.extend(self.key_items.get(peer).into_iter().flatten().copied());
            }
        }
        for id in item_ids {
            old_neighbors.remove(id);
        }
        self.refresh_items(library, policy, item_ids);
        old_neighbors.into_iter().collect()
    }

    fn refresh_items(&mut self, library: &Library, policy: &Policy, item_ids: &[SourceItemKey]) {
        for &id in item_ids {
            if let Some(old_keys) = self.item_keys.remove(&id) {
                for key in old_keys {
                    if let Some(members) = self.key_items.get_mut(&key) {
                        members.remove(&id);
                        if members.is_empty() {
                            self.key_items.remove(&key);
                        }
                    }
                }
            }
            if let Some(&pos) = self.item_pos.get(&id)
                && let Some(item) = library.items.get(pos)
            {
                self.index_item(item, library, policy);
            }
        }
    }

    fn rebuild_coupling(&mut self, library: &Library, policy: &Policy) {
        self.standing_aliases.clone_from(&library.aliases);
        self.policy = Some(policy.clone());
        self.refresh_positions(library);
        self.item_keys.clear();
        self.key_items.clear();
        for item in &library.items {
            self.index_item(item, library, policy);
        }
        self.rebuild_memory_index(library);
    }

    /// Resolves a curation preview before and after applying the same proposed edit.
    /// Seed both sides of each changed relationship. Supply the proposed facts of
    /// retagged items and any newly joined group MBIDs so their peers are included.
    /// The edit may run again on the full library if it changes evidence outside the slice.
    pub fn slice_for_simulation(
        &self,
        library: &Library,
        policy: &Policy,
        seed_items: &[SourceItemKey],
        extra_items: &[Item],
        extra_groups: &[&str],
        edit: impl Fn(&mut Library),
    ) -> Simulation {
        let extra_keys = extra_items
            .iter()
            .flat_map(|item| item_coupling_keys(item, library, policy))
            .chain(
                extra_groups
                    .iter()
                    .map(|id| CouplingKey::GroupMbid((*id).to_owned())),
            )
            .collect::<Vec<_>>();
        if let Some(mut slice) =
            self.scoped_slice(library, policy, seed_items, &[], &extra_keys, extra_items)
        {
            let (before, previous) = slice.resolve(policy);
            edit(&mut slice.library);
            let (after, proposed) = slice.resolve(policy);
            if slice.library.aliases == self.standing_aliases
                && self.local_change(&previous, &slice)
                && self.local_change(&proposed, &slice)
            {
                return Simulation {
                    before,
                    after,
                    scope: slice.scope,
                };
            }
        }
        let mut after = library.clone();
        edit(&mut after);
        Simulation {
            before: crate::resolve(library, policy),
            after: crate::resolve(&after, policy),
            scope: DirtyScope::full(library),
        }
    }

    fn scoped_slice(
        &self,
        library: &Library,
        policy: &Policy,
        seed_items: &[SourceItemKey],
        seed_entities: &[(Kind, EntityKey)],
        extra_keys: &[CouplingKey],
        extra_items: &[Item],
    ) -> Option<ClusterSlice> {
        if !self.seeded
            || self.policy.as_ref() != Some(policy)
            || library.aliases != self.standing_aliases
            || library.artist_keys_by.is_some()
            || library.artist_keys.iter().any(|e| {
                e.kind == ArtistKeyKind::Name && e.normalizer_version != Some(NORMALIZER_VERSION)
            })
        {
            return None;
        }
        let ExpandedCluster {
            dirty_items,
            seqs,
            mut scope_entities,
            appearances,
            dirty_artists,
        } = self.expand_cluster(library, policy, seed_items, seed_entities, extra_keys)?;
        let external_aliases = self.external_learned_aliases_for(&dirty_items, &seqs);
        let (ids, external_artists) =
            self.external_artists_for(library, &dirty_items, &seqs, &dirty_artists, extra_items);
        scope_entities.extend(ids.iter().map(|&a| (Kind::Artist, a.into())));
        let library = build_sub_library(library, &seqs, &dirty_items, &scope_entities, &ids);
        let scope = DirtyScope {
            items: library.items.iter().map(|item| item.id).collect(),
            entities: scope_entities,
            appearances,
            full: false,
        };
        Some(ClusterSlice {
            library,
            scope,
            global_seqs: seqs,
            external_aliases,
            external_artists,
            dirty_items,
        })
    }

    fn expand_cluster(
        &self,
        library: &Library,
        policy: &Policy,
        seed_items: &[SourceItemKey],
        seed_entities: &[(Kind, EntityKey)],
        extra_keys: &[CouplingKey],
    ) -> Option<ExpandedCluster> {
        let mut dirty_items: HashSet<SourceItemKey> = seed_items
            .iter()
            .copied()
            .filter(|id| self.item_pos.contains_key(id))
            .collect();
        let mut key_queue: VecDeque<CouplingKey> = VecDeque::new();
        let mut visited_keys: HashSet<CouplingKey> = HashSet::new();
        let mut dirty_artists: HashSet<ArtistIdKey> = HashSet::new();

        for key in extra_keys {
            if visited_keys.insert(key.clone()) {
                key_queue.push_back(key.clone());
            }
        }
        for &(kind, entity) in seed_entities {
            if kind == Kind::Artist {
                dirty_artists.insert(ArtistIdKey::from_raw(entity.raw()));
            } else {
                let key = CouplingKey::Entity(kind, entity);
                if visited_keys.insert(key.clone()) {
                    key_queue.push_back(key);
                }
            }
        }
        if !dirty_artists.is_empty() {
            for entry in library
                .artist_keys
                .iter()
                .filter(|e| dirty_artists.contains(&e.artist))
            {
                let node = ArtistNode::Key(ArtistKey::from(entry));
                if let Some(&(id, _)) = self.artist_mentions.get(&node).and_then(BTreeSet::first) {
                    dirty_items.insert(id);
                }
            }
        }

        let curation = CurationGraph::from_library(library, policy, &self.item_learned_aliases);
        let mut item_queue: VecDeque<SourceItemKey> = dirty_items.iter().copied().collect();
        let enqueue_key = |key: CouplingKey,
                           visited: &mut HashSet<CouplingKey>,
                           queue: &mut VecDeque<CouplingKey>| {
            if visited.insert(key.clone()) {
                queue.push_back(key);
            }
        };
        while !item_queue.is_empty() || !key_queue.is_empty() {
            while let Some(item_id) = item_queue.pop_front() {
                for key in self
                    .item_keys
                    .get(&item_id)
                    .into_iter()
                    .flatten()
                    .chain(curation.item_keys.get(&item_id).into_iter().flatten())
                {
                    enqueue_key(key.clone(), &mut visited_keys, &mut key_queue);
                }
                for &(kind, entity) in self.mem_by_item.get(&item_id).into_iter().flatten() {
                    if kind == Kind::Artist {
                        continue;
                    }
                    enqueue_key(
                        CouplingKey::Entity(kind, entity),
                        &mut visited_keys,
                        &mut key_queue,
                    );
                }
            }
            while let Some(key) = key_queue.pop_front() {
                let mut push_item = |item_id: SourceItemKey| {
                    if self.item_pos.contains_key(&item_id) && dirty_items.insert(item_id) {
                        item_queue.push_back(item_id);
                    }
                };
                for &item_id in self
                    .key_items
                    .get(&key)
                    .into_iter()
                    .flatten()
                    .chain(curation.key_items.get(&key).into_iter().flatten())
                {
                    push_item(item_id);
                }
                if let CouplingKey::Entity(kind, entity) = key {
                    for &item_id in library
                        .origin_memory
                        .get(&(kind, entity))
                        .into_iter()
                        .flatten()
                    {
                        push_item(item_id);
                    }
                    if let Some((_, items)) = library.emptied_memory.get(&(kind, entity)) {
                        for &item_id in items {
                            push_item(item_id);
                        }
                    }
                    match kind {
                        Kind::TrackAppearance => {
                            if let Some(&(rec, rel)) =
                                library.appearances.get(&TrackKey::from_raw(entity.raw()))
                            {
                                enqueue_key(
                                    CouplingKey::Entity(Kind::Recording, rec.into()),
                                    &mut visited_keys,
                                    &mut key_queue,
                                );
                                if let Some(rel) = rel {
                                    enqueue_key(
                                        CouplingKey::Entity(Kind::Release, rel.into()),
                                        &mut visited_keys,
                                        &mut key_queue,
                                    );
                                }
                            }
                        }
                        Kind::Release => {
                            if let Some(ex) =
                                library.releases.get(&ReleaseKey::from_raw(entity.raw()))
                            {
                                enqueue_key(
                                    CouplingKey::Entity(Kind::ReleaseGroup, ex.group.into()),
                                    &mut visited_keys,
                                    &mut key_queue,
                                );
                                if let Some(chosen) = ex.chosen_group {
                                    enqueue_key(
                                        CouplingKey::Entity(Kind::ReleaseGroup, chosen.into()),
                                        &mut visited_keys,
                                        &mut key_queue,
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
                for linked in curation.key_links.get(&key).into_iter().flatten() {
                    enqueue_key(linked.clone(), &mut visited_keys, &mut key_queue);
                }
            }
        }

        if dirty_items.is_empty() || dirty_items.len() * 4 >= library.items.len() * 3 {
            return None;
        }
        let mut seqs: Vec<usize> = dirty_items
            .iter()
            .filter_map(|id| self.item_pos.get(id).copied())
            .collect();
        seqs.sort_unstable();
        let scope_entities: HashSet<(Kind, EntityKey)> = visited_keys
            .iter()
            .filter_map(|k| match *k {
                CouplingKey::Entity(kind, entity) if kind != Kind::Artist => Some((kind, entity)),
                _ => None,
            })
            .collect();
        let appearances: HashSet<TrackKey> = scope_entities
            .iter()
            .filter(|&&(k, _)| k == Kind::TrackAppearance)
            .map(|&(_, e)| TrackKey::from_raw(e.raw()))
            .collect();
        Some(ExpandedCluster {
            dirty_items,
            seqs,
            scope_entities,
            appearances,
            dirty_artists,
        })
    }

    /// Resolves only the dirty Graph B cluster(s) reachable from `seed_items`
    /// and `seed_entities`, falling back to a full pass when parity requires it.
    pub fn resolve_dirty(
        &self,
        library: &Library,
        policy: &Policy,
        seed_items: &[SourceItemKey],
        seed_entities: &[(Kind, EntityKey)],
        force_full: bool,
    ) -> ResolvedCluster {
        if !force_full
            && let Some(slice) =
                self.scoped_slice(library, policy, seed_items, seed_entities, &[], &[])
        {
            let (resolution, commit_state) = slice.resolve(policy);
            if self.local_change(&commit_state, &slice) {
                return ResolvedCluster {
                    resolution,
                    scope: slice.scope,
                    commit_state,
                };
            }
        }
        let (resolution, commit_state) = resolve_with_context(library, policy, None);
        ResolvedCluster {
            resolution,
            scope: DirtyScope::full(library),
            commit_state,
        }
    }

    fn local_change(&self, output: &ClusterCommitState, slice: &ClusterSlice) -> bool {
        // Teaching the same alias earlier or later can change an external decision.
        slice
            .scope
            .items
            .iter()
            .all(|id| self.item_learned_aliases.get(id) == output.item_learned_aliases.get(id))
            && output.artist_stands_for.iter().all(|(key, target)| {
                self.artist_stands_for.get(key) == Some(target)
                    || !self
                        .artist_mentions
                        .get(&ArtistNode::Key(key.clone()))
                        .is_some_and(|items| {
                            items.iter().any(|(id, _)| !slice.dirty_items.contains(id))
                        })
            })
    }

    /// Applies `commit_state` after the projection commits.
    pub fn apply_committed(
        &mut self,
        library: &Library,
        policy: &Policy,
        scope: &DirtyScope,
        commit_state: ClusterCommitState,
        new_memory: &[(Kind, EntityKey, SourceItemKey)],
    ) {
        if scope.full {
            self.rebuild_coupling(library, policy);
            self.seed_from_full(commit_state);
            return;
        }
        self.refresh_items(library, policy, &scope.items);
        for &(kind, entity, item) in new_memory {
            let list = self.mem_by_item.entry(item).or_default();
            if !list.contains(&(kind, entity)) {
                list.push((kind, entity));
            }
        }
        for &item_id in &scope.items {
            if let Some(old) = self.item_mentions.remove(&item_id) {
                for (at, mention) in old.iter().enumerate() {
                    for node in mention.nodes() {
                        if let Some(set) = self.artist_mentions.get_mut(&node) {
                            set.remove(&(item_id, at));
                            if set.is_empty() {
                                if let ArtistNode::Key(key) = &node {
                                    self.artist_stands_for.remove(key);
                                }
                                self.artist_mentions.remove(&node);
                            }
                        }
                    }
                }
            }
            self.item_learned_aliases.remove(&item_id);
        }
        for (id, mentions) in commit_state.item_artists {
            self.index_item_mentions(id, mentions);
        }
        self.item_learned_aliases
            .extend(commit_state.item_learned_aliases);
        self.artist_stands_for
            .extend(commit_state.artist_stands_for);
    }

    fn index_item_mentions(&mut self, item_id: SourceItemKey, mentions: Vec<ArtistMention>) {
        for (at, mention) in mentions.iter().enumerate() {
            for node in mention.nodes() {
                self.artist_mentions
                    .entry(node)
                    .or_default()
                    .insert((item_id, at));
            }
        }
        self.item_mentions.insert(item_id, mentions);
    }

    /// Replay each external observation just before the next item in the slice.
    fn external_learned_aliases_for(
        &self,
        dirty_items: &HashSet<SourceItemKey>,
        seqs: &[usize],
    ) -> Vec<TimedAlias> {
        let mut events = Vec::new();
        for (id, aliases) in &self.item_learned_aliases {
            if !dirty_items.contains(id)
                && let Some(seq) = self.item_pos(*id)
            {
                let at = seqs.partition_point(|&i| i < seq);
                if at < seqs.len() {
                    events.extend(
                        aliases
                            .iter()
                            .map(|(kind, a, b)| (at, *kind, a.clone(), b.clone())),
                    );
                }
            }
        }
        events.sort_unstable();
        events
    }

    fn external_artists_for(
        &self,
        library: &Library,
        dirty_items: &HashSet<SourceItemKey>,
        dirty_seqs: &[usize],
        dirty_artists: &HashSet<ArtistIdKey>,
        probes: &[Item],
    ) -> (HashSet<ArtistIdKey>, Vec<ArtistMention>) {
        // A row can own multiple keys, and an artist merge can chain through an empty row.
        let mut links: HashMap<ArtistNode, Vec<ArtistNode>> = HashMap::new();
        let mut link = |a: ArtistNode, b: ArtistNode| {
            links.entry(a.clone()).or_default().push(b.clone());
            links.entry(b).or_default().push(a);
        };
        for entry in &library.artist_keys {
            link(
                ArtistNode::Row(entry.artist),
                ArtistNode::Key(ArtistKey::from(entry)),
            );
        }
        for (&src, &dst) in &library.artist_merges {
            link(ArtistNode::Row(src), ArtistNode::Row(dst));
        }
        let mut queue: Vec<_> = dirty_artists.iter().copied().map(ArtistNode::Row).collect();
        for item in dirty_seqs
            .iter()
            .filter_map(|&i| library.items.get(i))
            .chain(probes)
        {
            let f = &item.facts;
            queue.extend(
                f.artist_mbids
                    .iter()
                    .chain(&f.album_artist_mbids)
                    .map(|id| ArtistNode::Key(ArtistKey::Mbid(id.clone()))),
            );
            let inferred = f.artist_text();
            let fallback = [VARIOUS, UNKNOWN];
            for text in f
                .artist
                .iter()
                .chain(&f.artists)
                .chain(&f.album_artist)
                .chain(&f.artist_sort)
                .chain(&f.album_artist_sort)
                .map(String::as_str)
                .chain(inferred.as_deref())
                .chain(
                    fallback
                        .into_iter()
                        .filter(|_| f.album.is_some() && f.album_artist.is_empty()),
                )
            {
                queue.push(ArtistNode::Key(ArtistKey::Name(normalize(text))));
            }
            queue.extend(
                self.item_mentions
                    .get(&item.id)
                    .into_iter()
                    .flatten()
                    .flat_map(ArtistMention::nodes),
            );
        }
        let mut visited = HashSet::new();
        let mut closed_rows = HashSet::new();
        let mut mentions = BTreeSet::new();
        while let Some(node) = queue.pop() {
            if !visited.insert(node.clone()) {
                continue;
            }
            queue.extend(links.get(&node).into_iter().flatten().cloned());
            for &(id, at) in self.artist_mentions.get(&node).into_iter().flatten() {
                if mentions.insert((id, at))
                    && let Some(m) = self.item_mentions.get(&id).and_then(|ms| ms.get(at))
                {
                    queue.extend(m.nodes());
                }
            }
            match node {
                ArtistNode::Key(key) => {
                    if let ArtistKey::Name(name) = &key {
                        queue.push(ArtistNode::Words(sorted_words(name)));
                    }
                }
                ArtistNode::Row(row) => {
                    closed_rows.insert(row);
                }
                ArtistNode::Words(_) => {}
            }
        }
        let mut external_mentions = Vec::new();
        for (id, at) in mentions {
            if !dirty_items.contains(&id)
                && let Some(seq) = self.item_pos(id)
                && let Some(m) = self.item_mentions.get(&id).and_then(|ms| ms.get(at))
            {
                external_mentions.push(ArtistMention { seq, ..m.clone() });
            }
        }
        external_mentions.sort_by_key(|m| m.seq);
        (closed_rows, external_mentions)
    }
}

fn filter_entities<K: KeyTag, V: Clone>(
    map: &HashMap<Key<K>, V>,
    kind: Kind,
    scope: &HashSet<(Kind, EntityKey)>,
) -> HashMap<Key<K>, V> {
    scope
        .iter()
        .filter_map(|&(k, e)| {
            if k != kind {
                return None;
            }
            let key = Key::from_raw(e.raw());
            map.get(&key).map(|v| (key, v.clone()))
        })
        .collect()
}

fn filter_merges<K: KeyTag>(
    map: &HashMap<Key<K>, Key<K>>,
    kind: Kind,
    scope: &HashSet<(Kind, EntityKey)>,
) -> HashMap<Key<K>, Key<K>>
where
    EntityKey: From<Key<K>>,
{
    map.iter()
        .filter(|&(&k, &v)| scope.contains(&(kind, k.into())) || scope.contains(&(kind, v.into())))
        .map(|(&k, &v)| (k, v))
        .collect()
}

fn build_sub_library(
    library: &Library,
    seqs: &[usize],
    dirty_items: &HashSet<SourceItemKey>,
    scope: &HashSet<(Kind, EntityKey)>,
    artist_ids: &HashSet<ArtistIdKey>,
) -> Library {
    Library {
        items: seqs
            .iter()
            .filter_map(|&s| library.items.get(s).cloned())
            .collect(),
        recording_merges: filter_merges(&library.recording_merges, Kind::Recording, scope),
        appearances: filter_entities(&library.appearances, Kind::TrackAppearance, scope),
        track_merges: filter_merges(&library.track_merges, Kind::TrackAppearance, scope),
        releases: filter_entities(&library.releases, Kind::Release, scope),
        release_merges: filter_merges(&library.release_merges, Kind::Release, scope),
        groups: filter_entities(&library.groups, Kind::ReleaseGroup, scope),
        artist_keys: library
            .artist_keys
            .iter()
            .filter(|e| artist_ids.contains(&e.artist))
            .cloned()
            .collect(),
        artist_merges: filter_merges(&library.artist_merges, Kind::Artist, scope),
        artist_keys_by: None,
        credits: library
            .credits
            .iter()
            .filter(|c| c.names.iter().all(|(a, _, _)| artist_ids.contains(a)))
            .cloned()
            .collect(),
        exclusions: library
            .exclusions
            .iter()
            .filter(|(item, _)| dirty_items.contains(item))
            .copied()
            .collect(),
        aliases: library.aliases.clone(),
        origin_memory: scope
            .iter()
            .filter_map(|&k| library.origin_memory.get(&k).map(|v| (k, v.clone())))
            .collect(),
        emptied_memory: scope
            .iter()
            .filter_map(|&k| library.emptied_memory.get(&k).map(|v| (k, v.clone())))
            .collect(),
        answer_joins: library
            .answer_joins
            .iter()
            .filter(|j| {
                j.releases
                    .iter()
                    .any(|&r| scope.contains(&(Kind::Release, r.into())))
                    || j.groups
                        .iter()
                        .any(|&g| scope.contains(&(Kind::ReleaseGroup, g.into())))
            })
            .cloned()
            .collect(),
        noes: Noes {
            apart: library
                .noes
                .apart
                .iter()
                .filter(|(l, r)| l.iter().chain(r).any(|id| dirty_items.contains(id)))
                .cloned()
                .collect(),
            ..Noes::default()
        },
        edits: library
            .edits
            .iter()
            .filter(|e| scope.contains(&(e.kind, e.entity)))
            .cloned()
            .collect(),
    }
}

#[cfg(test)]
mod tests;
