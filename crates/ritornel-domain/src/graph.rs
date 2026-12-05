//! Incremental catalog resolution. Follow recording candidates, release and disc
//! claims, existing entity membership, and standing curation from the edited
//! items. An artist shared by two albums contributes display evidence without
//! bringing the other album's recordings into the pass.
//!
//! Scoped passes preserve placement (recording, appearance, method, review state,
//! across-album bindings and withheld matches) and catalog rows, including artists,
//! releases, groups and successors. Distant title candidates above the decision
//! thresholds can be pruned from `Decision.evidence.candidates`, changing
//! `runner_up_gap`. The bound includes every runner-up that could change a binding.
//! `identity.dryRun` and `identity.review` resolve the full evidence on demand.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use crate::catalog::{
    ArtistKey, ArtistMention, SubsetContext, UNKNOWN, VARIOUS, resolve_with_context, sorted_words,
};
use crate::discs::disc_in_title;
use crate::key::{
    ArtistIdKey, AudioAssetKey, EntityKey, Key, KeyTag, ReleaseKey, SourceItemKey, TrackKey,
};
use crate::library::{ArtistKeyKind, Item, Kind, Library, Noes, Resolution, follow_merge};
use crate::normalize::{NORMALIZER_VERSION, difference, normalize};
use crate::resolve::{AliasPairs, Policy, TimedAlias};

/// Dirty-cluster coupling key connecting items that may influence each other during
/// disc inference, recording fold, or release/group formation (no artist-only edges).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CouplingKey {
    Audio(AudioAssetKey),
    RecMbid(String),
    Title(String),
    TitleCore(String),
    SharedId(String),
    RawDiscAlbum(String),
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
    /// Source items in a scoped pass, in global first-seen order. Empty for a full pass.
    pub items: Vec<SourceItemKey>,
    /// Existing entities whose successor edges were recomputed in a scoped pass.
    pub entities: HashSet<(Kind, EntityKey)>,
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

/// Resident dirty-cluster coupling index and per-item artist summary.
#[derive(Debug)]
pub struct ClusterIndex {
    policy: Policy,
    seeded: bool,
    standing_aliases: Vec<(Kind, String, String)>,
    item_pos: Positions,
    item_keys: HashMap<SourceItemKey, ItemCoupling>,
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

type Positions = HashMap<SourceItemKey, usize>;

fn positions(library: &Library) -> Positions {
    library
        .items
        .iter()
        .enumerate()
        .map(|(pos, item)| (item.id, pos))
        .collect()
}

#[derive(Clone, Copy)]
struct Snapshot<'a> {
    library: &'a Library,
    positions: &'a Positions,
}

impl Snapshot<'_> {
    fn position(self, id: SourceItemKey) -> Option<usize> {
        let pos = *self.positions.get(&id)?;
        self.library
            .items
            .get(pos)
            .filter(|item| item.id == id)
            .map(|_| pos)
    }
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
    fn full() -> Self {
        Self {
            full: true,
            ..Self::default()
        }
    }
}

#[derive(Debug)]
struct ItemCoupling {
    keys: Vec<CouplingKey>,
    title: Option<TitleProbe>,
}

