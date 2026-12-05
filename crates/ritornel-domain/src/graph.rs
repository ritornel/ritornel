//! Graph B dirty-cluster indexing and incremental catalog resolution.
//!
//! Items are partitioned by identity and album-formation coupling edges
//! (audio assets, recording/release/release-group MBIDs, folded titles and
//! title aliases, folders and sibling disc folders, `(album_artist, album)`
//! release keys, current and remembered entity IDs, standing joins, exclusions,
//! and keep-apart pairs). There are **no** artist-only coupling edges, so
//! prolific artists and compilations never collapse unrelated albums into one
//! cluster.
//!
//! Artist display projection (`pick`, `credited_under`, `by_sort`, and artist
//! merges) stays bit-for-bit identical to a full-library resolve by passing
//! external artist mentions (tagged with global first-seen `seq`) for only the
//! artists touched by the dirty cluster.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use crate::catalog::{
    ArtistKey, ArtistMention, LearnedAlias, SubsetContext, UNKNOWN, VARIOUS, resolve_with_context,
    sorted_words,
};
use crate::discs::{disc_in_title, sibling_key};
use crate::key::{
    ArtistIdKey, AudioAssetKey, EntityKey, Key, KeyTag, ReleaseKey, SourceItemKey, TrackKey,
};
use crate::library::{ArtistKeyKind, Item, Kind, Library, Noes, Resolution, follow_merge};
use crate::normalize::{NORMALIZER_VERSION, difference, fold_accents, normalize};
use crate::resolve::{Policy, title_keys};

/// Graph B coupling key connecting items that may influence each other during
/// disc inference, recording fold, or release/group formation (no artist-only edges).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CouplingKey {
    Audio(AudioAssetKey),
    RecMbid(String),
    SharedId(String),
    Folder(String),
    RawDiscAlbum(String),
    SiblingFolder(String, String, String),
    RelMbid(String),
    ReleaseAlbumKey(String, String),
    GroupMbid(String),
    Entity(Kind, EntityKey),
    Apart(usize),
}

#[derive(Debug, Clone)]
struct TitleEntry {
    full: String,
    core: String,
    artist: Option<String>,
    album_full: Option<String>,
    album_core: Option<String>,
    duration_ms: Option<i64>,
}

/// Scope of items and entities recomputed by one [`ClusterIndex::resolve_dirty`] call.
#[derive(Debug, Clone, Default)]
pub struct DirtyScope {
    /// Whether this pass resolved the entire library.
    pub full: bool,
    /// Source items resolved in this pass, in global first-seen order.
    pub items: Vec<SourceItemKey>,
    /// Existing entities whose `entity_successor` rows were recomputed.
    pub entities: HashSet<(Kind, EntityKey)>,
    /// Existing track appearances in scope for `search_text` removal diffing.
    pub appearances: HashSet<TrackKey>,
}

/// Post-commit artist/alias index delta returned by [`ClusterIndex::resolve_dirty`].
/// Apply via [`ClusterIndex::apply_committed`] **only after** SQLite commits.
#[derive(Debug)]
pub struct ClusterCommitState {
    item_artists: Vec<(SourceItemKey, Vec<ArtistMention>)>,
    artist_stands_for: HashMap<ArtistKey, ArtistKey>,
    item_learned_aliases: Vec<(SourceItemKey, BTreeSet<LearnedAlias>)>,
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
    seeded: bool,
    item_pos: HashMap<SourceItemKey, usize>,
    item_keys: HashMap<SourceItemKey, Vec<CouplingKey>>,
    key_items: HashMap<CouplingKey, BTreeSet<SourceItemKey>>,
    item_titles: HashMap<SourceItemKey, TitleEntry>,
    title_core_items: HashMap<String, BTreeSet<SourceItemKey>>,
    title_full_items: HashMap<String, BTreeSet<SourceItemKey>>,
    mem_by_item: HashMap<SourceItemKey, Vec<(Kind, EntityKey)>>,
    item_mentions: HashMap<SourceItemKey, Vec<ArtistMention>>,
    artist_key_items: HashMap<ArtistKey, BTreeSet<SourceItemKey>>,
    norm_name_keys: HashMap<String, HashSet<ArtistKey>>,
    sort_words_keys: HashMap<Vec<String>, HashSet<ArtistKey>>,
    artist_stands_for: HashMap<ArtistKey, ArtistKey>,
    item_learned_aliases: HashMap<SourceItemKey, BTreeSet<(Kind, String, String)>>,
}

/// Extracted dirty-cluster sub-library ready for simulated resolution (preview,
/// confirm, undo, keep_apart) without reloading or resolving the full library.
#[derive(Debug)]
pub struct ClusterSlice {
    pub library: Library,
    pub scope: DirtyScope,
    global_seqs: Vec<usize>,
    external_artists: Vec<ArtistMention>,
}

impl ClusterSlice {
    /// Resolves `library` (normally `&self.library` or a mutated clone of it)
    /// under this slice's global sequence and external artist context.
    pub fn resolve(&self, library: &Library, policy: &Policy) -> Resolution {
        if self.scope.full {
            resolve_with_context(library, policy, None).resolution
        } else {
            let ctx = SubsetContext {
                global_seqs: &self.global_seqs,
                external_artists: &self.external_artists,
            };
            resolve_with_context(library, policy, Some(&ctx)).resolution
        }
    }
}

