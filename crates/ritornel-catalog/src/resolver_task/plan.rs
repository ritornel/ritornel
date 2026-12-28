//! Pure catalog diffing (`Plan::build`) and authorizer-guarded projection SQL
//! (`Plan::project`).

use std::collections::{BTreeMap, HashMap, HashSet};

use ritornel_domain::key::{
    ArtistIdKey, EntityKey, ImageKey, RecordingKey, ReleaseGroupKey, ReleaseKey, SourceItemKey,
    TrackKey,
};
use ritornel_domain::library::{ArtistKeyKind, Kind, Library, Ref, Resolution, Successor};
use ritornel_domain::normalize::normalize;
use ritornel_domain::{EXTRACTOR_VERSION, NORMALIZER_VERSION};
use ritornel_store::{
    AllocatedEntity, BindingRecord, CatalogDurableDelta, CatalogProjection, HistoryInputs,
    InvalidationSet,
};

use super::resident::{EntityMembers, FactsUpsert, Shown};
use super::{Resolved, versions};
use crate::Error;

pub(super) fn year(date: Option<&str>) -> Option<u32> {
    date?.get(..4)?.parse().ok()
}

fn same_ref<T: Copy + Eq>(wanted: Option<Ref<T>>, held: Option<T>) -> bool {
    match wanted {
        None => held.is_none(),
        Some(Ref::Row(row)) => held == Some(row),
        Some(Ref::New(_)) => false,
    }
}

/// Whether `needle` already appears in `haystack` without splitting a word at
/// either end, so both substring and short word-start searches already find it.
fn contains_whole(haystack: &str, needle: &str) -> bool {
    let left_word = needle.chars().next().is_some_and(char::is_alphanumeric);
    let right_word = needle
        .chars()
        .next_back()
        .is_some_and(char::is_alphanumeric);
    haystack.match_indices(needle).any(|(start, _)| {
        let before_ok = !left_word
            || haystack
                .get(..start)
                .and_then(|before| before.chars().next_back())
                .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = !right_word
            || haystack
                .get(start + needle.len()..)
                .and_then(|after| after.chars().next())
                .is_none_or(|c| !c.is_alphanumeric());
        before_ok && after_ok
    })
}

/// Builds the folded `search_text.artist` value for each credit in
/// `resolution`: the credit's historical display text followed on separate
/// lines by each credited artist's distinct current display name (following
/// artist merge successors) that is not already present as a whole name.
fn credit_search_artists(resolution: &Resolution) -> Vec<String> {
    let fold = crate::list::fold::fold;
    let artist_by_row: HashMap<i64, usize> = resolution
        .artists
        .iter()
        .enumerate()
        .filter_map(|(i, a)| a.r.row().map(|row| (row.raw(), i)))
        .collect();
    let artist_successor: HashMap<i64, usize> = resolution
        .successors
        .iter()
        .filter(|s| s.kind == Kind::Artist)
        .filter_map(|s| {
            let target = match s.successor {
                Ref::Row(row) => *artist_by_row.get(&row.raw())?,
                Ref::New(at) => at,
            };
            Some((s.entity.row()?.raw(), target))
        })
        .collect();
    let artist_names: Vec<String> = resolution
        .artists
        .iter()
        .map(|a| {
            let current =
                a.r.row()
                    .and_then(|row| artist_successor.get(&row.raw()).copied())
                    .and_then(|idx| resolution.artists.get(idx))
                    .unwrap_or(a);
            fold(&current.name)
        })
        .collect();

    resolution
        .credits
        .iter()
        .map(|credit| {
            let mut text = fold(&credit.text);
            let mut extras: Vec<&str> = Vec::new();
            for &(artist_idx, _, _) in &credit.names {
                let Some(name) = artist_names.get(artist_idx).map(String::as_str) else {
                    continue;
                };
                if !name.is_empty() && !contains_whole(&text, name) && !extras.contains(&name) {
                    extras.push(name);
                }
            }
            for name in extras {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(name);
            }
            text
        })
        .collect()
}

/// Diff between a [`Resolution`] and [`Shown`].
#[derive(Debug)]
pub(crate) struct Plan {
    resolution: Resolution,
    item_retired: Vec<bool>,
    existing_appearances: HashMap<TrackKey, (RecordingKey, Option<ReleaseKey>)>,
    existing_release_groups: HashMap<ReleaseKey, ReleaseGroupKey>,
    disagreed_releases: HashSet<ReleaseKey>,
    facts_upserts: Vec<FactsUpsert>,
    wipe_display: bool,
    artists: Vec<bool>,
    recordings: Vec<bool>,
    groups: Vec<bool>,
    group_shows: Vec<bool>,
    releases: Vec<bool>,
    appearances: Vec<bool>,
    app_tile_dirty: Vec<bool>,
    search: Vec<Option<(String, String, String)>>,
    unsearchable: Vec<TrackKey>,
    rekeyed: Vec<(ArtistIdKey, Option<String>)>,
    artist_key_writes: Vec<(usize, ArtistKeyKind, String)>,
    stale_artist_key_deletes: Vec<(ArtistIdKey, String)>,
    successors_changed: bool,
    regrouped: bool,
    /// Whether every list column is projected again, and not only what changed: a
    /// redirect moves all that credits its artist, and an earlier version may have
    /// filed by other rules.
    relists: bool,
    old_successors: HashMap<EntityKey, EntityKey>,
    before_live: EntityMembers,
    stale_projected: Vec<(Kind, EntityKey)>,
    emptied_entities: HashSet<(Kind, EntityKey)>,
    unrecorded_empties: EntityMembers,
    departed_artists: Vec<i64>,
    returning_artists: Vec<i64>,
    recredited_artists: Vec<i64>,
    history: HistoryInputs,
    versions: bool,
    meta_stale: bool,
    resolver: i64,
    /// See [`ExplicitMode::Resolve`](super::worker::ExplicitMode::Resolve).
    pub(super) founding_after: Option<i64>,
}

#[cfg(feature = "test-helpers")]
#[derive(Debug)]
pub struct StagedPlan {
    pub(super) plan: Plan,
    pub(super) catalog_revision: i64,
}

/// Concrete IDs emitted by projection SQL so resident RAM advances only after commit.
pub(super) struct CommittedPatch {
    pub(super) resolved: Resolved,
    pub(super) resolution: Resolution,
    pub(super) artist_rows: Vec<i64>,
    pub(super) credit_rows: Vec<i64>,
    pub(super) recording_rows: Vec<i64>,
    pub(super) group_rows: Vec<i64>,
    pub(super) release_rows: Vec<i64>,
    pub(super) appearance_rows: Vec<i64>,
    pub(super) search_updates: Vec<(TrackKey, (String, String, String))>,
    pub(super) unsearchable: Vec<TrackKey>,
    pub(super) resolved_successors: BTreeMap<i64, (&'static str, i64)>,
    pub(super) after_live: EntityMembers,
    pub(super) rekeyed: Vec<(ArtistIdKey, Option<String>)>,
    pub(super) wipe_display: bool,
}

impl Plan {
    /// Builds a catalog plan from a [`Resolution`] against [`Shown`].
    pub(crate) fn new(
        resolution: Resolution,
        library: &Library,
        shown: &Shown,
        resolver: i64,
    ) -> Self {
        Self::build(resolution, library, shown, resolver, Vec::new(), false)
    }