fn item_coupling_keys(item: &Item, library: &Library, policy: &Policy) -> ItemCoupling {
    let mut keys = Vec::new();
    let facts = &item.facts;
    if let Some(audio) = item.audio {
        keys.push(CouplingKey::Audio(audio));
    }
    if let Some(mbid) = &facts.recording_mbid {
        keys.push(CouplingKey::RecMbid(mbid.clone()));
    }
    for id in &facts.isrcs {
        keys.push(CouplingKey::SharedId(format!("isrc:{id}")));
    }
    for id in &facts.acoustids {
        keys.push(CouplingKey::SharedId(format!("acoustid:{id}")));
    }
    if let Some(title) = &facts.title {
        keys.push(CouplingKey::Title(policy.matching_key(normalize(title))));
        keys.push(CouplingKey::TitleCore(policy.matching_core(title)));
    }
    if let Some(raw_album) = &facts.album {
        let stripped = disc_in_title(raw_album).map(|(t, _)| t);
        if stripped.is_some() {
            keys.push(CouplingKey::RawDiscAlbum(raw_album.clone()));
        }
        let various = normalize(VARIOUS);
        let norm_aa = facts
            .album_artist_text()
            .as_deref()
            .map(normalize)
            .unwrap_or_default();
        let track_aa = facts.artist_text().map(|artist| normalize(&artist));
        for album in [Some(raw_album.as_str()), stripped.as_deref()]
            .into_iter()
            .flatten()
        {
            let norm_album = normalize(album);
            if !facts.album_artist.is_empty() {
                keys.push(CouplingKey::ReleaseAlbumKey(
                    norm_aa.clone(),
                    norm_album.clone(),
                ));
            }
            if norm_aa.is_empty() {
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
        let mut add = |kind, id| {
            let key = CouplingKey::Entity(kind, id);
            if !keys.contains(&key) {
                keys.push(key);
            }
        };
        add(Kind::Recording, current.recording.into());
        add(
            Kind::Recording,
            follow_merge(&library.recording_merges, current.recording).into(),
        );
        if let Some(app) = current.appearance {
            add(Kind::TrackAppearance, app.into());
            entity_parents(library, Kind::TrackAppearance, app.into(), &mut add);
        }
    }
    ItemCoupling {
        keys,
        title: TitleProbe::of(item, policy),
    }
}

// Include the rows a merge passed through as well as their canonical owners.
fn entity_parents(
    library: &Library,
    kind: Kind,
    entity: EntityKey,
    add: &mut impl FnMut(Kind, EntityKey),
) {
    match kind {
        Kind::TrackAppearance => {
            let raw = TrackKey::from_raw(entity.raw());
            let canonical = follow_merge(&library.track_merges, raw);
            if canonical != raw {
                add(kind, canonical.into());
            }
            for app in std::iter::once(raw).chain((canonical != raw).then_some(canonical)) {
                if let Some(&(rec, rel)) = library.appearances.get(&app) {
                    add(Kind::Recording, rec.into());
                    let to = follow_merge(&library.recording_merges, rec);
                    if to != rec {
                        add(Kind::Recording, to.into());
                    }
                    if let Some(rel) = rel {
                        add(Kind::Release, rel.into());
                        entity_parents(library, Kind::Release, rel.into(), add);
                    }
                }
            }
        }
        Kind::Release => {
            let raw = ReleaseKey::from_raw(entity.raw());
            let canonical = follow_merge(&library.release_merges, raw);
            if raw != canonical {
                add(kind, canonical.into());
            }
            for rel in std::iter::once(raw).chain((raw != canonical).then_some(canonical)) {
                if let Some(ex) = library.releases.get(&rel) {
                    add(Kind::ReleaseGroup, ex.group.into());
                    if let Some(chosen) = ex.chosen_group.filter(|g| *g != ex.group) {
                        add(Kind::ReleaseGroup, chosen.into());
                    }
                }
            }
        }
        _ => {}
    }
}

// Title buckets only find candidates. Score from below using the best possible
// title and disc inference, ignoring vetoes. Shared identifiers have their own edge.
#[derive(Debug)]
struct TitleProbe {
    artist: Option<String>,
    albums: Vec<(String, String)>,
    duration: Option<i64>,
}

impl TitleProbe {
    fn of(item: &Item, policy: &Policy) -> Option<Self> {
        let f = &item.facts;
        f.title.as_ref()?;
        let album = f.album.as_deref();
        let stripped = album
            .filter(|_| policy.disc_from_album_title)
            .and_then(disc_in_title)
            .map(|(name, _)| name);
        Some(Self {
            artist: f.artist_text().map(|s| policy.matching_key(normalize(&s))),
            albums: album
                .into_iter()
                .chain(stripped.as_deref())
                .map(|s| (policy.matching_key(normalize(s)), policy.matching_core(s)))
                .collect(),
            duration: f.duration_ms.filter(|&ms| ms >= 0),
        })
    }

    fn may_interact(&self, other: &Self, policy: &Policy, curation: &CurationGraph) -> bool {
        let album = match (self.albums.is_empty(), other.albums.is_empty()) {
            (true, true) => 0.0,
            (false, false)
                if self
                    .albums
                    .iter()
                    .any(|(a, c)| other.albums.iter().any(|(b, d)| a == b || c == d)) =>
            {
                0.0
            }
            (false, false) => 1.0,
            _ => 0.5,
        };
        let apart = self
            .duration
            .zip(other.duration)
            .map(|(a, b)| (a - b).abs());
        // Shared release/group identifiers are already coupled. Otherwise different album
        // titles cannot bind across albums except under the policy's duration exception.
        let ineligible = album == 1.0
            && !policy.tags_bind_across_albums
            && !(policy.across_albums_within_ms > 0
                && apart.is_some_and(|ms| ms <= policy.across_albums_within_ms));
        let gap = if policy.uses_eligible_runner_up() && ineligible {
            0.0
        } else {
            policy.min_gap
        };
        let max_d = policy.review_below.max(policy.bind_max + gap) + 1e-9;
        let duration = policy.duration_penalty(apart);
        if policy.distance(0.0, 0.0, duration, album) >= max_d {
            return false;
        }
        let artist = match (&self.artist, &other.artist) {
            (Some(a), Some(b))
                if a == b
                    || curation
                        .artist_aliases
                        .get(a)
                        .is_some_and(|aliases| aliases.contains(b)) =>
            {
                0.0
            }
            (Some(a), Some(b)) => difference(a, b),
            _ => 1.0,
        };
        policy.distance(0.0, artist, duration, album) < max_d
    }
}

/// Links supplied by owner decisions and previously learned title aliases.
#[derive(Default)]
struct CurationGraph {
    artist_aliases: HashMap<String, HashSet<String>>,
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

    fn link_parents(&mut self, library: &Library, kind: Kind, entity: EntityKey) {
        entity_parents(library, kind, entity, &mut |parent, id| {
            self.link(
                CouplingKey::Entity(kind, entity),
                CouplingKey::Entity(parent, id),
            );
        });
    }

    fn link_merges<T: KeyTag>(
        &mut self,
        library: &Library,
        kind: Kind,
        merges: &HashMap<Key<T>, Key<T>>,
    ) where
        EntityKey: From<Key<T>>,
    {
        for (&src, &dst) in merges {
            self.link_parents(library, kind, src.into());
            self.link_parents(library, kind, dst.into());
            self.link(
                CouplingKey::Entity(kind, src.into()),
                CouplingKey::Entity(kind, dst.into()),
            );
        }
    }

    fn attach(&mut self, key: CouplingKey, item: SourceItemKey) {
        self.key_items.entry(key.clone()).or_default().push(item);
        self.item_keys.entry(item).or_default().push(key);
    }

    fn from_library(library: &Library, policy: &Policy, learned: &AliasPairs) -> Self {
        let mut g = Self::default();
        g.link_merges(library, Kind::Recording, &library.recording_merges);
        g.link_merges(library, Kind::TrackAppearance, &library.track_merges);
        g.link_merges(library, Kind::Release, &library.release_merges);
        let owners = library
            .origin_memory
            .keys()
            .chain(library.emptied_memory.keys());
        for &(kind, entity) in owners {
            if kind == Kind::Release {
                g.link_parents(library, kind, entity);
            }
        }
        for &(item, rec) in &library.exclusions {
            g.attach(CouplingKey::Entity(Kind::Recording, rec.into()), item);
        }

        for join in &library.answer_joins {
            let album = CouplingKey::GroupMbid(join.album.clone());
            for endpoint in join
                .releases
                .iter()
                .map(|&r| CouplingKey::Entity(Kind::Release, r.into()))
                .chain(
                    join.groups
                        .iter()
                        .map(|&g| CouplingKey::Entity(Kind::ReleaseGroup, g.into())),
                )
            {
                g.link(album.clone(), endpoint);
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
            if *kind == Kind::Artist {
                let (a, b) = (
                    policy.matching_key(a.clone()),
                    policy.matching_key(b.clone()),
                );
                g.artist_aliases
                    .entry(a.clone())
                    .or_default()
                    .insert(b.clone());
                g.artist_aliases.entry(b).or_default().insert(a);
            } else if *kind == Kind::Recording {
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
        let mut index = Self {
            policy: policy.clone(),
            seeded: false,
            standing_aliases: library.aliases.clone(),
            item_pos: positions(library),
            item_keys: HashMap::new(),
            key_items: HashMap::new(),
            mem_by_item: HashMap::new(),
            item_mentions: HashMap::new(),
            artist_mentions: HashMap::new(),
            artist_stands_for: HashMap::new(),
            item_learned_aliases: HashMap::new(),
        };
        for item in &library.items {
            index.index_item(item, library, policy);
        }
        let emptied = library
            .emptied_memory
            .iter()
            .map(|(key, (_, ids))| (key, ids));
        for (&key, items) in library.origin_memory.iter().chain(emptied) {
            for &item in items {
                index.mem_by_item.entry(item).or_default().push(key);
            }
        }
        index
    }

    fn index_item(&mut self, item: &Item, library: &Library, policy: &Policy) {
        let keys = item_coupling_keys(item, library, policy);
        for key in &keys.keys {
            self.key_items
                .entry(key.clone())
                .or_default()
                .insert(item.id);
        }
        self.item_keys.insert(item.id, keys);
    }

    fn refresh_items(&mut self, library: &Library, policy: &Policy, item_ids: &[SourceItemKey]) {
        for &id in item_ids {
            let Some(item) = self
                .item_pos
                .get(&id)
                .and_then(|&pos| library.items.get(pos))
                .filter(|item| item.id == id)
            else {
                self.seeded = false;
                return;
            };
            if let Some(old_keys) = self.item_keys.remove(&id) {
                for key in old_keys.keys {
                    if let Some(members) = self.key_items.get_mut(&key) {
                        members.remove(&id);
                        if members.is_empty() {
                            self.key_items.remove(&key);
                        }
                    }
                }
            }
            self.index_item(item, library, policy);
        }
    }

    /// Resolves a curation preview before and after applying the same proposed edit.
    /// Seed both sides of each changed relationship. Supply the proposed facts of
    /// retagged items and any newly joined group MBIDs so their peers are included.
    /// The edit may run again on the full library if it changes evidence outside the slice.
    /// Return any computed value from the closure. An error returns immediately.
    pub fn try_simulate<R, E>(
        &self,
        library: &Library,
        policy: &Policy,
        seed_items: &[SourceItemKey],
        extra_items: &[Item],
        extra_groups: &[&str],
        mut edit: impl FnMut(&mut Library) -> Result<R, E>,
    ) -> Result<(Simulation, R), E> {
        if let Some(mut slice) =
            self.scoped_slice(library, policy, seed_items, &[], extra_groups, extra_items)
        {
            let (before, previous) = slice.resolve(policy);
            let original = slice.library.clone();
            let value = edit(&mut slice.library)?;
            if self.edit_is_local(&slice, &original, library, extra_items)
                && self.local_change(&previous, &slice)
            {
                let (after, proposed) = slice.resolve(policy);
                if self.local_change(&proposed, &slice) {
                    return Ok((
                        Simulation {
                            before,
                            after,
                            scope: slice.scope,
                        },
                        value,
                    ));
                }
            }
        }
        let mut after = library.clone();
        let value = edit(&mut after)?;
        Ok((
            Simulation {
                before: crate::resolve(library, policy),
                after: crate::resolve(&after, policy),
                scope: DirtyScope::full(),
            },
            value,
        ))
    }

    fn edit_is_local(
        &self,
        slice: &ClusterSlice,
        original: &Library,
        full: &Library,
        probes: &[Item],
    ) -> bool {
        let lib = &slice.library;
        let scope = &slice.scope.entities;
        let contains = |kind, entity| scope.contains(&(kind, entity));
        let member = |id: &SourceItemKey| slice.dirty_items.contains(id);
        let join_inside = |j: &crate::library::Join| {
            j.releases
                .iter()
                .all(|&r| contains(Kind::Release, r.into()))
                && j.groups
                    .iter()
                    .all(|&g| contains(Kind::ReleaseGroup, g.into()))
        };
        let same_items = lib
            .items
            .iter()
            .map(|i| i.id)
            .eq(slice.scope.items.iter().copied());
        let known_facts = lib
            .items
            .iter()
            .zip(&original.items)
            .all(|(item, old)| item == old || probes.contains(item));
        // A preview edits curation decisions and proposed file facts. Replacing
        // projection or member-memory rows can introduce new external owners.
        same_items
            && known_facts
            && lib.aliases == original.aliases
            && lib.artist_keys_by == original.artist_keys_by
            && lib.artist_keys == original.artist_keys
            && lib.appearances == original.appearances
            && lib.releases == original.releases
            && lib.groups == original.groups
            && lib.credits == original.credits
            && lib.origin_memory == original.origin_memory
            && lib.emptied_memory == original.emptied_memory
            && merges_inside(&lib.artist_merges, Kind::Artist, scope)
            && merges_inside(&lib.recording_merges, Kind::Recording, scope)
            && merges_inside(&lib.track_merges, Kind::TrackAppearance, scope)
            && merges_inside(&lib.release_merges, Kind::Release, scope)
            && lib.edits.iter().all(|e| contains(e.kind, e.entity))
            && lib.answer_joins.iter().all(|j| {
                join_inside(j)
                    && self
                        .key_items
                        .get(&CouplingKey::GroupMbid(j.album.clone()))
                        .into_iter()
                        .flatten()
                        .all(member)
                    && full
                        .answer_joins
                        .iter()
                        .filter(|old| old.album == j.album)
                        .all(join_inside)
            })
            && lib
                .exclusions
                .iter()
                .all(|&(id, r)| member(&id) && contains(Kind::Recording, r.into()))
            && lib
                .noes
                .apart
                .iter()
                .all(|(a, b)| a.iter().chain(b).all(member))
    }

    fn scoped_slice(
        &self,
        library: &Library,
        policy: &Policy,
        seed_items: &[SourceItemKey],
        seed_entities: &[(Kind, EntityKey)],
        extra_groups: &[&str],
        extra_items: &[Item],
    ) -> Option<ClusterSlice> {
        if !self.seeded
            || &self.policy != policy
            || policy.weights.iter().any(|w| !w.is_finite() || *w < 0.0)
            || policy.title_note_penalty < 0.0
            || library.aliases != self.standing_aliases
            || library.artist_keys_by.is_some()
            || library.artist_keys.iter().any(|e| {
                e.kind == ArtistKeyKind::Name && e.normalizer_version != Some(NORMALIZER_VERSION)
            })
        {
            return None;
        }
        // A scan can insert files in first-seen order. Use provisional positions
        // only when every insertion is a seed and all old items retain their order.
        let inserted;
        let item_pos = if self.item_pos.len() == library.items.len() {
            &self.item_pos
        } else {
            let retained = library
                .items
                .iter()
                .filter_map(|i| self.item_pos.get(&i.id).copied());
            if !retained.eq(0..self.item_pos.len())
                || library
                    .items
                    .iter()
                    .any(|i| !self.item_pos.contains_key(&i.id) && !seed_items.contains(&i.id))
            {
                return None;
            }
            inserted = positions(library);
            &inserted
        };
        let snapshot = Snapshot {
            library,
            positions: item_pos,
        };
        let ExpandedCluster {
            dirty_items,
            seqs,
            mut scope_entities,
            dirty_artists,
        } = self.expand_cluster(
            snapshot,
            policy,
            seed_items,
            seed_entities,
            extra_groups,
            extra_items,
        )?;
        let external_aliases = self.external_learned_aliases_for(snapshot, &dirty_items, &seqs)?;
        let (ids, external_artists) =
            self.external_artists_for(snapshot, &dirty_items, &seqs, &dirty_artists, extra_items)?;
        scope_entities.extend(ids.iter().map(|&a| (Kind::Artist, a.into())));
        let library = build_sub_library(snapshot, &seqs, &dirty_items, &scope_entities, &ids)?;
        let scope = DirtyScope {
            items: library.items.iter().map(|item| item.id).collect(),
            entities: scope_entities,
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
        snapshot: Snapshot<'_>,
        policy: &Policy,
        seed_items: &[SourceItemKey],
        seed_entities: &[(Kind, EntityKey)],
        extra_groups: &[&str],
        extra_items: &[Item],
    ) -> Option<ExpandedCluster> {
        let library = snapshot.library;
        let mut dirty_items: HashSet<_> = seed_items
            .iter()
            .copied()
            .chain(extra_items.iter().map(|i| i.id))
            .collect();
        let mut key_queue = VecDeque::new();
        let mut visited_keys = HashSet::new();
        let mut enqueue_key = |key: CouplingKey, queue: &mut VecDeque<_>| {
            if visited_keys.insert(key.clone()) {
                queue.push_back(key);
            }
        };
        let mut dirty_artists = HashSet::new();
        let curation = CurationGraph::from_library(library, policy, &self.item_learned_aliases);
        for &group in extra_groups {
            enqueue_key(CouplingKey::GroupMbid(group.to_owned()), &mut key_queue);
        }
        for &(kind, entity) in seed_entities {
            if kind == Kind::Artist {
                dirty_artists.insert(ArtistIdKey::from_raw(entity.raw()));
            } else {
                enqueue_key(CouplingKey::Entity(kind, entity), &mut key_queue);
            }
        }
        if !dirty_artists.is_empty() {
            let targets: HashSet<_> = dirty_artists
                .iter()
                .map(|&id| follow_merge(&library.artist_merges, id))
                .collect();
            for entry in library.artist_keys.iter().filter(|entry| {
                targets.contains(&follow_merge(&library.artist_merges, entry.artist))
            }) {
                let node = ArtistNode::Key(ArtistKey::from(entry));
                if let Some(&(id, _)) = self.artist_mentions.get(&node).and_then(BTreeSet::first) {
                    dirty_items.insert(id);
                }
            }
        }

        let mut item_queue: VecDeque<_> = dirty_items.iter().copied().collect();
        // Probe both sides of a pending retag; only apply_committed replaces the old keys.
        let mut fresh = HashMap::<_, Vec<_>>::new();
        for &id in seed_items {
            let item = library.items.get(snapshot.position(id)?)?;
            fresh
                .entry(id)
                .or_default()
                .push(item_coupling_keys(item, library, policy));
        }
        for item in extra_items {
            fresh
                .entry(item.id)
                .or_default()
                .push(item_coupling_keys(item, library, policy));
        }
        while !item_queue.is_empty() || !key_queue.is_empty() {
            while let Some(item_id) = item_queue.pop_front() {
                let proposed = fresh.get(&item_id).into_iter().flatten();
                for item in self.item_keys.get(&item_id).into_iter().chain(proposed) {
                    for key in &item.keys {
                        if !matches!(key, CouplingKey::Title(_) | CouplingKey::TitleCore(_)) {
                            enqueue_key(key.clone(), &mut key_queue);
                            continue;
                        }
                        let Some(title) = &item.title else { continue };
                        // Follow direct aliases only; an empty title bucket teaches nothing.
                        let aliases = curation.key_links.get(key).into_iter().flatten();
                        let peers = std::iter::once(key)
                            .chain(aliases)
                            .filter_map(|k| self.key_items.get(k))
                            .flatten();
                        for &id in peers {
                            if dirty_items.contains(&id) {
                                continue;
                            }
                            let peer = self.item_keys.get(&id)?.title.as_ref()?;
                            if title.may_interact(peer, policy, &curation) {
                                dirty_items.insert(id);
                                item_queue.push_back(id);
                            }
                        }
                    }
                }
                for key in curation.item_keys.get(&item_id).into_iter().flatten() {
                    enqueue_key(key.clone(), &mut key_queue);
                }
                for &(kind, entity) in self.mem_by_item.get(&item_id).into_iter().flatten() {
                    if kind == Kind::Artist {
                        continue;
                    }
                    enqueue_key(CouplingKey::Entity(kind, entity), &mut key_queue);
                }
            }
            while let Some(key) = key_queue.pop_front() {
                let mut push_item = |item_id: SourceItemKey| {
                    if snapshot.positions.contains_key(&item_id) && dirty_items.insert(item_id) {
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
                    entity_parents(library, kind, entity, &mut |kind, id| {
                        enqueue_key(CouplingKey::Entity(kind, id), &mut key_queue);
                    });
                }
                for linked in curation.key_links.get(&key).into_iter().flatten() {
                    enqueue_key(linked.clone(), &mut key_queue);
                }
            }
        }

        if dirty_items.is_empty() || dirty_items.len() * 4 >= library.items.len() * 3 {
            return None;
        }
        let mut seqs: Vec<usize> = dirty_items
            .iter()
            .map(|&id| snapshot.position(id))
            .collect::<Option<_>>()?;
        seqs.sort_unstable();
        let scope_entities: HashSet<(Kind, EntityKey)> = visited_keys
            .iter()
            .filter_map(|k| match *k {
                CouplingKey::Entity(kind, entity) if kind != Kind::Artist => Some((kind, entity)),
                _ => None,
            })
            .collect();
        Some(ExpandedCluster {
            dirty_items,
            seqs,
            scope_entities,
            dirty_artists,
        })
    }

    /// Resolves only the dirty clusters reachable from `seed_items`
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
            scope: DirtyScope::full(),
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

    /// Advances the resident index after the projection commits. For a scoped commit,
    /// supply every new origin_memory and emptied_memory membership in `new_memory`.
    /// Obsolete emptied_memory entries remain coupled until the next full pass.
    pub fn apply_committed(
        &mut self,
        library: &Library,
        policy: &Policy,
        scope: &DirtyScope,
        commit_state: ClusterCommitState,
        new_memory: &[(Kind, EntityKey, SourceItemKey)],
    ) {
        if scope.full {
            *self = Self::from_coupling(library, policy);
            for (id, mentions) in commit_state.item_artists {
                self.index_item_mentions(id, mentions);
            }
            self.artist_stands_for = commit_state.artist_stands_for;
            self.item_learned_aliases = commit_state.item_learned_aliases;
            self.seeded = true;
            return;
        }
        if library.items.len() != self.item_pos.len() {
            self.item_pos = positions(library);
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
        snapshot: Snapshot<'_>,
        dirty_items: &HashSet<SourceItemKey>,
        seqs: &[usize],
    ) -> Option<Vec<TimedAlias>> {
        let mut events = Vec::new();
        for (id, aliases) in &self.item_learned_aliases {
            if !dirty_items.contains(id) {
                let seq = snapshot.position(*id)?;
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
        Some(events)
    }

    fn external_artists_for(
        &self,
        snapshot: Snapshot<'_>,
        dirty_items: &HashSet<SourceItemKey>,
        dirty_seqs: &[usize],
        dirty_artists: &HashSet<ArtistIdKey>,
        probes: &[Item],
    ) -> Option<(HashSet<ArtistIdKey>, Vec<ArtistMention>)> {
        let library = snapshot.library;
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
                .chain(fallback.into_iter().filter(|_| {
                    f.album_artist.is_empty()
                        && (f.album.is_some()
                            || item
                                .current
                                .is_some_and(|c| c.by_user && c.appearance.is_some()))
                }))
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
                && let Some(m) = self.item_mentions.get(&id).and_then(|ms| ms.get(at))
            {
                external_mentions.push(ArtistMention {
                    seq: snapshot.position(id)?,
                    ..m.clone()
                });
            }
        }
        external_mentions.sort_by_key(|m| m.seq);
        Some((closed_rows, external_mentions))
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

fn merges_inside<K: KeyTag>(
    merges: &HashMap<Key<K>, Key<K>>,
    kind: Kind,
    scope: &HashSet<(Kind, EntityKey)>,
) -> bool
where
    EntityKey: From<Key<K>>,
{
    merges
        .iter()
        .all(|(&a, &b)| scope.contains(&(kind, a.into())) && scope.contains(&(kind, b.into())))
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
    snapshot: Snapshot<'_>,
    seqs: &[usize],
    dirty_items: &HashSet<SourceItemKey>,
    scope: &HashSet<(Kind, EntityKey)>,
    artist_ids: &HashSet<ArtistIdKey>,
) -> Option<Library> {
    let library = snapshot.library;
    Some(Library {
        items: seqs
            .iter()
            .map(|&pos| {
                library
                    .items
                    .get(pos)
                    .filter(|item| snapshot.positions.get(&item.id) == Some(&pos))
                    .cloned()
            })
            .collect::<Option<_>>()?,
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
    })
}

#[cfg(test)]
mod tests;