fn item_coupling_keys(item: &Item, library: &Library) -> Vec<CouplingKey> {
    let mut keys = Vec::new();
    let facts = &item.facts;
    if let Some(audio) = item.audio {
        keys.push(CouplingKey::Audio(audio));
    }
    if let Some(mbid) = &facts.recording_mbid {
        keys.push(CouplingKey::RecMbid(mbid.clone()));
    }
    for isrc in &facts.isrcs {
        keys.push(CouplingKey::SharedId(format!("isrc:{isrc}")));
    }
    for acoustid in &facts.acoustids {
        keys.push(CouplingKey::SharedId(format!("acoustid:{acoustid}")));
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
        let track_aa = facts
            .album_artist
            .is_empty()
            .then(|| {
                facts
                    .artist_text()
                    .as_deref()
                    .map(normalize)
                    .filter(|n| !n.is_empty())
            })
            .flatten();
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

fn item_title_entry(item: &Item, policy: &Policy) -> Option<TitleEntry> {
    let title = item.facts.title.as_deref()?;
    let (full, core) = title_keys(title, policy);
    let fold = |s: String| {
        if policy.fold_accents {
            fold_accents(&s)
        } else {
            s
        }
    };
    let artist = item.facts.artist_text().as_deref().map(normalize).map(fold);
    let stripped_album = item.facts.album.as_deref().map(|raw| {
        if policy.disc_from_album_title {
            disc_in_title(raw)
                .map(|(t, _)| t)
                .unwrap_or_else(|| raw.to_owned())
        } else {
            raw.to_owned()
        }
    });
    let album_full = stripped_album.as_deref().map(normalize).map(fold);
    let album_core = stripped_album
        .as_deref()
        .map(|t| fold(policy.title_core(t)));
    Some(TitleEntry {
        full,
        core,
        artist,
        album_full,
        album_core,
        duration_ms: item.facts.duration_ms.filter(|ms| *ms >= 0),
    })
}

/// Sound lower-bound check matching `resolve::Matcher::distance`: returns true
/// whenever two same-title items can affect binding, bindable runner-up gap,
/// withheld/across-albums decisions, or `needs_review` without a shared
/// ISRC/AcoustID (which is coupled unconditionally via `CouplingKey::SharedId`).
/// Non-binding diagnostic candidates above `max_d` on `Outcome::New` stay scoped
/// to the dirty cluster.
fn title_pair_may_interact(
    a: &TitleEntry,
    b: &TitleEntry,
    policy: &Policy,
    artist_aliases: &HashMap<String, HashSet<String>>,
) -> bool {
    let (Some(art_a), Some(art_b)) = (&a.artist, &b.artist) else {
        return false;
    };
    let [w_title, w_art, w_dur, w_alb] = policy.weights;
    let sum = w_title + w_art + w_dur + w_alb;
    let (alb_pen, diff_album) = match (&a.album_full, &b.album_full) {
        (None, None) => (0.0, false),
        (Some(af), Some(bf)) if af == bf || a.album_core == b.album_core => (0.0, false),
        (Some(_), Some(_)) => (1.0, true),
        _ => (0.5, false),
    };
    let (dur_pen, apart_ms) = match (a.duration_ms, b.duration_ms) {
        (Some(da), Some(db)) => {
            let apart = (da - db).abs();
            let beyond = apart - policy.duration_grace_ms;
            (
                (beyond as f64 / policy.duration_span_ms as f64).clamp(0.0, 1.0),
                Some(apart),
            )
        }
        _ => (1.0, None),
    };
    let may_bind_across = policy.tags_bind_across_albums
        || !diff_album
        || (policy.across_albums_within_ms > 0
            && apart_ms.is_some_and(|d| d <= policy.across_albums_within_ms));
    let max_d = if policy.version >= 3 && !may_bind_across {
        policy.review_below.max(policy.bind_max) + 1e-9
    } else {
        policy.review_below.max(policy.bind_max + policy.min_gap) + 1e-9
    };
    if (w_dur * dur_pen + w_alb * alb_pen) / sum >= max_d {
        return false;
    }
    let art_pen = if art_a == art_b
        || artist_aliases
            .get(art_a)
            .is_some_and(|set| set.contains(art_b))
    {
        0.0
    } else {
        difference(art_a, art_b)
    };
    (w_art * art_pen + w_dur * dur_pen + w_alb * alb_pen) / sum < max_d
}

/// Adjacency built solely from standing curation decisions (merges, joins,
/// exclusions, keep-apart pairs, title/artist aliases) — O(|curation|), never O(|library|).
#[derive(Default)]
struct CurationGraph {
    key_links: HashMap<CouplingKey, Vec<CouplingKey>>,
    key_items: HashMap<CouplingKey, Vec<SourceItemKey>>,
    item_keys: HashMap<SourceItemKey, Vec<CouplingKey>>,
    title_aliases: HashMap<String, Vec<String>>,
    artist_aliases: HashMap<String, HashSet<String>>,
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

    fn from_library(
        library: &Library,
        policy: &Policy,
        learned: &HashMap<SourceItemKey, BTreeSet<(Kind, String, String)>>,
    ) -> Self {
        let mut g = Self::default();
        g.link_merges(Kind::Recording, &library.recording_merges);
        g.link_merges(Kind::TrackAppearance, &library.track_merges);
        g.link_merges(Kind::Release, &library.release_merges);
        for &(item, rec) in &library.exclusions {
            g.attach(CouplingKey::Entity(Kind::Recording, rec.into()), item);
        }
        let mut by_album: HashMap<&str, Vec<_>> = HashMap::new();
        for join in &library.answer_joins {
            g.link_chain(Kind::Release, &join.releases);
            g.link_chain(Kind::ReleaseGroup, &join.groups);
            if !join.album.is_empty() {
                by_album
                    .entry(join.album.as_str())
                    .or_default()
                    .extend(&join.groups);
            }
        }
        for groups in by_album.values() {
            g.link_chain(Kind::ReleaseGroup, groups);
        }
        for (idx, (left, right)) in library.noes.apart.iter().enumerate() {
            for &item in left.iter().chain(right) {
                g.attach(CouplingKey::Apart(idx), item);
            }
        }
        let fold_key = |s: &str| {
            if policy.fold_accents {
                fold_accents(s)
            } else {
                s.to_owned()
            }
        };
        for (kind, a, b) in library
            .aliases
            .iter()
            .chain(learned.values().flat_map(|s| s.iter()))
        {
            let (fa, fb) = (fold_key(a), fold_key(b));
            match *kind {
                Kind::Recording => {
                    g.title_aliases
                        .entry(fa.clone())
                        .or_default()
                        .push(fb.clone());
                    g.title_aliases.entry(fb).or_default().push(fa);
                }
                Kind::Artist => {
                    g.artist_aliases
                        .entry(fa.clone())
                        .or_default()
                        .insert(fb.clone());
                    g.artist_aliases.entry(fb).or_default().insert(fa);
                }
                _ => {}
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

#[derive(PartialEq, Eq, Hash, Clone)]
enum ArtistNode {
    Key(ArtistKey),
    Norm(String),
    Words(Vec<String>),
    Row(ArtistIdKey),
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
        let output = resolve_with_context(library, policy, None);
        let mut index = Self::from_coupling(library, policy);
        index.replace_artist_index(output.item_artists, output.artist_stands_for);
        index.item_learned_aliases = output.item_learned_aliases.into_iter().collect();
        index.seeded = true;
        (index, output.resolution)
    }

    /// Whether artist/alias summaries have been seeded from a full resolve.
    pub fn is_seeded(&self) -> bool {
        self.seeded
    }

    /// Seeds artist/alias summaries from an empty-plan full resolve pass.
    pub fn seed_from_full(&mut self, commit_state: ClusterCommitState) {
        self.replace_artist_index(commit_state.item_artists, commit_state.artist_stands_for);
        self.item_learned_aliases = commit_state.item_learned_aliases.into_iter().collect();
        self.seeded = true;
    }

    /// Position of `id` in `library.items`, if present.
    pub fn item_pos(&self, id: SourceItemKey) -> Option<usize> {
        self.item_pos.get(&id).copied()
    }

    /// Refreshes cached `SourceItemKey -> index` positions after `library.items`
    /// grows or re-sorts.
    pub fn refresh_positions(&mut self, library: &Library) {
        self.item_pos = library
            .items
            .iter()
            .enumerate()
            .map(|(seq, item)| (item.id, seq))
            .collect();
    }

    fn index_item(&mut self, item: &Item, library: &Library, policy: &Policy) {
        let keys = item_coupling_keys(item, library);
        for key in &keys {
            self.key_items
                .entry(key.clone())
                .or_default()
                .insert(item.id);
        }
        self.item_keys.insert(item.id, keys);
        if let Some(entry) = item_title_entry(item, policy) {
            self.title_core_items
                .entry(entry.core.clone())
                .or_default()
                .insert(item.id);
            self.title_full_items
                .entry(entry.full.clone())
                .or_default()
                .insert(item.id);
            self.item_titles.insert(item.id, entry);
        }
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
        let mut old_neighbors: BTreeSet<SourceItemKey> = BTreeSet::new();
        let curation = CurationGraph::from_library(library, policy, &self.item_learned_aliases);
        for &id in item_ids {
            if let Some(old_keys) = self.item_keys.remove(&id) {
                for key in old_keys {
                    if let Some(members) = self.key_items.get_mut(&key) {
                        old_neighbors.extend(members.iter().copied().filter(|&o| o != id));
                        members.remove(&id);
                        if members.is_empty() {
                            self.key_items.remove(&key);
                        }
                    }
                }
            }
            if let Some(old_title) = self.item_titles.remove(&id) {
                if let Some(members) = self.title_core_items.get_mut(&old_title.core) {
                    for &other in members.iter().filter(|&&o| o != id) {
                        if self.item_titles.get(&other).is_some_and(|e| {
                            title_pair_may_interact(&old_title, e, policy, &curation.artist_aliases)
                        }) {
                            old_neighbors.insert(other);
                        }
                    }
                    members.remove(&id);
                    if members.is_empty() {
                        self.title_core_items.remove(&old_title.core);
                    }
                }
                if let Some(aliases) = curation.title_aliases.get(&old_title.full) {
                    for alias in aliases {
                        for &other in self
                            .title_full_items
                            .get(alias)
                            .into_iter()
                            .flatten()
                            .filter(|&&o| o != id)
                        {
                            if self.item_titles.get(&other).is_some_and(|e| {
                                title_pair_may_interact(
                                    &old_title,
                                    e,
                                    policy,
                                    &curation.artist_aliases,
                                )
                            }) {
                                old_neighbors.insert(other);
                            }
                        }
                    }
                }
                if let Some(members) = self.title_full_items.get_mut(&old_title.full) {
                    members.remove(&id);
                    if members.is_empty() {
                        self.title_full_items.remove(&old_title.full);
                    }
                }
            }
            if let Some(&pos) = self.item_pos.get(&id)
                && let Some(item) = library.items.get(pos)
            {
                self.index_item(item, library, policy);
            }
        }
        old_neighbors.into_iter().collect()
    }

    fn rebuild_coupling(&mut self, library: &Library, policy: &Policy) {
        self.refresh_positions(library);
        self.item_keys.clear();
        self.key_items.clear();
        self.item_titles.clear();
        self.title_core_items.clear();
        self.title_full_items.clear();
        for item in &library.items {
            self.index_item(item, library, policy);
        }
        self.rebuild_memory_index(library);
    }

    /// Expands Graph B cluster(s) from `seed_items`, `seed_entities`, and any
    /// extra coupling keys (`extra_items`, `extra_groups`) into a self-contained
    /// [`ClusterSlice`] for read-only simulation (`confirm`, `undo`,
    /// `keep_apart`, `preview`).
    pub fn slice_for_simulation(
        &self,
        library: &Library,
        policy: &Policy,
        seed_items: &[SourceItemKey],
        extra_items: &[Item],
        extra_groups: &[&str],
    ) -> ClusterSlice {
        if !self.seeded || library.items.is_empty() {
            return ClusterSlice {
                library: library.clone(),
                scope: DirtyScope {
                    full: true,
                    items: library.items.iter().map(|i| i.id).collect(),
                    entities: HashSet::new(),
                    appearances: HashSet::new(),
                },
                global_seqs: Vec::new(),
                external_artists: Vec::new(),
            };
        }
        let mut extra_keys: Vec<CouplingKey> = extra_items
            .iter()
            .flat_map(|item| item_coupling_keys(item, library))
            .collect();
        for &mbid in extra_groups {
            if !mbid.is_empty() {
                extra_keys.push(CouplingKey::GroupMbid(mbid.to_owned()));
            }
        }
        let Some(ExpandedCluster {
            dirty_items,
            seqs,
            mut scope_entities,
            appearances,
            dirty_artists,
        }) = self.expand_cluster(library, policy, seed_items, &[], &extra_keys)
        else {
            return ClusterSlice {
                library: library.clone(),
                scope: DirtyScope {
                    full: true,
                    items: library.items.iter().map(|i| i.id).collect(),
                    entities: HashSet::new(),
                    appearances: HashSet::new(),
                },
                global_seqs: Vec::new(),
                external_artists: Vec::new(),
            };
        };
        let Some(ext_aliases) = self.external_learned_aliases_for(&dirty_items, &seqs) else {
            return ClusterSlice {
                library: library.clone(),
                scope: DirtyScope {
                    full: true,
                    items: library.items.iter().map(|i| i.id).collect(),
                    entities: HashSet::new(),
                    appearances: HashSet::new(),
                },
                global_seqs: Vec::new(),
                external_artists: Vec::new(),
            };
        };
        let resolved_items: Vec<SourceItemKey> = seqs
            .iter()
            .filter_map(|&seq| library.items.get(seq).map(|item| item.id))
            .collect();
        let (closed_artist_keys, closed_artist_ids, external_artists) =
            self.external_artists_for(library, &dirty_items, &seqs, &dirty_artists);
        scope_entities.extend(closed_artist_ids.iter().map(|&a| (Kind::Artist, a.into())));
        let sub_library = build_sub_library(
            library,
            &seqs,
            &dirty_items,
            &scope_entities,
            &closed_artist_keys,
            &closed_artist_ids,
            &ext_aliases,
        );
        ClusterSlice {
            library: sub_library,
            scope: DirtyScope {
                full: false,
                items: resolved_items,
                entities: scope_entities,
                appearances,
            },
            global_seqs: seqs,
            external_artists,
        }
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
            let mut found_live = false;
            let mut adj: HashMap<ArtistIdKey, Vec<ArtistIdKey>> = HashMap::new();
            for (&s, &d) in &library.artist_merges {
                adj.entry(s).or_default().push(d);
                adj.entry(d).or_default().push(s);
            }
            let mut q: VecDeque<ArtistIdKey> = dirty_artists.iter().copied().collect();
            while let Some(r) = q.pop_front() {
                for &n in adj.get(&r).into_iter().flatten() {
                    if dirty_artists.insert(n) {
                        q.push_back(n);
                    }
                }
            }
            for entry in library
                .artist_keys
                .iter()
                .filter(|e| dirty_artists.contains(&e.artist))
            {
                if let Some(&id) = self
                    .artist_key_items
                    .get(&ArtistKey::from(entry))
                    .and_then(|s| s.first())
                    && self.item_pos.contains_key(&id)
                {
                    dirty_items.insert(id);
                    found_live = true;
                }
            }
            if !found_live {
                return None;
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
                    enqueue_key(
                        CouplingKey::Entity(kind, entity),
                        &mut visited_keys,
                        &mut key_queue,
                    );
                }
                if let Some(entry) = self.item_titles.get(&item_id) {
                    let core_peers = self.title_core_items.get(&entry.core).into_iter().flatten();
                    let alias_peers = curation
                        .title_aliases
                        .get(&entry.full)
                        .into_iter()
                        .flatten()
                        .filter_map(|alias| self.title_full_items.get(alias))
                        .flatten();
                    for &other_id in core_peers.chain(alias_peers) {
                        if !dirty_items.contains(&other_id)
                            && self.item_pos.contains_key(&other_id)
                            && self.item_titles.get(&other_id).is_some_and(|other| {
                                title_pair_may_interact(
                                    entry,
                                    other,
                                    policy,
                                    &curation.artist_aliases,
                                )
                            })
                            && dirty_items.insert(other_id)
                        {
                            item_queue.push_back(other_id);
                        }
                    }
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
        let stale_artist_keys = library.artist_keys_by.is_some()
            || library.artist_keys.iter().any(|e| {
                e.kind == ArtistKeyKind::Name && e.normalizer_version != Some(NORMALIZER_VERSION)
            });
        if force_full || !self.seeded || stale_artist_keys || library.items.is_empty() {
            return self.resolve_full(library, policy);
        }

        let Some(ExpandedCluster {
            dirty_items,
            seqs,
            mut scope_entities,
            appearances,
            dirty_artists,
        }) = self.expand_cluster(library, policy, seed_items, seed_entities, &[])
        else {
            return self.resolve_full(library, policy);
        };
        let Some(ext_aliases) = self.external_learned_aliases_for(&dirty_items, &seqs) else {
            return self.resolve_full(library, policy);
        };
        let resolved_items: Vec<SourceItemKey> = seqs
            .iter()
            .filter_map(|&seq| library.items.get(seq).map(|item| item.id))
            .collect();
        let (closed_artist_keys, closed_artist_ids, external_artists) =
            self.external_artists_for(library, &dirty_items, &seqs, &dirty_artists);
        scope_entities.extend(closed_artist_ids.iter().map(|&a| (Kind::Artist, a.into())));

        let sub_library = build_sub_library(
            library,
            &seqs,
            &dirty_items,
            &scope_entities,
            &closed_artist_keys,
            &closed_artist_ids,
            &ext_aliases,
        );
        let ctx = SubsetContext {
            global_seqs: &seqs,
            external_artists: &external_artists,
        };
        let output = resolve_with_context(&sub_library, policy, Some(&ctx));

        // Parity guard 1: runtime-learned alias shift requires a full pass.
        let old_aliases: BTreeSet<_> = resolved_items
            .iter()
            .filter_map(|id| self.item_learned_aliases.get(id))
            .flatten()
            .cloned()
            .collect();
        let new_aliases: BTreeSet<_> = output
            .item_learned_aliases
            .iter()
            .flat_map(|(_, set)| set.iter().cloned())
            .collect();
        if new_aliases != old_aliases {
            return self.resolve_full(library, policy);
        }

        // Parity guard 2: cross-cluster artist `stands_for` shift requires a full pass.
        for (key, target) in &output.artist_stands_for {
            let has_external = self
                .artist_key_items
                .get(key)
                .is_some_and(|items| items.iter().any(|id| !dirty_items.contains(id)));
            if has_external && self.artist_stands_for.get(key) != Some(target) {
                return self.resolve_full(library, policy);
            }
        }

        ResolvedCluster {
            resolution: output.resolution,
            scope: DirtyScope {
                full: false,
                items: resolved_items,
                entities: scope_entities,
                appearances,
            },
            commit_state: ClusterCommitState {
                item_artists: output.item_artists,
                artist_stands_for: output.artist_stands_for,
                item_learned_aliases: output.item_learned_aliases,
            },
        }
    }

    fn resolve_full(&self, library: &Library, policy: &Policy) -> ResolvedCluster {
        let output = resolve_with_context(library, policy, None);
        let resolved_items: Vec<SourceItemKey> = library.items.iter().map(|i| i.id).collect();
        ResolvedCluster {
            resolution: output.resolution,
            scope: DirtyScope {
                full: true,
                items: resolved_items,
                entities: HashSet::new(),
                appearances: HashSet::new(),
            },
            commit_state: ClusterCommitState {
                item_artists: output.item_artists,
                artist_stands_for: output.artist_stands_for,
                item_learned_aliases: output.item_learned_aliases,
            },
        }
    }

    /// Applies `commit_state` after the SQLite projection transaction commits.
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
            self.replace_artist_index(commit_state.item_artists, commit_state.artist_stands_for);
            self.item_learned_aliases = commit_state.item_learned_aliases.into_iter().collect();
            self.seeded = true;
            return;
        }
        let _ = self.reindex_items(library, policy, &scope.items);
        for &(kind, entity, item) in new_memory {
            let list = self.mem_by_item.entry(item).or_default();
            if !list.contains(&(kind, entity)) {
                list.push((kind, entity));
            }
        }
        let mut updated: HashMap<_, _> = commit_state.item_artists.into_iter().collect();
        let mut updated_aliases: HashMap<_, _> =
            commit_state.item_learned_aliases.into_iter().collect();
        for &item_id in &scope.items {
            if let Some(old) = self.item_mentions.remove(&item_id) {
                for mention in old {
                    if let Some(set) = self.artist_key_items.get_mut(&mention.key) {
                        set.remove(&item_id);
                        if set.is_empty() {
                            self.artist_key_items.remove(&mention.key);
                        }
                    }
                }
            }
            if let Some(new_mentions) = updated.remove(&item_id) {
                self.index_item_mentions(item_id, new_mentions);
            }
            self.item_learned_aliases.remove(&item_id);
            if let Some(set) = updated_aliases.remove(&item_id) {
                self.item_learned_aliases.insert(item_id, set);
            }
        }
        self.artist_stands_for
            .extend(commit_state.artist_stands_for);
    }

    fn replace_artist_index(
        &mut self,
        item_artists: Vec<(SourceItemKey, Vec<ArtistMention>)>,
        artist_stands_for: HashMap<ArtistKey, ArtistKey>,
    ) {
        self.item_mentions.clear();
        self.artist_key_items.clear();
        self.norm_name_keys.clear();
        self.sort_words_keys.clear();
        for (item_id, mentions) in item_artists {
            self.index_item_mentions(item_id, mentions);
        }
        self.artist_stands_for = artist_stands_for;
    }

    fn index_item_mentions(&mut self, item_id: SourceItemKey, mentions: Vec<ArtistMention>) {
        for m in &mentions {
            self.artist_key_items
                .entry(m.key.clone())
                .or_default()
                .insert(item_id);
            let norm = normalize(&m.name);
            self.norm_name_keys
                .entry(norm.clone())
                .or_default()
                .insert(m.key.clone());
            self.sort_words_keys
                .entry(sorted_words(&norm))
                .or_default()
                .insert(m.key.clone());
            if let Some(sort) = &m.sort {
                self.sort_words_keys
                    .entry(sorted_words(&normalize(sort)))
                    .or_default()
                    .insert(m.key.clone());
            }
        }
        self.item_mentions.insert(item_id, mentions);
    }

    /// Collects runtime-learned aliases taught by items *before* the dirty
    /// cluster's first `seq`. Returns `None` (forcing a full pass) if an
    /// external item interleaved inside `first_seq..last_seq` teaches an alias,
    /// since mid-cluster alias arrival depends on global sequence order.
    fn external_learned_aliases_for(
        &self,
        dirty_items: &HashSet<SourceItemKey>,
        seqs: &[usize],
    ) -> Option<Vec<LearnedAlias>> {
        let (Some(&first_seq), Some(&last_seq)) = (seqs.first(), seqs.last()) else {
            return Some(Vec::new());
        };
        let mut prior = Vec::new();
        for (item_id, aliases) in &self.item_learned_aliases {
            if dirty_items.contains(item_id) || aliases.is_empty() {
                continue;
            }
            let Some(&seq) = self.item_pos.get(item_id) else {
                continue;
            };
            if seq < first_seq {
                prior.extend(aliases.iter().cloned());
            } else if seq < last_seq {
                return None;
            }
        }
        Some(prior)
    }

    fn external_artists_for(
        &self,
        library: &Library,
        dirty_items: &HashSet<SourceItemKey>,
        dirty_seqs: &[usize],
        dirty_artists: &HashSet<ArtistIdKey>,
    ) -> (HashSet<ArtistKey>, HashSet<ArtistIdKey>, Vec<ArtistMention>) {
        let mut keys_by_row: HashMap<ArtistIdKey, Vec<ArtistKey>> = HashMap::new();
        let mut row_by_key: HashMap<ArtistKey, ArtistIdKey> = HashMap::new();
        for entry in &library.artist_keys {
            let key = ArtistKey::from(entry);
            keys_by_row
                .entry(entry.artist)
                .or_default()
                .push(key.clone());
            row_by_key.entry(key).or_insert(entry.artist);
        }
        let mut merge_adj: HashMap<ArtistIdKey, Vec<ArtistIdKey>> = HashMap::new();
        for (&src, &dst) in &library.artist_merges {
            merge_adj.entry(src).or_default().push(dst);
            merge_adj.entry(dst).or_default().push(src);
        }

        let mut visited: HashSet<ArtistNode> = HashSet::new();
        let mut queue: VecDeque<ArtistNode> = VecDeque::new();
        let push = |node: ArtistNode, vis: &mut HashSet<ArtistNode>, q: &mut VecDeque<_>| {
            if vis.insert(node.clone()) {
                q.push_back(node);
            }
        };
        let push_text = |text: &str, vis: &mut HashSet<ArtistNode>, q: &mut VecDeque<_>| {
            let norm = normalize(text);
            push(ArtistNode::Words(sorted_words(&norm)), vis, q);
            push(ArtistNode::Norm(norm), vis, q);
        };

        for &row in dirty_artists {
            push(ArtistNode::Row(row), &mut visited, &mut queue);
        }
        let fallbacks = [normalize(VARIOUS), normalize(UNKNOWN)];
        for item in dirty_seqs.iter().filter_map(|&s| library.items.get(s)) {
            let f = &item.facts;
            for mbid in f.artist_mbids.iter().chain(&f.album_artist_mbids) {
                push(
                    ArtistNode::Key(ArtistKey::Mbid(mbid.clone())),
                    &mut visited,
                    &mut queue,
                );
            }
            for text in f
                .artist
                .iter()
                .chain(&f.artists)
                .chain(&f.album_artist)
                .chain(&f.artist_sort)
                .chain(&f.album_artist_sort)
            {
                push_text(text, &mut visited, &mut queue);
            }
            if f.album.is_some() && f.album_artist.is_empty() {
                for fallback in &fallbacks {
                    push(
                        ArtistNode::Key(ArtistKey::Name(fallback.clone())),
                        &mut visited,
                        &mut queue,
                    );
                }
            }
            for m in self.item_mentions.get(&item.id).into_iter().flatten() {
                push(ArtistNode::Key(m.key.clone()), &mut visited, &mut queue);
                push_text(&m.name, &mut visited, &mut queue);
                if let Some(sort) = &m.sort {
                    push(
                        ArtistNode::Words(sorted_words(&normalize(sort))),
                        &mut visited,
                        &mut queue,
                    );
                }
            }
        }

        let mut closed_keys: HashSet<ArtistKey> = HashSet::new();
        let mut closed_rows: HashSet<ArtistIdKey> = HashSet::new();
        while let Some(node) = queue.pop_front() {
            match node {
                ArtistNode::Norm(norm) => {
                    push(
                        ArtistNode::Key(ArtistKey::Name(norm.clone())),
                        &mut visited,
                        &mut queue,
                    );
                    for k in self.norm_name_keys.get(&norm).into_iter().flatten() {
                        push(ArtistNode::Key(k.clone()), &mut visited, &mut queue);
                    }
                }
                ArtistNode::Words(words) => {
                    for k in self.sort_words_keys.get(&words).into_iter().flatten() {
                        push(ArtistNode::Key(k.clone()), &mut visited, &mut queue);
                    }
                }
                ArtistNode::Row(row) => {
                    closed_rows.insert(row);
                    push(
                        ArtistNode::Row(follow_merge(&library.artist_merges, row)),
                        &mut visited,
                        &mut queue,
                    );
                    for &next in merge_adj.get(&row).into_iter().flatten() {
                        push(ArtistNode::Row(next), &mut visited, &mut queue);
                    }
                    for k in keys_by_row.get(&row).into_iter().flatten() {
                        push(ArtistNode::Key(k.clone()), &mut visited, &mut queue);
                    }
                }
                ArtistNode::Key(key) => {
                    if let ArtistKey::Name(name) = &key {
                        push(
                            ArtistNode::Words(sorted_words(name)),
                            &mut visited,
                            &mut queue,
                        );
                        push(ArtistNode::Norm(name.clone()), &mut visited, &mut queue);
                    }
                    if let Some(&row) = row_by_key.get(&key) {
                        push(ArtistNode::Row(row), &mut visited, &mut queue);
                    }
                    for &item_id in self.artist_key_items.get(&key).into_iter().flatten() {
                        for m in self.item_mentions.get(&item_id).into_iter().flatten() {
                            if m.key == key {
                                push_text(&m.name, &mut visited, &mut queue);
                                if let Some(sort) = &m.sort {
                                    push(
                                        ArtistNode::Words(sorted_words(&normalize(sort))),
                                        &mut visited,
                                        &mut queue,
                                    );
                                }
                            }
                        }
                    }
                    closed_keys.insert(key);
                }
            }
        }

        let ext_items: BTreeSet<SourceItemKey> = closed_keys
            .iter()
            .flat_map(|k| self.artist_key_items.get(k).into_iter().flatten().copied())
            .filter(|id| !dirty_items.contains(id))
            .collect();
        let external_mentions = ext_items
            .into_iter()
            .flat_map(|id| self.item_mentions.get(&id).into_iter().flatten())
            .filter(|m| closed_keys.contains(&m.key))
            .cloned()
            .collect();
        (closed_keys, closed_rows, external_mentions)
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
    artist_keys: &HashSet<ArtistKey>,
    artist_ids: &HashSet<ArtistIdKey>,
    prior_learned_aliases: &[LearnedAlias],
) -> Library {
    let mut aliases = library.aliases.clone();
    aliases.extend(prior_learned_aliases.iter().cloned());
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
            .filter(|e| {
                artist_keys.contains(&ArtistKey::from(*e)) || artist_ids.contains(&e.artist)
            })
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
        aliases,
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
mod tests {
    use super::*;
    use crate::extract::Facts;
    use crate::key::{CreditKey, DecisionKey, RecordingKey, ReleaseGroupKey, ReleaseKey};
    use crate::library::{
        Current, ExistingArtistKey, ExistingCredit, ExistingRelease, MetadataEdit, Method, Ref,
    };

    fn item(
        id: i64,
        folder: &str,
        title: &str,
        artist: &str,
        album: &str,
        album_artist: Option<&str>,
        track: i64,
    ) -> Item {
        Item {
            id: SourceItemKey::from_raw(id),
            folder: folder.to_owned(),
            audio: Some(AudioAssetKey::from_raw(id)),
            lossless: true,
            retired: false,
            first_seen_ms: id * 1_000,
            cover: None,
            facts: Facts {
                title: Some(title.to_owned()),
                artist: vec![artist.to_owned()],
                album: Some(album.to_owned()),
                album_artist: album_artist.into_iter().map(str::to_owned).collect(),
                track: Some(track),
                duration_ms: Some(180_000 + id * 1_000),
                ..Facts::default()
            },
            held: Vec::new(),
            current: None,
        }
    }

    /// Simulates applying a `Resolution` onto `Library` (allocating new IDs) so
    /// subsequent incremental passes run against realistic committed state.
    struct SimDb {
        next_id: i64,
        library: Library,
    }

    impl SimDb {
        fn new(items: Vec<Item>) -> Self {
            Self {
                next_id: 100,
                library: Library {
                    items,
                    ..Library::default()
                },
            }
        }

        fn alloc(&mut self) -> i64 {
            let id = self.next_id;
            self.next_id += 1;
            id
        }

        fn apply(&mut self, res: &Resolution) {
            let mut art_ids = Vec::new();
            for a in &res.artists {
                let id = match a.r {
                    Ref::Row(r) => r,
                    Ref::New(_) => ArtistIdKey::from_raw(self.alloc()),
                };
                if let Some((kind, val)) = &a.key {
                    let exists = self
                        .library
                        .artist_keys
                        .iter()
                        .any(|k| k.kind == *kind && k.value == *val && k.artist == id);
                    if !exists {
                        self.library.artist_keys.push(ExistingArtistKey {
                            kind: *kind,
                            value: val.clone(),
                            artist: id,
                            normalizer_version: (*kind == ArtistKeyKind::Name)
                                .then_some(NORMALIZER_VERSION),
                        });
                    }
                }
                art_ids.push(id);
            }
            for c in &res.credits {
                if let Ref::New(_) = c.r {
                    let id = CreditKey::from_raw(self.alloc());
                    let names = c
                        .names
                        .iter()
                        .map(|(idx, name, join)| (art_ids[*idx], name.clone(), join.clone()))
                        .collect();
                    self.library.credits.push(ExistingCredit {
                        id,
                        text: c.text.clone(),
                        names,
                    });
                }
            }
            let rec_ids: Vec<RecordingKey> = res
                .recordings
                .iter()
                .map(|r| match r.r {
                    Ref::Row(row) => row,
                    Ref::New(_) => RecordingKey::from_raw(self.alloc()),
                })
                .collect();
            let grp_ids: Vec<ReleaseGroupKey> = res
                .groups
                .iter()
                .map(|g| match g.r {
                    Ref::Row(row) => row,
                    Ref::New(_) => ReleaseGroupKey::from_raw(self.alloc()),
                })
                .collect();
            for &g in &grp_ids {
                self.library.groups.entry(g).or_default();
            }
            let rel_ids: Vec<ReleaseKey> = res
                .releases
                .iter()
                .map(|r| match r.r {
                    Ref::Row(row) => row,
                    Ref::New(_) => ReleaseKey::from_raw(self.alloc()),
                })
                .collect();
            for (r, &id) in res.releases.iter().zip(&rel_ids) {
                let g = grp_ids[r.group];
                let entry = self.library.releases.entry(id).or_insert(ExistingRelease {
                    chosen_group: None,
                    group: g,
                });
                entry.group = g;
            }
            let app_ids: Vec<TrackKey> = res
                .appearances
                .iter()
                .map(|a| match a.r {
                    Ref::Row(row) => row,
                    Ref::New(_) => TrackKey::from_raw(self.alloc()),
                })
                .collect();
            for (a, &id) in res.appearances.iter().zip(&app_ids) {
                let rec = match a.recording {
                    Ref::Row(r) => r,
                    Ref::New(idx) => rec_ids[idx],
                };
                let rel = a.release.map(|idx| rel_ids[idx]);
                self.library.appearances.insert(id, (rec, rel));
            }
            let by_item: HashMap<SourceItemKey, &crate::library::ItemOut> =
                res.items.iter().map(|i| (i.item, i)).collect();
            for it in &mut self.library.items {
                let Some(out) = by_item.get(&it.id) else {
                    continue;
                };
                if !out.changed {
                    continue;
                }
                let rec = match out.recording.unwrap() {
                    Ref::Row(r) => r,
                    Ref::New(idx) => rec_ids[idx],
                };
                let app = out.appearance.map(|a| match a {
                    Ref::Row(r) => r,
                    Ref::New(idx) => app_ids[idx],
                });
                let dec = out.decision.as_ref().unwrap();
                it.current = Some(Current {
                    recording: rec,
                    appearance: app,
                    method: dec.method,
                    by_user: dec.method == Method::User,
                    needs_review: dec.needs_review,
                    across_albums: dec.evidence.across_albums.is_some(),
                });
            }
        }
    }

    #[test]
    fn dirty_cluster_isolates_compilations_and_matches_full_resolve_on_artists() {
        let mut db = SimDb::new(vec![
            item(1, "r/a1", "Alpha", "Solen", "First", Some("Solen"), 1),
            item(2, "r/a1", "Beta", "Solen", "First", Some("Solen"), 2),
            item(3, "r/a2", "Gamma", "SOLEN", "Second", Some("SOLEN"), 1),
            item(4, "r/a2", "Delta", "Solen", "Second", Some("Solen"), 2),
            item(5, "r/va1", "One", "Artist X", "Comp One", None, 1),
            item(6, "r/va1", "Two", "Artist Y", "Comp One", None, 2),
            item(7, "r/va2", "Three", "Artist Z", "Comp Two", None, 1),
            item(8, "r/va2", "Four", "Artist W", "Comp Two", None, 2),
        ]);
        let policy = Policy::current();
        let (mut index, init_res) = ClusterIndex::build(&db.library, &policy);
        db.apply(&init_res);
        index.rebuild_coupling(&db.library, &policy);

        db.library.items[0].facts.artist = vec!["SOLEN".to_owned()];
        db.library.items[0].facts.album_artist = vec!["SOLEN".to_owned()];
        db.library.items[1].facts.artist = vec!["SOLEN".to_owned()];
        db.library.items[1].facts.album_artist = vec!["SOLEN".to_owned()];
        let seeds = vec![SourceItemKey::from_raw(1), SourceItemKey::from_raw(2)];
        let extra = index.reindex_items(&db.library, &policy, &seeds);
        let mut all_seeds = seeds;
        all_seeds.extend(extra);

        let cluster = index.resolve_dirty(&db.library, &policy, &all_seeds, &[], false);
        assert!(
            !cluster.scope.full,
            "must stay incremental, not full rebuild"
        );
        assert_eq!(
            cluster.scope.items,
            vec![SourceItemKey::from_raw(1), SourceItemKey::from_raw(2)],
            "only album 1 should be in the dirty cluster"
        );

        let full = crate::catalog::resolve(&db.library, &policy);
        let inc_solen = cluster
            .resolution
            .artists
            .iter()
            .find(|a| a.match_name == "solen")
            .unwrap();
        let full_solen = full
            .artists
            .iter()
            .find(|a| a.match_name == "solen")
            .unwrap();
        assert_eq!(
            inc_solen, full_solen,
            "external artist spelling counts must match full rebuild"
        );
        assert_eq!(inc_solen.name, "SOLEN");

        db.apply(&cluster.resolution);
        index.apply_committed(
            &db.library,
            &policy,
            &cluster.scope,
            cluster.commit_state,
            &[],
        );

        let comp1_rel = db
            .library
            .appearances
            .get(&db.library.items[4].current.unwrap().appearance.unwrap())
            .unwrap()
            .1
            .unwrap();
        db.library.edits.push(MetadataEdit {
            decision_id: DecisionKey::from_raw(1),
            kind: Kind::Release,
            entity: comp1_rel.into(),
            field: "album".to_owned(),
            value: "Comp One (Edited)".to_owned(),
        });
        let va_cluster = index.resolve_dirty(
            &db.library,
            &policy,
            &[],
            &[(Kind::Release, comp1_rel.into())],
            false,
        );
        assert!(!va_cluster.scope.full);
        assert_eq!(
            va_cluster.scope.items,
            vec![SourceItemKey::from_raw(5), SourceItemKey::from_raw(6)],
            "second VA compilation must stay isolated"
        );
        let full2 = crate::catalog::resolve(&db.library, &policy);
        let inc_rel = va_cluster
            .resolution
            .releases
            .iter()
            .find(|r| r.r == Ref::Row(comp1_rel))
            .unwrap();
        let full_rel = full2
            .releases
            .iter()
            .find(|r| r.r == Ref::Row(comp1_rel))
            .unwrap();
        assert_eq!(inc_rel.title, full_rel.title);
        assert_eq!(inc_rel.title.as_deref(), Some("Comp One (Edited)"));
    }

    #[test]
    fn dirty_cluster_handles_album_move_without_dropping_old_neighbors() {
        let mut db = SimDb::new(vec![
            item(1, "r/a1", "Alpha", "Band", "Alb1", Some("Band"), 1),
            item(2, "r/a1", "Beta", "Band", "Alb1", Some("Band"), 2),
            item(3, "r/a2", "Gamma", "Band", "Alb2", Some("Band"), 1),
            item(4, "r/a3", "Delta", "Other", "Alb3", Some("Other"), 1),
            item(5, "r/a4", "Eps", "Third", "Alb4", Some("Third"), 1),
            item(6, "r/a5", "Zeta", "Fourth", "Alb5", Some("Fourth"), 1),
        ]);
        let policy = Policy::current();
        let (mut index, init_res) = ClusterIndex::build(&db.library, &policy);
        db.apply(&init_res);
        index.rebuild_coupling(&db.library, &policy);

        db.library.items[1].facts.album = Some("Alb2".to_owned());
        db.library.items[1].folder = "r/a2".to_owned();
        let mut seeds = vec![SourceItemKey::from_raw(2)];
        seeds.extend(index.reindex_items(&db.library, &policy, &seeds));

        let cluster = index.resolve_dirty(&db.library, &policy, &seeds, &[], false);
        assert!(!cluster.scope.full);
        assert_eq!(
            cluster.scope.items,
            vec![
                SourceItemKey::from_raw(1),
                SourceItemKey::from_raw(2),
                SourceItemKey::from_raw(3),
            ],
            "both old album (1) and new album (3) must be in cluster, untouched albums out"
        );
        let full = crate::catalog::resolve(&db.library, &policy);
        for id in [1, 2, 3] {
            let k = SourceItemKey::from_raw(id);
            let inc_out = cluster
                .resolution
                .items
                .iter()
                .find(|i| i.item == k)
                .unwrap();
            let full_out = full.items.iter().find(|i| i.item == k).unwrap();
            assert_eq!(inc_out.recording, full_out.recording);
            assert_eq!(inc_out.changed, full_out.changed);
        }
    }

    #[test]
    fn dirty_cluster_preserves_external_learned_aliases() {
        let mut a1 = item(1, "r/early1", "Intro", "Amber", "EarlyA", Some("Amber"), 1);
        let mut a2 = item(2, "r/early2", "Intro", "Violet", "EarlyB", Some("Violet"), 1);
        a2.audio = a1.audio; // Same audio teaches Amber <-> Violet before items 3 & 4.
        a1.facts.duration_ms = Some(200_000);
        a2.facts.duration_ms = Some(200_000);

        let mut b1 = item(3, "r/late1", "Shared Song", "Amber", "LateA", Some("Amber"), 1);
        let mut b2 = item(4, "r/late2", "Shared Song", "Violet", "LateB", Some("Violet"), 1);
        b1.facts.duration_ms = Some(210_000);
        b2.facts.duration_ms = Some(210_000);

        // Add padding items so the dirty cluster is < 75% of the library.
        let mut items = vec![a1, a2, b1, b2];
        for id in 5..=12 {
            items.push(item(
                id,
                &format!("r/pad{id}"),
                &format!("Pad {id}"),
                &format!("Band {id}"),
                &format!("Album {id}"),
                Some(&format!("Band {id}")),
                1,
            ));
        }

        let mut db = SimDb::new(items);
        let policy = Policy::current();
        let (mut index, init_res) = ClusterIndex::build(&db.library, &policy);
        db.apply(&init_res);
        index.rebuild_coupling(&db.library, &policy);

        // Dirty only item 3; item 4 must still see the externally learned Amber <-> Violet alias.
        let cluster = index.resolve_dirty(
            &db.library,
            &policy,
            &[SourceItemKey::from_raw(3)],
            &[],
            false,
        );
        assert!(!cluster.scope.full);
        assert!(cluster.scope.items.contains(&SourceItemKey::from_raw(4)));
        let full = crate::catalog::resolve(&db.library, &policy);
        for id in [3, 4] {
            let k = SourceItemKey::from_raw(id);
            let inc_out = cluster.resolution.items.iter().find(|i| i.item == k).unwrap();
            let full_out = full.items.iter().find(|i| i.item == k).unwrap();
            assert_eq!(inc_out.recording, full_out.recording);
            assert_eq!(inc_out.changed, full_out.changed);
        }
    }

    #[test]
    fn dirty_cluster_matches_disc_stripped_albums_and_alias_retags() {
        // 1. Policy 3 strips "Disc 1" / "Disc 2" before scoring album penalty.
        let mut d1 = item(1, "r/f1", "Pulse", "Moss", "Field Disc 1", Some("AA One"), 1);
        let mut d2 = item(2, "r/f2", "Pulse", "Moss", "Field Disc 2", Some("AA Two"), 1);
        d1.facts.duration_ms = Some(200_000);
        d2.facts.duration_ms = Some(216_000); // 16s apart -> needs_review only with stripped album
        let mut items = vec![d1, d2];
        for id in 3..=10 {
            items.push(item(
                id,
                &format!("r/p{id}"),
                &format!("Other {id}"),
                &format!("OtherBand {id}"),
                &format!("OtherAlb {id}"),
                Some(&format!("OtherBand {id}")),
                1,
            ));
        }
        let mut db = SimDb::new(items);
        let policy = Policy::current();
        let (mut index, init_res) = ClusterIndex::build(&db.library, &policy);
        db.apply(&init_res);
        index.rebuild_coupling(&db.library, &policy);

        let cluster = index.resolve_dirty(
            &db.library,
            &policy,
            &[SourceItemKey::from_raw(2)],
            &[],
            false,
        );
        assert!(!cluster.scope.full);
        assert!(
            cluster.scope.items.contains(&SourceItemKey::from_raw(1)),
            "disc-stripped same-album title peer must be coupled"
        );
        let full = crate::catalog::resolve(&db.library, &policy);
        for id in [1, 2] {
            let k = SourceItemKey::from_raw(id);
            let inc_out = cluster.resolution.items.iter().find(|i| i.item == k).unwrap();
            let full_out = full.items.iter().find(|i| i.item == k).unwrap();
            assert_eq!(
                inc_out.decision.as_ref().map(|d| d.needs_review),
                full_out.decision.as_ref().map(|d| d.needs_review),
            );
        }

        // 2. Retagging one of two aliased titles must retain the old alias-title peer as dirty.
        let mut x = item(1, "r/x", "Old Name", "Solo", "Solo A", Some("Solo"), 1);
        let mut y = item(2, "r/y", "Alias Name", "Solo", "Solo B", Some("Solo"), 1);
        x.facts.duration_ms = Some(200_000);
        y.facts.duration_ms = Some(200_000);
        let mut alias_items = vec![x, y];
        for id in 3..=10 {
            alias_items.push(item(
                id,
                &format!("r/q{id}"),
                &format!("Pad {id}"),
                &format!("Band {id}"),
                &format!("Alb {id}"),
                Some(&format!("Band {id}")),
                1,
            ));
        }
        let mut db2 = SimDb::new(alias_items);
        db2.library.aliases.push((
            Kind::Recording,
            "old name".to_owned(),
            "alias name".to_owned(),
        ));
        let (mut idx2, init2) = ClusterIndex::build(&db2.library, &policy);
        db2.apply(&init2);
        idx2.rebuild_coupling(&db2.library, &policy);

        db2.library.items[0].facts.title = Some("Unrelated".to_owned());
        let old_neighbors = idx2.reindex_items(&db2.library, &policy, &[SourceItemKey::from_raw(1)]);
        assert!(
            old_neighbors.contains(&SourceItemKey::from_raw(2)),
            "old alias-title neighbor must be returned by reindex_items"
        );
    }
}