    pub(super) fn build(
        resolution: Resolution,
        library: &Library,
        shown: &Shown,
        resolver: i64,
        facts_upserts: Vec<FactsUpsert>,
        wipe_display: bool,
    ) -> Self {
        let credit = |at: Option<usize>| at.and_then(|i| resolution.credits.get(i)).map(|c| c.r);
        let release = |at: Option<usize>| at.and_then(|i| resolution.releases.get(i)).map(|r| r.r);

        // What history reads of rows that stay, alongside what is shown:
        // credits, release groups, the titles of releases and the names of
        // artists.
        let mut history = HistoryInputs::default();
        // Whether anything is credited to others than it was, or of another album.
        let mut regrouped = false;
        let artists = resolution
            .artists
            .iter()
            .map(|o| {
                let held = o.r.row().and_then(|r| shown.artists.get(&r));
                let old = held.and_then(|(name, ..)| name.as_deref());
                if old != Some(o.name.as_str()) {
                    let names = old.into_iter().chain([o.name.as_str()]);
                    history.names.extend(names.map(str::to_owned));
                }
                wipe_display
                    || held
                        != Some(&(
                            Some(o.name.clone()),
                            Some(o.sort_name.clone()),
                            Some(o.match_name.clone()),
                        ))
            })
            .collect();
        let recordings = resolution
            .recordings
            .iter()
            .map(|o| {
                let held = o.r.row().and_then(|r| shown.recordings.get(&r));
                if let Some(r) = o.r.row()
                    && held.is_none_or(|(_, c)| o.projected && !same_ref(credit(o.credit), *c))
                {
                    regrouped = true;
                    history.entities.push(r.raw());
                }
                match held {
                    Some((t, c)) => {
                        o.projected
                            && (wipe_display || *t != o.title || !same_ref(credit(o.credit), *c))
                    }
                    None => true,
                }
            })
            .collect();
        let (mut groups, mut group_shows) = (Vec::new(), Vec::new());
        for o in &resolution.groups {
            let marks =
                serde_json::to_string(&o.secondary_types).unwrap_or_else(|_| "[]".to_owned());
            match (!wipe_display)
                .then(|| o.r.row().and_then(|r| shown.groups.get(&r)))
                .flatten()
            {
                Some((k, m, d, y, s, p)) => {
                    let presentation_changed = *p != o.presentation;
                    if presentation_changed && let Some(r) = o.r.row() {
                        history.entities.push(r.raw());
                    }
                    groups.push(
                        *k != o.primary_type
                            || *m != marks
                            || *d != o.first_date
                            || *y != o.first_year
                            || presentation_changed,
                    );
                    group_shows.push(!same_ref(release(o.display_release), *s));
                }
                None => {
                    groups.push(true);
                    group_shows.push(o.display_release.is_some());
                }
            }
        }
        let mut recredited_artists = Vec::new();
        let releases = resolution
            .releases
            .iter()
            .map(|o| {
                let grp = resolution.groups.get(o.group).map(|g| g.r);
                let held = o.r.row().and_then(|r| shown.releases.get(&r));
                if let Some(r) = o.r.row() {
                    let was = held.and_then(|(_, _, c, ..)| *c);
                    let recredited = held.is_some() && !same_ref(credit(o.credit), was);
                    let is_moved = held.is_none_or(|(of, ..)| !same_ref(grp, Some(*of)));
                    regrouped |= recredited || is_moved;
                    if recredited {
                        history.credits.extend(was.map(|c| c.raw()));
                        if let Some(c) = was
                            && let Ok(i) = library.credits.binary_search_by_key(&c, |x| x.id)
                            && let Some(cr) = library.credits.get(i)
                        {
                            recredited_artists.extend(cr.names.iter().map(|n| n.0.raw()));
                        }
                    }
                    if recredited || is_moved || held.is_some_and(|(_, t, ..)| *t != o.title) {
                        history.entities.push(r.raw());
                    }
                }
                if wipe_display {
                    return true;
                }
                match held {
                    Some((hg, t, c, d, y, p)) => {
                        !same_ref(grp, Some(*hg))
                            || *t != o.title
                            || !same_ref(credit(o.credit), *c)
                            || *d != o.date
                            || *y != o.year
                            || *p != o.picture
                    }
                    None => true,
                }
            })
            .collect();
        let (mut appearances, mut app_tile_dirty, mut search) =
            (Vec::new(), Vec::new(), Vec::new());
        let fold = crate::list::fold::fold;
        let credit_search = credit_search_artists(&resolution);
        for o in &resolution.appearances {
            let held = o.r.row().and_then(|r| shown.appearances.get(&r));
            if let Some(r) = o.r.row()
                && held.is_none_or(|(_, c, ..)| !same_ref(credit(o.credit), *c))
            {
                regrouped = true;
                history.entities.push(r.raw());
            }
            appearances.push(
                wipe_display
                    || match held {
                        Some((t, c, d, tr, dur, add)) => {
                            *t != o.title
                                || !same_ref(credit(o.credit), *c)
                                || *d != o.disc
                                || *tr != o.track
                                || *dur != o.duration_ms
                                || *add != o.added_at_ms
                        }
                        None => true,
                    },
            );
            app_tile_dirty.push(
                wipe_display
                    || held.is_none_or(|(_, c, _, _, _, add)| {
                        !same_ref(credit(o.credit), *c) || *add != o.added_at_ms
                    }),
            );
            let text = (
                fold(o.title.as_deref().unwrap_or_default()),
                o.credit
                    .and_then(|i| credit_search.get(i))
                    .cloned()
                    .unwrap_or_default(),
                o.release
                    .and_then(|i| resolution.releases.get(i))
                    .and_then(|r| r.title.as_deref())
                    .map(fold)
                    .unwrap_or_default(),
            );
            let indexed = (!wipe_display)
                .then(|| o.r.row().and_then(|r| shown.search.get(&r)))
                .flatten();
            search.push((indexed != Some(&text)).then_some(text));
        }

        let bound: HashSet<TrackKey> = resolution
            .items
            .iter()
            .filter_map(|i| i.appearance.and_then(Ref::row))
            .collect();
        let mut unsearchable: Vec<TrackKey> = if wipe_display {
            Vec::new()
        } else {
            shown
                .search
                .keys()
                .filter(|r| !bound.contains(r))
                .copied()
                .collect()
        };
        unsearchable.sort_unstable();

        let old_successors = shown.successors.clone();
        let successors_changed = resolution.successors.len() != old_successors.len()
            || resolution
                .successors
                .iter()
                .any(|s| match (s.entity, s.successor) {
                    (Ref::Row(entity), Ref::Row(target)) => {
                        old_successors.get(&entity) != Some(&target)
                    }
                    _ => true,
                });

        let artist_successors: HashMap<EntityKey, Ref<EntityKey>> = resolution
            .successors
            .iter()
            .filter(|s| s.kind == Kind::Artist)
            .filter_map(|s| Some((s.entity.row()?, s.successor)))
            .collect();
        // Each artist has the redirect they had, or none and had none.
        let artist_successors_changed = successors_changed
            && shown.artists.keys().any(|&row| {
                let row = EntityKey::from(row);
                artist_successors.get(&row).copied()
                    != old_successors.get(&row).copied().map(Ref::Row)
            });

        // A file whose mark for review alone is another is where it was.
        let mut files = library.items.iter().zip(&resolution.items);
        regrouped |= successors_changed
            || files.any(|(was, is)| {
                let at = was
                    .current
                    .map(|of| (Ref::Row(of.recording), of.appearance.map(Ref::Row)));
                is.changed && at != is.recording.map(|of| (of, is.appearance))
            })
            || resolution.credits.iter().any(|c| c.r.row().is_none());

        history.everything = wipe_display || successors_changed;

        let mut artist_key_writes = Vec::new();
        let mut stale_artist_key_deletes = Vec::new();
        let mut reached_keyed = HashSet::new();
        let existing_keys: HashMap<(ArtistKeyKind, &str), (ArtistIdKey, Option<i64>)> = library
            .artist_keys
            .iter()
            .map(|e| ((e.kind, e.value.as_str()), (e.artist, e.normalizer_version)))
            .collect();
        for (idx, out) in resolution.artists.iter().enumerate() {
            let Some((kind, value)) = &out.key else {
                continue;
            };
            if value.is_empty() {
                continue;
            }
            let expected_ver = (*kind == ArtistKeyKind::Name).then_some(NORMALIZER_VERSION);
            let already = out.r.row().is_some_and(|r| {
                existing_keys.get(&(*kind, value.as_str())) == Some(&(r, expected_ver))
            });
            if !already {
                artist_key_writes.push((idx, *kind, value.clone()));
            }
            if let Ref::Row(row) = out.r {
                reached_keyed.insert(row);
            }
        }
        let mut rekeyed = Vec::new();
        for e in &library.artist_keys {
            if e.kind == ArtistKeyKind::Name
                && reached_keyed.contains(&e.artist)
                && e.normalizer_version != Some(NORMALIZER_VERSION)
            {
                stale_artist_key_deletes.push((e.artist, e.value.clone()));
            }
        }
        if library.artist_keys.iter().any(|e| {
            e.kind == ArtistKeyKind::Name && e.normalizer_version != Some(NORMALIZER_VERSION)
        }) {
            let mut held: HashSet<&str> = resolution
                .artists
                .iter()
                .filter(|o| o.key.is_some())
                .map(|o| o.match_name.as_str())
                .chain(library.artist_keys.iter().filter_map(|e| {
                    (e.kind == ArtistKeyKind::Name
                        && e.normalizer_version == Some(NORMALIZER_VERSION))
                    .then_some(e.value.as_str())
                }))
                .collect();
            let edited: HashSet<ArtistIdKey> = library
                .edits
                .iter()
                .filter(|e| e.kind == Kind::Artist && e.field == "name")
                .map(|e| ArtistIdKey::from_raw(e.entity.raw()))
                .collect();
            let left: Vec<_> = library
                .artist_keys
                .iter()
                .filter(|e| {
                    e.kind == ArtistKeyKind::Name
                        && !reached_keyed.contains(&e.artist)
                        && e.normalizer_version != Some(NORMALIZER_VERSION)
                })
                .map(|e| {
                    let ver = e.normalizer_version.or(library.artist_keys_by);
                    let name = shown
                        .artists
                        .get(&e.artist)
                        .and_then(|(n, _, _)| n.as_deref())
                        .filter(|n| {
                            !edited.contains(&e.artist)
                                && ver
                                    .and_then(|v| ritornel_domain::normalize::normalize_by(v, n))
                                    .as_ref()
                                    == Some(&e.value)
                        });
                    (e.artist, &e.value, name.map(normalize))
                })
                .collect();
            let mut wanted: HashMap<&str, usize> = HashMap::new();
            for (_, _, key) in &left {
                if let Some(k) = key {
                    *wanted.entry(k.as_str()).or_default() += 1;
                }
            }
            for (row, stored, key) in &left {
                stale_artist_key_deletes.push((*row, (*stored).clone()));
                let key = key.as_ref().filter(|k| {
                    !k.is_empty()
                        && !held.contains(k.as_str())
                        && wanted.get(k.as_str()) == Some(&1)
                });
                if let Some(k) = key {
                    held.insert(k.as_str());
                }
                rekeyed.push((*row, key.cloned()));
            }
        }

        let retired_by_id: HashMap<SourceItemKey, bool> =
            library.items.iter().map(|i| (i.id, i.retired)).collect();
        let item_retired = resolution
            .items
            .iter()
            .map(|o| retired_by_id.get(&o.item).copied().unwrap_or(false))
            .collect();
        let before_live = shown.live_members.clone();
        let stale_projected = shown.stale_projected.clone();
        let emptied_entities = library.emptied_memory.keys().copied().collect();
        let unrecorded_empties = shown.unrecorded_empties.clone();
        let existing_appearances = library.appearances.clone();
        let existing_release_groups = library
            .releases
            .iter()
            .map(|(&r, e)| (r, e.group))
            .collect();

        let after_artists: HashSet<_> = resolution
            .artists
            .iter()
            .filter_map(|o| o.r.row())
            .filter(|&row| !artist_successors.contains_key(&row.into()))
            .collect();
        let raw_diff = |a: &HashSet<ArtistIdKey>, b: &HashSet<ArtistIdKey>| -> Vec<i64> {
            a.iter()
                .filter(|k| !b.contains(k))
                .map(|k| k.raw())
                .collect()
        };
        let departed_artists = raw_diff(&shown.live_artists, &after_artists);
        let returning_artists = raw_diff(&after_artists, &shown.live_artists);
        let mut plan = Self {
            resolution,
            item_retired,
            existing_appearances,
            existing_release_groups,
            disagreed_releases: shown.disagreed_releases.clone(),
            facts_upserts,
            wipe_display,
            artists,
            recordings,
            groups,
            group_shows,
            releases,
            appearances,
            app_tile_dirty,
            search,
            unsearchable,
            rekeyed,
            artist_key_writes,
            stale_artist_key_deletes,
            successors_changed,
            regrouped,
            relists: artist_successors_changed,
            old_successors,
            before_live,
            stale_projected,
            emptied_entities,
            unrecorded_empties,
            departed_artists,
            returning_artists,
            recredited_artists,
            history,
            versions: false,
            meta_stale: false,
            resolver,
            founding_after: None,
        };
        let stale = shown
            .versions
            .as_ref()
            .is_some_and(|s| *s != versions(resolver));
        let meta_stale = shown.normalizer_version != ritornel_store::NORMALIZER_VERSION
            || shown.derived_schema_version != ritornel_store::DERIVED_SCHEMA_VERSION;
        plan.relists |= stale;
        plan.versions = stale || (shown.versions.is_none() && !plan.is_empty());
        plan.meta_stale = meta_stale;
        plan
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.changes_shown()
            && !self.wipe_display
            && self.facts_upserts.is_empty()
            && !self.versions
            && !self.meta_stale
            && self.stale_projected.is_empty()
            && self.unrecorded_empties.is_empty()
            && self.rekeyed.is_empty()
            && self.artist_key_writes.is_empty()
            && self.stale_artist_key_deletes.is_empty()
            && self.disagreed_releases.is_empty()
    }

    /// Whether any file, album or credit is of another than it was: what the matches and
    /// disc sets decide. What is shown of each is by its files alone.
    pub(crate) fn regroups(&self) -> bool {
        self.regrouped
    }

    pub(crate) fn changes_shown(&self) -> bool {
        let any = |flags: &[bool]| flags.iter().any(|f| *f);
        self.regrouped
            || self.resolution.items.iter().any(|i| i.changed)
            || any(&self.artists)
            || any(&self.recordings)
            || any(&self.groups)
            || any(&self.group_shows)
            || any(&self.releases)
            || any(&self.appearances)
            || self.search.iter().any(Option::is_some)
            || !self.unsearchable.is_empty()
    }

    pub(super) fn new_entities(&self) -> Vec<&'static str> {
        fn count_new<T, K: Copy>(list: &[T], r: impl Fn(&T) -> Ref<K>) -> usize {
            list.iter().filter(|o| r(o).row().is_none()).count()
        }
        let r = &self.resolution;
        [
            (Kind::Artist, count_new(&r.artists, |o| o.r)),
            (Kind::Recording, count_new(&r.recordings, |o| o.r)),
            (Kind::ReleaseGroup, count_new(&r.groups, |o| o.r)),
            (Kind::Release, count_new(&r.releases, |o| o.r)),
            (Kind::TrackAppearance, count_new(&r.appearances, |o| o.r)),
        ]
        .into_iter()
        .flat_map(|(k, n)| std::iter::repeat_n(k.entity_kind(), n))
        .collect()
    }

    /// Executes derived catalog SQL under the projection write authorizer and
    /// builds the typed [`CatalogDurableDelta`] for store-owned commit.
    pub(super) fn project(
        self,
        projection: &CatalogProjection<'_>,
        allocated: &[AllocatedEntity],
        progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    ) -> Result<(CommittedPatch, CatalogDurableDelta), Error> {
        let (conn, rev) = (projection, projection.rev());
        let mut done = Resolved::default();
        let mut created_entities: Vec<(Kind, EntityKey)> = Vec::new();
        let mut created_any = false;
        let mut alloc_cursor = 0usize;
        let missing = || Error::Corrupt("a resolution that names an entry it does not have");
        let mut next_alloc = || -> Result<AllocatedEntity, Error> {
            let entry = allocated.get(alloc_cursor).copied().ok_or_else(missing)?;
            alloc_cursor += 1;
            Ok(entry)
        };

        if !self.facts_upserts.is_empty() {
            let mut stmt = conn.prepare_cached(
                "INSERT INTO source_item_facts
                   (revision_id, extractor_version, claims_json, has_mbid,
                    has_original_date_year, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (revision_id) DO UPDATE SET
                   extractor_version = excluded.extractor_version,
                   claims_json = excluded.claims_json,
                   has_mbid = excluded.has_mbid,
                   has_original_date_year = excluded.has_original_date_year,
                   rev = excluded.rev",
            )?;
            let mut gains = conn.prepare_cached(crate::replay_gain::KEEP)?;
            for f in &self.facts_upserts {
                stmt.execute((
                    f.revision_id,
                    EXTRACTOR_VERSION,
                    &f.claims_json,
                    f.has_mbid,
                    f.has_original_date_year,
                    rev,
                ))?;
                if let Some(tags) = f.gain {
                    crate::replay_gain::keep(&mut gains, f.revision_id, tags, rev)?;
                }
            }
        }

        if self.wipe_display {
            wipe_live_display(conn, rev)?;
        }

        let mut slot = |kind: Kind,
                        row: Option<i64>,
                        dirty: bool|
         -> Result<(i64, bool, Option<[u8; 16]>), Error> {
            match row {
                Some(id) => {
                    if dirty {
                        done.displayed += 1;
                    }
                    Ok((id, dirty, None))
                }
                None => {
                    let e = next_alloc()?;
                    if kind != Kind::Artist {
                        created_entities.push((kind, EntityKey::from_raw(e.id)));
                    }
                    created_any = true;
                    Ok((e.id, true, Some(*e.public_id.as_bytes())))
                }
            }
        };

        let res = &self.resolution;
        let mut artist_stmt = conn.prepare_cached(
            "INSERT INTO artist (id, public_uuid, display_name, display_sort_name, match_name, rev)
             VALUES (?1, coalesce(?2, (SELECT public_uuid FROM entity WHERE id = ?1)),
                     ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET display_name = excluded.display_name,
               display_sort_name = excluded.display_sort_name, match_name = excluded.match_name,
               rev = excluded.rev",
        )?;
        let mut artist_rows = Vec::with_capacity(res.artists.len());
        for (o, &dirty) in res.artists.iter().zip(&self.artists) {
            let (row, write, uuid) = slot(Kind::Artist, o.r.row().map(ArtistIdKey::raw), dirty)?;
            if write {
                artist_stmt.execute((row, uuid, &o.name, &o.sort_name, &o.match_name, rev))?;
            }
            artist_rows.push(row);
        }
        for (row, key) in &self.rekeyed {
            conn.prepare_cached("UPDATE artist SET match_name = ?2, rev = ?3 WHERE id = ?1")?
                .execute((row.raw(), key, rev))?;
        }

        let mut credit_rows = Vec::with_capacity(res.credits.len());
        for o in &res.credits {
            let row = match o.r {
                Ref::Row(r) => r.raw(),
                Ref::New(_) => {
                    conn.prepare_cached(
                        "INSERT INTO artist_credit (display_text, rev) VALUES (?1, ?2)",
                    )?
                    .execute((&o.text, rev))?;
                    let id = conn.last_insert_rowid();
                    let mut ins = conn.prepare_cached(
                        "INSERT INTO artist_credit_name
                           (artist_credit_id, position, artist_id, credited_name, join_phrase, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )?;
                    for (pos, (artist, name, join)) in o.names.iter().enumerate() {
                        ins.execute((
                            id,
                            pos as i64,
                            artist_rows.get(*artist).ok_or_else(missing)?,
                            name,
                            join,
                            rev,
                        ))?;
                    }
                    id
                }
            };
            credit_rows.push(row);
        }
        let credit = |at: Option<usize>| {
            at.map(|i| credit_rows.get(i).copied().ok_or_else(missing))
                .transpose()
        };

        let mut rec_stmt = conn.prepare_cached(
            "INSERT INTO recording (id, public_uuid, display_title, display_artist_credit_id, rev)
             VALUES (?1, coalesce(?2, (SELECT public_uuid FROM entity WHERE id = ?1)), ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET display_title = excluded.display_title,
               display_artist_credit_id = excluded.display_artist_credit_id, rev = excluded.rev",
        )?;
        let mut recording_rows = Vec::with_capacity(res.recordings.len());
        for (o, &dirty) in res.recordings.iter().zip(&self.recordings) {
            let (row, write, uuid) =
                slot(Kind::Recording, o.r.row().map(RecordingKey::raw), dirty)?;
            if write {
                rec_stmt.execute((row, uuid, &o.title, credit(o.credit)?, rev))?;
                if uuid.is_some() {
                    done.recordings += 1;
                }
            }
            recording_rows.push(row);
        }
        let mut emitted_recs: HashSet<i64> = recording_rows.iter().copied().collect();
        let recording = |r: Ref<RecordingKey>| match r {
            Ref::Row(row) => Ok(row.raw()),
            Ref::New(at) => recording_rows.get(at).copied().ok_or_else(missing),
        };

        let mut grp_stmt = conn.prepare_cached(
            "INSERT INTO release_group (id, public_uuid, display_primary_type,
                    display_secondary_types_json, display_first_date,
                    display_first_year, presentation, rev)
             VALUES (?1, coalesce(?2, (SELECT public_uuid FROM entity WHERE id = ?1)),
                     ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET display_primary_type = excluded.display_primary_type,
               display_secondary_types_json = excluded.display_secondary_types_json,
               display_first_date = excluded.display_first_date,
               display_first_year = excluded.display_first_year,
               presentation = excluded.presentation, rev = excluded.rev",
        )?;
        let mut group_rows = Vec::with_capacity(res.groups.len());
        for (o, &dirty) in res.groups.iter().zip(&self.groups) {
            let marks = serde_json::to_string(&o.secondary_types)?;
            let (row, write, uuid) = slot(
                Kind::ReleaseGroup,
                o.r.row().map(ReleaseGroupKey::raw),
                dirty,
            )?;
            if write {
                grp_stmt.execute((
                    row,
                    uuid,
                    &o.primary_type,
                    &marks,
                    &o.first_date,
                    o.first_year,
                    &o.presentation,
                    rev,
                ))?;
            }
            group_rows.push(row);
        }

        let mut rel_stmt = conn.prepare_cached(
            "INSERT INTO release (id, public_uuid, release_group_id, display_title,
                    display_artist_credit_id, display_date, display_year, display_image_id, rev)
             VALUES (?1, coalesce(?2, (SELECT public_uuid FROM entity WHERE id = ?1)),
                     ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET release_group_id = excluded.release_group_id,
               display_title = excluded.display_title,
               display_artist_credit_id = excluded.display_artist_credit_id,
               display_date = excluded.display_date, display_year = excluded.display_year,
               display_image_id = excluded.display_image_id, rev = excluded.rev",
        )?;
        let mut release_rows = Vec::with_capacity(res.releases.len());
        let mut release_group_of_rel = HashMap::new();
        for (o, &dirty) in res.releases.iter().zip(&self.releases) {
            let group = group_rows.get(o.group).copied().ok_or_else(missing)?;
            let (row, write, uuid) = slot(Kind::Release, o.r.row().map(ReleaseKey::raw), dirty)?;
            if write {
                rel_stmt.execute((
                    row,
                    uuid,
                    group,
                    &o.title,
                    credit(o.credit)?,
                    &o.date,
                    o.year,
                    o.picture.map(ImageKey::raw),
                    rev,
                ))?;
                if uuid.is_some() {
                    done.releases += 1;
                }
            }
            release_group_of_rel.insert(row, group);
            release_rows.push(row);
        }
        let release = |at: Option<usize>| {
            at.map(|i| release_rows.get(i).copied().ok_or_else(missing))
                .transpose()
        };
        for ((o, &row), &dirty) in res.groups.iter().zip(&group_rows).zip(&self.group_shows) {
            if dirty {
                conn.prepare_cached(
                    "UPDATE release_group SET display_release_id = ?2, rev = ?3 WHERE id = ?1",
                )?
                .execute((row, release(o.display_release)?, rev))?;
            }
        }

        let mut emitted_groups: HashSet<i64> = group_rows.iter().copied().collect();
        let mut emitted_releases: HashSet<i64> = release_rows.iter().copied().collect();
        let mut ensure_group = |gid: i64| -> Result<(), Error> {
            if emitted_groups.insert(gid) {
                conn.prepare_cached(
                    "INSERT INTO release_group (id, public_uuid, rev)
                     VALUES (?1, (SELECT public_uuid FROM entity WHERE id = ?1), ?2)
                     ON CONFLICT(id) DO NOTHING",
                )?
                .execute((gid, rev))?;
            }
            Ok(())
        };

        let mut track_stmt = conn.prepare_cached(
            "INSERT INTO track (id, public_uuid, recording_id, release_id, display_title,
                    display_artist_credit_id, display_disc_number, display_track_number,
                    display_duration_ms, display_added_at_ms, rev)
             VALUES (?1, coalesce(?2, (SELECT public_uuid FROM entity WHERE id = ?1)),
                     ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET
               display_title = excluded.display_title,
               display_artist_credit_id = excluded.display_artist_credit_id,
               display_disc_number = excluded.display_disc_number,
               display_track_number = excluded.display_track_number,
               display_duration_ms = excluded.display_duration_ms,
               display_added_at_ms = excluded.display_added_at_ms, rev = excluded.rev",
        )?;
        let mut ensure_rec = |rec_id: i64| -> Result<(), Error> {
            if emitted_recs.insert(rec_id) {
                conn.prepare_cached(
                    "INSERT INTO recording (id, public_uuid, rev)
                     VALUES (?1, (SELECT public_uuid FROM entity WHERE id = ?1), ?2)
                     ON CONFLICT(id) DO NOTHING",
                )?
                .execute((rec_id, rev))?;
            }
            Ok(())
        };
        let app_rec = |app_id: i64, fallback: i64| {
            self.existing_appearances
                .get(&TrackKey::from_raw(app_id))
                .map_or(fallback, |&(r, _)| r.raw())
        };
        let app_rel = |app_id: i64, fallback: Option<i64>| {
            self.existing_appearances
                .get(&TrackKey::from_raw(app_id))
                .map_or(fallback, |&(_, r)| r.map(ReleaseKey::raw))
        };
        let mut appearance_rows = Vec::with_capacity(res.appearances.len());
        let mut release_of_app = HashMap::new();
        let mut search_updates = Vec::new();
        let appearance_writes = self
            .appearances
            .iter()
            .zip(&self.search)
            .any(|(&dirty, search)| dirty || search.is_some());
        let appearance_total = res.appearances.len() as u64;
        if appearance_writes
            && appearance_total > 0
            && let Some(report) = progress
        {
            report(0, appearance_total);
        }
        for (idx, ((o, &dirty), search)) in res
            .appearances
            .iter()
            .zip(&self.appearances)
            .zip(&self.search)
            .enumerate()
        {
            let rel_id = release(o.release)?;
            let fallback_rec = recording(o.recording)?;
            if dirty && let Ref::Row(rec) = o.recording {
                ensure_rec(rec.raw())?;
            }
            let (row, write, uuid) =
                slot(Kind::TrackAppearance, o.r.row().map(TrackKey::raw), dirty)?;
            if write {
                let track_rec =
                    o.r.row()
                        .map_or(fallback_rec, |r| app_rec(r.raw(), fallback_rec));
                ensure_rec(track_rec)?;
                let track_rel = o.r.row().map_or(rel_id, |r| app_rel(r.raw(), rel_id));
                if let Some(rid) = track_rel
                    && emitted_releases.insert(rid)
                    && let Some(gid) = self
                        .existing_release_groups
                        .get(&ReleaseKey::from_raw(rid))
                        .map(|g| g.raw())
                        .or_else(|| rel_id.and_then(|r| release_group_of_rel.get(&r).copied()))
                {
                    ensure_group(gid)?;
                    conn.prepare_cached(
                        "INSERT INTO release (id, public_uuid, release_group_id, rev)
                         VALUES (?1, (SELECT public_uuid FROM entity WHERE id = ?1), ?2, ?3)
                         ON CONFLICT(id) DO NOTHING",
                    )?
                    .execute((rid, gid, rev))?;
                }
                track_stmt.execute((
                    row,
                    uuid,
                    track_rec,
                    track_rel,
                    &o.title,
                    credit(o.credit)?,
                    o.disc,
                    o.track,
                    o.duration_ms,
                    o.added_at_ms,
                    rev,
                ))?;
            }
            if let Some(text) = search {
                conn.prepare_cached("DELETE FROM search_text WHERE rowid = ?1")?
                    .execute([row])?;
                conn.prepare_cached(
                    "INSERT INTO search_text (rowid, title, artist, album) VALUES (?1, ?2, ?3, ?4)",
                )?
                .execute((row, &text.0, &text.1, &text.2))?;
                search_updates.push((TrackKey::from_raw(row), text.clone()));
            }
            release_of_app.insert(row, rel_id);
            appearance_rows.push(row);
            if appearance_writes
                && ((idx + 1) & 127 == 0 || idx + 1 == res.appearances.len())
                && let Some(report) = progress
            {
                report((idx + 1) as u64, appearance_total);
            }
        }
        for row in &self.unsearchable {
            conn.prepare_cached("DELETE FROM search_text WHERE rowid = ?1")?
                .execute([row.raw()])?;
        }

        let mut resolved_successors: BTreeMap<i64, (&'static str, i64)> = BTreeMap::new();
        for Successor {
            kind,
            entity,
            successor,
        } in &res.successors
        {
            let row_of = |of: Ref<EntityKey>| match of {
                Ref::Row(r) => Ok(r.raw()),
                Ref::New(idx) => {
                    let list = match kind {
                        Kind::Artist => &artist_rows,
                        Kind::Recording => &recording_rows,
                        Kind::ReleaseGroup => &group_rows,
                        Kind::Release => &release_rows,
                        Kind::TrackAppearance => &appearance_rows,
                    };
                    list.get(idx).copied().ok_or_else(missing)
                }
            };
            let (entity, target) = (row_of(*entity)?, row_of(*successor)?);
            if target != entity {
                resolved_successors.insert(entity, (kind.entity_kind(), target));
            }
        }
        if self.successors_changed {
            let mut del =
                conn.prepare_cached("DELETE FROM entity_successor WHERE entity_id = ?1")?;
            for (&entity, &old_target) in &self.old_successors {
                let keep = resolved_successors
                    .get(&entity.raw())
                    .is_some_and(|&(_, t)| t == old_target.raw());
                if !keep {
                    del.execute([entity.raw()])?;
                }
            }
            let mut ins = conn.prepare_cached(
                "INSERT OR REPLACE INTO entity_successor (entity_id, kind, successor_id, rev)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (&entity, &(kind, target)) in &resolved_successors {
                if self
                    .old_successors
                    .get(&EntityKey::from_raw(entity))
                    .copied()
                    .map(EntityKey::raw)
                    != Some(target)
                {
                    ins.execute((entity, kind, target, rev))?;
                }
            }
        }

        let mut artist_key_inserts = Vec::new();
        for (idx, kind, value) in &self.artist_key_writes {
            let row = artist_rows.get(*idx).copied().ok_or_else(missing)?;
            let ver = (*kind == ArtistKeyKind::Name).then_some(NORMALIZER_VERSION);
            artist_key_inserts.push((kind.as_str(), value.clone(), row, ver));
        }
        for (row, key) in &self.rekeyed {
            if let Some(key) = key {
                artist_key_inserts.push(("name", key.clone(), row.raw(), Some(NORMALIZER_VERSION)));
            }
        }

        let group_of_rel = |rid: i64| -> Option<i64> {
            release_group_of_rel.get(&rid).copied().or_else(|| {
                self.existing_release_groups
                    .get(&ReleaseKey::from_raw(rid))
                    .map(|g| g.raw())
            })
        };
        let binding_rel_and_group = |app_id: i64| -> (Option<i64>, Option<i64>) {
            let rel_id = app_rel(app_id, release_of_app.get(&app_id).copied().flatten());
            (rel_id, rel_id.and_then(group_of_rel))
        };
        let mut bindings = Vec::new();
        for out in res.items.iter().filter(|o| o.changed) {
            let (Some(bound), Some(decision)) = (out.recording, &out.decision) else {
                continue;
            };
            let bound = recording(bound)?;
            let appearance_id = match out.appearance {
                Some(Ref::Row(r)) => Some(r.raw()),
                Some(Ref::New(at)) => Some(appearance_rows.get(at).copied().ok_or_else(missing)?),
                None => None,
            };
            let (release_id, release_group_id) =
                appearance_id.map_or((None, None), binding_rel_and_group);
            if release_id.is_some() && release_group_id.is_none() {
                return Err(missing());
            }
            let effective_recording_id = resolved_successors.get(&bound).map_or(bound, |(_, t)| *t);
            bindings.push(BindingRecord {
                source_item_id: out.item.raw(),
                recording_id: bound,
                effective_recording_id,
                appearance_id,
                release_id,
                release_group_id,
                method: decision.method.as_str(),
                needs_review: decision.needs_review,
                across_albums: decision.evidence.across_albums.is_some(),
            });
            done.assignments += 1;
        }
        let mut release_group_updates: Vec<(i64, i64)> = res
            .releases
            .iter()
            .zip(&release_rows)
            .filter_map(|(rel, &rid)| {
                let Ref::Row(rel_key) = rel.r else {
                    return None;
                };
                let &gid = release_group_of_rel.get(&rid)?;
                (self.existing_release_groups.get(&rel_key).map(|g| g.raw()) != Some(gid)
                    || self.disagreed_releases.contains(&rel_key))
                .then_some((rid, gid))
            })
            .collect();
        let mut extra_history_entities = Vec::new();
        for &rel in &self.disagreed_releases {
            if !release_group_updates.iter().any(|&(r, _)| r == rel.raw())
                && let Some(&gid) = self.existing_release_groups.get(&rel)
            {
                let sql = "SELECT 1 FROM release WHERE id=?1 AND release_group_id IS NOT ?2";
                if conn.prepare_cached(sql)?.exists((rel.raw(), gid.raw()))? {
                    ensure_group(gid.raw())?;
                    conn.prepare_cached(
                        "UPDATE release SET release_group_id = ?2, rev = ?3 WHERE id = ?1",
                    )?
                    .execute((rel.raw(), gid.raw(), rev))?;
                    extra_history_entities.push(rel.raw());
                }
                release_group_updates.push((rel.raw(), gid.raw()));
            }
        }

        let mut after_live: EntityMembers = HashMap::new();
        for (out, &retired) in res.items.iter().zip(&self.item_retired) {
            if retired {
                continue;
            }
            if let Some(rec_ref) = out.recording {
                after_live
                    .entry((Kind::Recording, EntityKey::from_raw(recording(rec_ref)?)))
                    .or_default()
                    .insert(out.item);
            }
            if let Some(app_ref) = out.appearance {
                let app_id = match app_ref {
                    Ref::Row(r) => r.raw(),
                    Ref::New(at) => appearance_rows.get(at).copied().ok_or_else(missing)?,
                };
                after_live
                    .entry((Kind::TrackAppearance, EntityKey::from_raw(app_id)))
                    .or_default()
                    .insert(out.item);
                let rel_id = release_of_app.get(&app_id).copied().unwrap_or_else(|| {
                    self.existing_appearances
                        .get(&TrackKey::from_raw(app_id))
                        .and_then(|(_, r)| r.map(ReleaseKey::raw))
                });
                if let Some(rel_id) = rel_id {
                    after_live
                        .entry((Kind::Release, EntityKey::from_raw(rel_id)))
                        .or_default()
                        .insert(out.item);
                    if let Some(grp_id) = group_of_rel(rel_id) {
                        after_live
                            .entry((Kind::ReleaseGroup, EntityKey::from_raw(grp_id)))
                            .or_default()
                            .insert(out.item);
                    }
                }
            }
        }

        let changed_artists: HashSet<i64> = artist_rows
            .iter()
            .zip(&self.artists)
            .filter_map(|(&row, &dirty)| dirty.then_some(row))
            .collect();
        let mut dirty_artists: HashSet<i64> = changed_artists
            .iter()
            .chain(&self.recredited_artists)
            .chain(&self.returning_artists)
            .copied()
            .collect();
        let flag = |v: &[bool], i: usize| v.get(i).copied().unwrap_or(false);
        let mut dt = (HashSet::new(), HashSet::new());
        let mark =
            |d: &mut (HashSet<i64>, HashSet<i64>), r: Option<i64>, g: Option<i64>, tr: bool| {
                for k in r.map(|x| -x).into_iter().chain(g) {
                    d.0.insert(k);
                    if tr {
                        d.1.insert(k);
                    }
                }
            };
        for (i, &gid) in group_rows.iter().enumerate() {
            if flag(&self.groups, i) || flag(&self.group_shows, i) {
                mark(&mut dt, None, Some(gid), true);
            }
        }
        // A credit is filed by the artist it is of now.
        let is_changed = |at: usize| {
            artist_rows.get(at).is_some_and(|row| {
                let now = resolved_successors.get(row).map_or(row, |(_, to)| to);
                changed_artists.contains(now)
            })
        };
        for (i, (rel, &rid)) in res.releases.iter().zip(&release_rows).enumerate() {
            let gid = group_rows.get(rel.group).copied();
            let rk = (Kind::Release, EntityKey::from_raw(rid));
            let new_live = after_live.contains_key(&rk) && !self.before_live.contains_key(&rk);
            let cred = rel.credit.and_then(|ci| res.credits.get(ci));
            let c_dirty = cred.is_some_and(|c| c.names.iter().any(|(a, ..)| is_changed(*a)));
            let rel_dirty = flag(&self.releases, i) || new_live || c_dirty;
            if rel_dirty || gid.is_some_and(|g| dt.0.contains(&g)) {
                mark(&mut dt, Some(rid), gid, true);
            }
            if rel_dirty {
                let og = rel
                    .r
                    .row()
                    .and_then(|rk| self.existing_release_groups.get(&rk))
                    .map(|g| g.raw())
                    .filter(|&g| Some(g) != gid);
                mark(&mut dt, None, og, true);
                if let Some(c) = cred {
                    dirty_artists.extend(c.names.iter().filter_map(|(a, ..)| artist_rows.get(*a)));
                }
            }
        }
        let mut dirty_tracks = HashSet::new();
        for (i, (app, &app_id)) in res.appearances.iter().zip(&appearance_rows).enumerate() {
            let ak = (Kind::TrackAppearance, EntityKey::from_raw(app_id));
            let new_live = after_live.contains_key(&ak) && !self.before_live.contains_key(&ak);
            let rel_id = app.release.and_then(|ri| release_rows.get(ri).copied());
            let rec_id = recording(app.recording).ok();
            let old = app.r.row().and_then(|k| self.existing_appearances.get(&k));
            let moved = old.is_some_and(|&(o_rec, o_rel)| {
                Some(o_rec.raw()) != rec_id || o_rel.map(ReleaseKey::raw) != rel_id
            });
            if flag(&self.appearances, i) || new_live || moved {
                dirty_tracks.insert(app_id);
                let gid = app
                    .release
                    .and_then(|ri| res.releases.get(ri))
                    .and_then(|r| group_rows.get(r.group).copied());
                let tdirty = new_live || moved || app.r.row().is_none();
                if tdirty || flag(&self.app_tile_dirty, i) {
                    mark(&mut dt, rel_id, gid, tdirty);
                }
                if let Some(&(_, Some(old_rel))) = old
                    && Some(old_rel.raw()) != rel_id
                {
                    let og = self.existing_release_groups.get(&old_rel).map(|g| g.raw());
                    mark(&mut dt, Some(old_rel.raw()), og, true);
                    extra_history_entities.push(old_rel.raw());
                }
            }
        }
        let (mut departed_releases, mut departed_tracks) = (Vec::new(), Vec::new());
        for &(kind, entity) in self.before_live.keys().chain(&self.stale_projected) {
            if !after_live.contains_key(&(kind, entity)) {
                match kind {
                    Kind::Release => {
                        departed_releases.push(entity.raw());
                        let g = self
                            .existing_release_groups
                            .get(&ReleaseKey::from_raw(entity.raw()))
                            .map(|g| g.raw());
                        mark(&mut dt, Some(entity.raw()), g, true);
                    }
                    Kind::TrackAppearance => {
                        departed_tracks.push(entity.raw());
                        if let Some(&(_, Some(old_rel))) = self
                            .existing_appearances
                            .get(&TrackKey::from_raw(entity.raw()))
                        {
                            let og = self.existing_release_groups.get(&old_rel).map(|g| g.raw());
                            mark(&mut dt, Some(old_rel.raw()), og, true);
                            extra_history_entities.push(old_rel.raw());
                        }
                    }
                    _ => {}
                }
            }
        }
        let (dirty_tiles, dirty_track_tiles) = dt;
        let projected_rows = super::list_columns::ProjectedRows {
            artists: &artist_rows,
            credits: &credit_rows,
            recordings: &recording_rows,
            groups: &group_rows,
            releases: &release_rows,
            appearances: &appearance_rows,
            successors: &resolved_successors,
            full_sync: self.wipe_display || self.meta_stale || self.relists,
            departed_artists: &self.departed_artists,
            departed_releases: &departed_releases,
            departed_tracks: &departed_tracks,
            dirty_artists: &dirty_artists,
            dirty_tracks: &dirty_tracks,
            dirty_track_tiles: &dirty_track_tiles,
            dirty_tiles: &dirty_tiles,
        };
        let list_progress = (!appearance_writes).then_some(progress).flatten();
        super::list_columns::project(conn, rev, res, &projected_rows, &after_live, list_progress)?;

        let mut origin_memory_inserts = Vec::new();
        for &(kind, entity) in &created_entities {
            for &item in after_live.get(&(kind, entity)).into_iter().flatten() {
                origin_memory_inserts.push((kind.entity_kind(), entity.raw(), item.raw()));
            }
        }
        if let Some(newest) = self.founding_after {
            let before = self.before_live.iter();
            let placed: HashSet<SourceItemKey> = before
                .filter(|((kind, _), _)| *kind == Kind::Recording)
                .flat_map(|(_, items)| items.iter().copied())
                .collect();
            let grown = after_live
                .iter()
                .filter(|(key, _)| key.1.raw() > newest && self.before_live.contains_key(*key));
            for (&(kind, entity), items) in grown {
                for item in items.iter().filter(|item| !placed.contains(*item)) {
                    origin_memory_inserts.push((kind.entity_kind(), entity.raw(), item.raw()));
                }
            }
        }
        let mut emptied_memory_deletes: Vec<(&'static str, i64)> = self
            .emptied_entities
            .iter()
            .copied()
            .filter(|k| after_live.contains_key(k))
            .map(|(k, e)| (k.entity_kind(), e.raw()))
            .collect();
        let mut emptied_memory_inserts = Vec::new();
        for (&key, departed, replace) in self
            .before_live
            .iter()
            .filter(|(k, d)| !after_live.contains_key(*k) && !d.is_empty())
            .map(|(k, d)| (k, d, true))
            .chain(
                self.unrecorded_empties
                    .iter()
                    .filter(|(k, d)| {
                        !after_live.contains_key(*k)
                            && !self.before_live.contains_key(*k)
                            && !d.is_empty()
                    })
                    .map(|(k, d)| (k, d, false)),
            )
        {
            if replace {
                emptied_memory_deletes.push((key.0.entity_kind(), key.1.raw()));
            }
            for &item in departed {
                emptied_memory_inserts.push((key.0.entity_kind(), key.1.raw(), item.raw()));
            }
        }

        let mut touched = InvalidationSet::NONE;
        if done.assignments > 0
            || created_any
            || self.successors_changed
            || !self.unsearchable.is_empty()
        {
            touched |= InvalidationSet::MEMBERSHIP;
        }
        if done.displayed > 0
            || self.search.iter().any(Option::is_some)
            || self.group_shows.iter().any(|&d| d)
            || self.wipe_display
        {
            touched |= InvalidationSet::METADATA;
        }

        let stale_artist_key_deletes: Vec<(i64, String)> = self
            .stale_artist_key_deletes
            .iter()
            .map(|(id, v)| (id.raw(), v.clone()))
            .collect();
        let versions_json = self.versions.then(|| versions(self.resolver));
        // A release or track appearance a file reaches now and did not, or the other way round.
        let mut history = self.history;
        history.everything |= self.meta_stale;
        history.entities.extend(extra_history_entities);
        for key in self.before_live.keys().chain(after_live.keys()) {
            if matches!(key.0, Kind::Release | Kind::TrackAppearance)
                && self.before_live.contains_key(key) != after_live.contains_key(key)
            {
                history.entities.push(key.1.raw());
            }
        }
        for key in &self.stale_projected {
            if matches!(key.0, Kind::Release | Kind::TrackAppearance)
                && !self.before_live.contains_key(key)
                && !after_live.contains_key(key)
            {
                history.entities.push(key.1.raw());
            }
        }
        let delta = CatalogDurableDelta {
            stale_artist_key_deletes,
            artist_key_inserts,
            bindings,
            release_group_updates,
            align_source_items: self.successors_changed,
            origin_memory_inserts,
            emptied_memory_deletes,
            emptied_memory_inserts,
            versions_json,
            normalizer_version: (self.meta_stale || !self.rekeyed.is_empty() || self.wipe_display)
                .then_some(ritornel_store::NORMALIZER_VERSION),
            touched,
            history,
            result_json: serde_json::to_string(&done)?,
        };
        let patch = CommittedPatch {
            resolved: done,
            resolution: self.resolution,
            artist_rows,
            credit_rows,
            recording_rows,
            group_rows,
            release_rows,
            appearance_rows,
            search_updates,
            unsearchable: self.unsearchable,
            resolved_successors,
            after_live,
            rekeyed: self.rekeyed,
            wipe_display: self.wipe_display,
        };
        debug_assert_eq!(
            alloc_cursor,
            allocated.len(),
            "every pre-allocated entity must be consumed"
        );
        Ok((patch, delta))
    }
}

/// Clears derived display columns on live catalog rows and `search_text`
/// under the projection write authorizer (`rebuild_display`).
fn wipe_live_display(conn: &CatalogProjection<'_>, rev: i64) -> Result<(), Error> {
    let live_apps = "SELECT a.track_id FROM placement a
        JOIN source_item si ON si.id = a.source_item_id
        JOIN source_item_revision sr ON sr.id = si.current_revision_id
        WHERE si.item_kind = 'file'
          AND si.retired_at_ms IS NULL AND sr.audio_asset_id IS NOT NULL
          AND a.track_id IS NOT NULL";
    let live_rels = format!(
        "SELECT ta.release_id FROM track ta
         WHERE ta.id IN ({live_apps}) AND ta.release_id IS NOT NULL
         UNION
         SELECT s.successor_id FROM track ta
         JOIN entity_successor s ON s.entity_id = ta.release_id WHERE ta.id IN ({live_apps})"
    );
    let live_credits = format!(
        "SELECT ta.display_artist_credit_id FROM track ta WHERE ta.id IN ({live_apps})
         UNION
         SELECT rel.display_artist_credit_id FROM release rel WHERE rel.id IN ({live_rels})"
    );
    for sql in [
        format!(
            "UPDATE artist SET display_name = NULL, display_sort_name = NULL,
                    match_name = NULL, filed_name = NULL, listed = 0, rev = ?1
             WHERE id IN (
               SELECT acn.artist_id FROM artist_credit_name acn
               WHERE acn.artist_credit_id IN ({live_credits})
               UNION
               SELECT s.successor_id FROM entity_successor s
               JOIN artist_credit_name acn ON acn.artist_id = s.entity_id
               WHERE acn.artist_credit_id IN ({live_credits})
             )"
        ),
        "UPDATE recording SET display_title = NULL, display_artist_credit_id = NULL, rev = ?1
         WHERE EXISTS (
           SELECT 1 FROM placement a JOIN source_item si ON si.id = a.source_item_id
           JOIN source_item_revision sr ON sr.id = si.current_revision_id
           LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
           WHERE si.item_kind = 'file'
             AND si.retired_at_ms IS NULL AND sr.audio_asset_id IS NOT NULL
             AND coalesce(s.successor_id, a.recording_id) = recording.id
         )"
        .to_owned(),
        format!(
            "UPDATE release_group SET display_primary_type = NULL,
                    display_secondary_types_json = '[]', display_first_date = NULL,
                    display_first_year = NULL, display_release_id = NULL,
                    presentation = NULL, rev = ?1
             WHERE id IN (SELECT release_group_id FROM release WHERE id IN ({live_rels}))"
        ),
        format!(
            "UPDATE release SET display_title = NULL, display_artist_credit_id = NULL,
                    display_date = NULL, display_year = NULL, display_image_id = NULL,
                    tile_key = NULL, listed = 0, filed_artist = NULL, filed_title = NULL,
                    plain_title = NULL, sort_year = NULL, added_at_ms = NULL, rev = ?1
             WHERE id IN ({live_rels})"
        ),
        format!(
            "UPDATE track SET display_title = NULL, display_artist_credit_id = NULL,
                    display_disc_number = NULL, display_track_number = NULL,
                    display_duration_ms = NULL, display_added_at_ms = NULL,
                    listed = 0, filed_title = NULL, filed_album_artist = NULL,
                    album_year = NULL, album_title = NULL, rev = ?1
             WHERE id IN ({live_apps})"
        ),
    ] {
        conn.execute(&sql, [rev])?;
    }
    conn.execute("DELETE FROM artist_tile_shelf", [])?;
    conn.execute("DELETE FROM search_text", [])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::contains_whole;

    #[test]
    fn contains_whole_respects_word_and_punctuation_boundaries() {
        assert!(contains_whole("moss arcade", "moss arcade"));
        assert!(contains_whole("orla finch; harbour strings", "orla finch"));
        assert!(contains_whole(
            "orla finch; harbour strings",
            "harbour strings"
        ));
        assert!(contains_whole("elair lair", "lair"));
        assert!(contains_whole("x!!!", "!!!"));
        assert!(!contains_whole("eclair", "lair"));
        assert!(!contains_whole("eclair", "ec"));
        assert!(!contains_whole("aé", "é"));
        assert!(contains_whole("é; b", "é"));
        assert!(!contains_whole("日本語と英語", "英語"));
    }
}
