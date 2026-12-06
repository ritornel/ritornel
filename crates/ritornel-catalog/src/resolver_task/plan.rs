//! Pure catalog diffing (`Plan::build`) and authorizer-guarded projection SQL
//! (`Plan::project`).

use std::collections::{BTreeMap, HashMap, HashSet};

use ritornel_domain::catalog::{
    DormantEvidence, DormantItemEvidence, pick_dormant_revision, resolve_dormant,
};
use ritornel_domain::key::{
    ArtistIdKey, AudioAssetKey, CreditKey, EntityKey, ImageKey, RecordingKey, ReleaseGroupKey,
    ReleaseKey, SourceItemKey, TrackKey,
};
use ritornel_domain::library::{ArtistKeyKind, Kind, Library, Ref, Resolution, Successor};
use ritornel_domain::normalize::normalize;
use ritornel_domain::{EXTRACTOR_VERSION, Facts, NORMALIZER_VERSION};
use ritornel_store::{
    AllocatedEntity, BindingRecord, CatalogDurableDelta, CatalogProjection, HistoryInputs,
    InvalidationSet,
};
use rusqlite::OptionalExtension;

use super::resident::{EntityMembers, FactsUpsert, Shown};
use super::{ExplicitMode, Resolved, versions};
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

/// Diff between a [`Resolution`] and [`Shown`].
#[derive(Debug)]
pub(crate) struct Plan {
    resolution: Resolution,
    item_retired: Vec<bool>,
    existing_appearances: HashMap<TrackKey, (RecordingKey, Option<ReleaseKey>)>,
    existing_release_groups: HashMap<ReleaseKey, ReleaseGroupKey>,
    facts_upserts: Vec<FactsUpsert>,
    wipe_display: bool,
    artists: Vec<bool>,
    recordings: Vec<bool>,
    groups: Vec<bool>,
    group_shows: Vec<bool>,
    releases: Vec<bool>,
    appearances: Vec<bool>,
    search: Vec<Option<(String, String, String)>>,
    unsearchable: Vec<TrackKey>,
    unshown_groups: Vec<ReleaseGroupKey>,
    rekeyed: Vec<(ArtistIdKey, Option<String>)>,
    artist_key_writes: Vec<(usize, ArtistKeyKind, String)>,
    stale_artist_key_deletes: Vec<(ArtistIdKey, String)>,
    successors_changed: bool,
    old_successors: HashMap<EntityKey, EntityKey>,
    before_live: EntityMembers,
    emptied_entities: HashSet<(Kind, EntityKey)>,
    unrecorded_empties: EntityMembers,
    history: HistoryInputs,
    versions: bool,
    rebuild_library: Option<Box<Library>>,
    resolver: i64,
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
    pub(super) unshown_groups: Vec<ReleaseGroupKey>,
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
        Self::build(
            resolution,
            library,
            shown,
            resolver,
            Vec::new(),
            ExplicitMode::Resolve,
        )
    }

    pub(crate) fn resolution(&self) -> &Resolution {
        &self.resolution
    }

    pub(super) fn build(
        resolution: Resolution,
        library: &Library,
        shown: &Shown,
        resolver: i64,
        facts_upserts: Vec<FactsUpsert>,
        mode: ExplicitMode,
    ) -> Self {
        let reproject_all = mode != ExplicitMode::Resolve;
        let wipe_display = mode == ExplicitMode::RebuildDisplay;
        let rebuild_library =
            (mode == ExplicitMode::RebuildDerived).then(|| Box::new(library.clone()));
        let credit = |at: Option<usize>| at.and_then(|i| resolution.credits.get(i)).map(|c| c.r);
        let release = |at: Option<usize>| at.and_then(|i| resolution.releases.get(i)).map(|r| r.r);

        // What history reads of rows that stay, alongside what is shown:
        // credits, release groups, the titles of releases and the names of
        // artists.
        let mut history = HistoryInputs::default();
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
                reproject_all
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
                    history.entities.push(r.raw());
                }
                match held {
                    Some((t, c)) => {
                        o.projected
                            && (reproject_all || *t != o.title || !same_ref(credit(o.credit), *c))
                    }
                    None => true,
                }
            })
            .collect();
        let (mut groups, mut group_shows) = (Vec::new(), Vec::new());
        for o in &resolution.groups {
            let marks =
                serde_json::to_string(&o.secondary_types).unwrap_or_else(|_| "[]".to_owned());
            match (!reproject_all)
                .then(|| o.r.row().and_then(|r| shown.groups.get(&r)))
                .flatten()
            {
                Some((k, m, d, y, s, p)) => {
                    groups.push(
                        *k != o.primary_type
                            || *m != marks
                            || *d != o.first_date
                            || *y != o.first_year
                            || *p != o.presentation,
                    );
                    group_shows.push(!same_ref(release(o.display_release), *s));
                }
                None => {
                    groups.push(true);
                    group_shows.push(o.display_release.is_some());
                }
            }
        }
        let releases = resolution
            .releases
            .iter()
            .map(|o| {
                let grp = resolution.groups.get(o.group).map(|g| g.r);
                let held = o.r.row().and_then(|r| shown.releases.get(&r));
                if let Some(r) = o.r.row() {
                    let was = held.and_then(|(_, _, c, ..)| *c);
                    let recredited = held.is_some() && !same_ref(credit(o.credit), was);
                    if recredited {
                        history.credits.extend(was.map(|c| c.raw()));
                    }
                    if held.is_none_or(|(hg, t, ..)| {
                        recredited || *t != o.title || !same_ref(grp, Some(*hg))
                    }) {
                        history.entities.push(r.raw());
                    }
                }
                if reproject_all {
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
        let (mut appearances, mut search) = (Vec::new(), Vec::new());
        let fold = crate::list::fold::fold;
        for o in &resolution.appearances {
            let held = o.r.row().and_then(|r| shown.appearances.get(&r));
            let link_changed = o.r.row().is_some_and(|r| {
                library.appearances.get(&r).is_none_or(|(er, erel)| {
                    !same_ref(Some(o.recording), Some(*er)) || !same_ref(release(o.release), *erel)
                })
            });
            if let Some(r) = o.r.row()
                && held.is_none_or(|(_, c, ..)| !same_ref(credit(o.credit), *c))
            {
                history.entities.push(r.raw());
            }
            appearances.push(
                reproject_all
                    || link_changed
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
            let text = (
                fold(o.title.as_deref().unwrap_or_default()),
                o.credit
                    .and_then(|i| resolution.credits.get(i))
                    .map(|c| fold(&c.text))
                    .unwrap_or_default(),
                o.release
                    .and_then(|i| resolution.releases.get(i))
                    .and_then(|r| r.title.as_deref())
                    .map(fold)
                    .unwrap_or_default(),
            );
            let indexed = (!reproject_all)
                .then(|| o.r.row().and_then(|r| shown.search.get(&r)))
                .flatten();
            search.push((indexed != Some(&text)).then_some(text));
        }

        let bound: HashSet<TrackKey> = resolution
            .items
            .iter()
            .zip(&library.items)
            .filter(|(_, src)| !src.retired)
            .filter_map(|(i, _)| i.appearance.and_then(Ref::row))
            .collect();
        let mut unsearchable: Vec<TrackKey> = if reproject_all {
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

        let live_groups: HashSet<ReleaseGroupKey> =
            resolution.groups.iter().filter_map(|g| g.r.row()).collect();
        let mut unshown_groups: Vec<ReleaseGroupKey> = if reproject_all {
            Vec::new()
        } else {
            let grouped_releases: HashSet<ReleaseGroupKey> =
                library.releases.values().map(|ex| ex.group).collect();
            shown
                .groups
                .iter()
                .filter(|(r, (p, s, d, y, rel, _))| {
                    !live_groups.contains(r)
                        && !grouped_releases.contains(r)
                        && (p.is_some() || s != "[]" || d.is_some() || y.is_some() || rel.is_some())
                })
                .map(|(r, _)| *r)
                .collect()
        };
        unshown_groups.sort_unstable();

        let old_successors = shown.successors.clone();
        let successors_changed = resolution.successors.len() != old_successors.len()
            || resolution.successors.iter().any(|s| match s.successor {
                Ref::Row(target) => old_successors.get(&s.entity) != Some(&target),
                Ref::New(_) => true,
            });

        history.everything = reproject_all || successors_changed;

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
        let emptied_entities = library.emptied_memory.keys().copied().collect();
        let unrecorded_empties = shown.unrecorded_empties.clone();
        let existing_appearances = library.appearances.clone();
        let existing_release_groups = library
            .releases
            .iter()
            .map(|(&r, e)| (r, e.group))
            .collect();

        let mut plan = Self {
            resolution,
            item_retired,
            existing_appearances,
            existing_release_groups,
            facts_upserts,
            wipe_display,
            artists,
            recordings,
            groups,
            group_shows,
            releases,
            appearances,
            search,
            unsearchable,
            unshown_groups,
            rekeyed,
            artist_key_writes,
            stale_artist_key_deletes,
            successors_changed,
            old_successors,
            before_live,
            emptied_entities,
            unrecorded_empties,
            history,
            versions: false,
            rebuild_library,
            resolver,
        };
        let stale = shown
            .versions
            .as_ref()
            .is_some_and(|s| *s != versions(resolver));
        plan.versions = stale || (shown.versions.is_none() && !plan.is_empty());
        plan
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.changes_shown()
            && !self.wipe_display
            && self.facts_upserts.is_empty()
            && !self.versions
            && self.unrecorded_empties.is_empty()
            && self.rekeyed.is_empty()
            && self.artist_key_writes.is_empty()
            && self.stale_artist_key_deletes.is_empty()
    }

    pub(crate) fn changes_shown(&self) -> bool {
        let any = |flags: &[bool]| flags.iter().any(|f| *f);
        self.successors_changed
            || self.resolution.items.iter().any(|i| i.changed)
            || self.resolution.credits.iter().any(|c| c.r.row().is_none())
            || any(&self.artists)
            || any(&self.recordings)
            || any(&self.groups)
            || any(&self.group_shows)
            || any(&self.releases)
            || any(&self.appearances)
            || self.search.iter().any(Option::is_some)
            || !self.unsearchable.is_empty()
            || !self.unshown_groups.is_empty()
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
        if self.rebuild_library.is_some() {
            for sql in [
                "INSERT OR IGNORE INTO artist (id, public_id, rev)
                 SELECT id, public_uuid, ?1 FROM entity WHERE kind = 'artist'",
                "INSERT OR IGNORE INTO recording (id, public_id, rev)
                 SELECT id, public_uuid, ?1 FROM entity WHERE kind = 'recording'",
                "INSERT OR IGNORE INTO release_group (id, public_id,
                        display_secondary_types_json, rev)
                 SELECT id, public_uuid, '[]', ?1 FROM entity WHERE kind = 'release_group'",
            ] {
                conn.execute(sql, [rev])?;
            }
        }

        let res = &self.resolution;
        let mut artist_rows = Vec::with_capacity(res.artists.len());
        for (o, &dirty) in res.artists.iter().zip(&self.artists) {
            let row = match o.r {
                Ref::Row(r) => {
                    if dirty {
                        conn.prepare_cached(
                            "UPDATE artist SET display_name = ?2, display_sort_name = ?3,
                                    match_name = ?4, rev = ?5 WHERE id = ?1",
                        )?
                        .execute((
                            r.raw(),
                            &o.name,
                            &o.sort_name,
                            &o.match_name,
                            rev,
                        ))?;
                        done.displayed += 1;
                    }
                    r.raw()
                }
                Ref::New(_) => {
                    let e = next_alloc()?;
                    conn.prepare_cached(
                        "INSERT INTO artist (id, public_id, display_name, display_sort_name,
                                match_name, rev) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )?
                    .execute((
                        e.id,
                        e.public_id.as_bytes(),
                        &o.name,
                        &o.sort_name,
                        &o.match_name,
                        rev,
                    ))?;
                    created_any = true;
                    e.id
                }
            };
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

        let mut recording_rows = Vec::with_capacity(res.recordings.len());
        for (o, &dirty) in res.recordings.iter().zip(&self.recordings) {
            let row = match o.r {
                Ref::Row(r) => {
                    if dirty {
                        conn.prepare_cached(
                            "UPDATE recording SET display_title = ?2, display_artist_credit_id = ?3,
                                    rev = ?4 WHERE id = ?1",
                        )?
                        .execute((r.raw(), &o.title, credit(o.credit)?, rev))?;
                        done.displayed += 1;
                    }
                    r.raw()
                }
                Ref::New(_) => {
                    let e = next_alloc()?;
                    conn.prepare_cached(
                        "INSERT INTO recording (id, public_id, display_title,
                                display_artist_credit_id, rev) VALUES (?1, ?2, ?3, ?4, ?5)",
                    )?
                    .execute((
                        e.id,
                        e.public_id.as_bytes(),
                        &o.title,
                        credit(o.credit)?,
                        rev,
                    ))?;
                    created_entities.push((Kind::Recording, EntityKey::from_raw(e.id)));
                    created_any = true;
                    done.recordings += 1;
                    e.id
                }
            };
            recording_rows.push(row);
        }
        let recording = |r: Ref<RecordingKey>| match r {
            Ref::Row(row) => Ok(row.raw()),
            Ref::New(at) => recording_rows.get(at).copied().ok_or_else(missing),
        };

        let mut group_rows = Vec::with_capacity(res.groups.len());
        for (o, &dirty) in res.groups.iter().zip(&self.groups) {
            let marks = serde_json::to_string(&o.secondary_types)?;
            let row = match o.r {
                Ref::Row(r) => {
                    if dirty {
                        conn.prepare_cached(
                            "UPDATE release_group SET display_primary_type = ?2,
                                    display_secondary_types_json = ?3, display_first_date = ?4,
                                    display_first_year = ?5, presentation = ?6, rev = ?7
                             WHERE id = ?1",
                        )?
                        .execute((
                            r.raw(),
                            &o.primary_type,
                            &marks,
                            &o.first_date,
                            o.first_year,
                            &o.presentation,
                            rev,
                        ))?;
                        done.displayed += 1;
                    }
                    r.raw()
                }
                Ref::New(_) => {
                    let e = next_alloc()?;
                    conn.prepare_cached(
                        "INSERT INTO release_group (id, public_id, display_primary_type,
                                display_secondary_types_json, display_first_date,
                                display_first_year, presentation, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    )?
                    .execute((
                        e.id,
                        e.public_id.as_bytes(),
                        &o.primary_type,
                        &marks,
                        &o.first_date,
                        o.first_year,
                        &o.presentation,
                        rev,
                    ))?;
                    created_entities.push((Kind::ReleaseGroup, EntityKey::from_raw(e.id)));
                    created_any = true;
                    e.id
                }
            };
            group_rows.push(row);
        }

        let mut release_rows = Vec::with_capacity(res.releases.len());
        let mut release_group_of_rel = HashMap::new();
        for (o, &dirty) in res.releases.iter().zip(&self.releases) {
            let group = group_rows.get(o.group).copied().ok_or_else(missing)?;
            let row = match o.r {
                Ref::Row(r) => {
                    if self.rebuild_library.is_some() {
                        conn.prepare_cached(
                            "INSERT OR IGNORE INTO release
                               (id, public_id, release_group_id, rev)
                             SELECT id, public_uuid, ?2, ?3 FROM entity WHERE id = ?1",
                        )?
                        .execute((r.raw(), group, rev))?;
                    }
                    if dirty {
                        conn.prepare_cached(
                            "UPDATE release SET release_group_id = ?2, display_title = ?3,
                                    display_artist_credit_id = ?4, display_date = ?5,
                                    display_year = ?6, display_image_id = ?7, rev = ?8
                             WHERE id = ?1",
                        )?
                        .execute((
                            r.raw(),
                            group,
                            &o.title,
                            credit(o.credit)?,
                            &o.date,
                            o.year,
                            o.picture.map(ImageKey::raw),
                            rev,
                        ))?;
                        done.displayed += 1;
                    }
                    r.raw()
                }
                Ref::New(_) => {
                    let e = next_alloc()?;
                    conn.prepare_cached(
                        "INSERT INTO release (id, public_id, release_group_id, display_title,
                                display_artist_credit_id, display_date, display_year,
                                display_image_id, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    )?
                    .execute((
                        e.id,
                        e.public_id.as_bytes(),
                        group,
                        &o.title,
                        credit(o.credit)?,
                        &o.date,
                        o.year,
                        o.picture.map(ImageKey::raw),
                        rev,
                    ))?;
                    created_entities.push((Kind::Release, EntityKey::from_raw(e.id)));
                    created_any = true;
                    done.releases += 1;
                    e.id
                }
            };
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

        let mut appearance_rows = Vec::with_capacity(res.appearances.len());
        let mut release_of_app = HashMap::new();
        let mut search_updates = Vec::new();
        for ((o, &dirty), search) in res
            .appearances
            .iter()
            .zip(&self.appearances)
            .zip(&self.search)
        {
            let rel_id = release(o.release)?;
            let row = match o.r {
                Ref::Row(r) => {
                    if self.rebuild_library.is_some() {
                        conn.prepare_cached(
                            "INSERT OR IGNORE INTO track (id, public_id, recording_id, rev)
                             SELECT id, public_uuid, ?2, ?3 FROM entity WHERE id = ?1",
                        )?
                        .execute((
                            r.raw(),
                            recording(o.recording)?,
                            rev,
                        ))?;
                    }
                    if self.rebuild_library.is_some() || dirty {
                        conn.prepare_cached(
                            "UPDATE track SET recording_id = ?2, release_id = ?3,
                                    display_title = ?4, display_artist_credit_id = ?5,
                                    display_disc_number = ?6, display_track_number = ?7,
                                    display_duration_ms = ?8, display_added_at_ms = ?9, rev = ?10
                             WHERE id = ?1",
                        )?
                        .execute((
                            r.raw(),
                            recording(o.recording)?,
                            rel_id,
                            &o.title,
                            credit(o.credit)?,
                            o.disc,
                            o.track,
                            o.duration_ms,
                            o.added_at_ms,
                            rev,
                        ))?;
                        if dirty {
                            done.displayed += 1;
                        }
                    }
                    r.raw()
                }
                Ref::New(_) => {
                    let e = next_alloc()?;
                    conn.prepare_cached(
                        "INSERT INTO track (id, public_id, recording_id, release_id,
                                display_title, display_artist_credit_id, display_disc_number,
                                display_track_number, display_duration_ms, display_added_at_ms, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    )?
                    .execute((
                        e.id,
                        e.public_id.as_bytes(),
                        recording(o.recording)?,
                        rel_id,
                        &o.title,
                        credit(o.credit)?,
                        o.disc,
                        o.track,
                        o.duration_ms,
                        o.added_at_ms,
                        rev,
                    ))?;
                    created_entities.push((Kind::TrackAppearance, EntityKey::from_raw(e.id)));
                    created_any = true;
                    e.id
                }
            };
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
        }
        for row in &self.unsearchable {
            conn.prepare_cached("DELETE FROM search_text WHERE rowid = ?1")?
                .execute([row.raw()])?;
        }
        for rg in &self.unshown_groups {
            conn.prepare_cached(
                "UPDATE release_group SET
                    display_primary_type = NULL,
                    display_secondary_types_json = '[]',
                    display_first_date = NULL,
                    display_first_year = NULL,
                    display_release_id = NULL,
                    rev = ?2
                 WHERE id = ?1",
            )?
            .execute((rg.raw(), rev))?;
        }

        let mut resolved_successors: BTreeMap<i64, (&'static str, i64)> = BTreeMap::new();
        for Successor {
            kind,
            entity,
            successor,
        } in &res.successors
        {
            let target = match *successor {
                Ref::Row(r) => r.raw(),
                Ref::New(idx) => {
                    let list = match kind {
                        Kind::Artist => &artist_rows,
                        Kind::Recording => &recording_rows,
                        Kind::ReleaseGroup => &group_rows,
                        Kind::Release => &release_rows,
                        Kind::TrackAppearance => &appearance_rows,
                    };
                    list.get(idx).copied().ok_or_else(missing)?
                }
            };
            if target != entity.raw() {
                resolved_successors.insert(entity.raw(), (kind.entity_kind(), target));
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

        if let Some(library) = self.rebuild_library.as_deref() {
            insert_dormant_entities(conn, rev, library, res, &artist_rows, &credit_rows)?;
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
            let effective_recording_id = resolved_successors.get(&bound).map_or(bound, |(_, t)| *t);
            bindings.push(BindingRecord {
                source_item_id: out.item.raw(),
                recording_id: bound,
                effective_recording_id,
                appearance_id,
                method: decision.method.as_str(),
                needs_review: decision.needs_review,
                across_albums: decision.evidence.across_albums.is_some(),
            });
            done.assignments += 1;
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
                    let grp_id = release_group_of_rel.get(&rel_id).copied().or_else(|| {
                        self.existing_release_groups
                            .get(&ReleaseKey::from_raw(rel_id))
                            .copied()
                            .map(ReleaseGroupKey::raw)
                    });
                    if let Some(grp_id) = grp_id {
                        after_live
                            .entry((Kind::ReleaseGroup, EntityKey::from_raw(grp_id)))
                            .or_default()
                            .insert(out.item);
                    }
                }
            }
        }

        let mut origin_memory_inserts = Vec::new();
        for &(kind, entity) in &created_entities {
            for &item in after_live.get(&(kind, entity)).into_iter().flatten() {
                origin_memory_inserts.push((kind.entity_kind(), entity.raw(), item.raw()));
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
        // A release a file reaches now and did not, or the other way round.
        let mut history = self.history;
        for key in self.before_live.keys().chain(after_live.keys()) {
            if key.0 == Kind::Release
                && self.before_live.contains_key(key) != after_live.contains_key(key)
            {
                history.entities.push(key.1.raw());
            }
        }
        let delta = if self.rebuild_library.is_some() {
            CatalogDurableDelta {
                result_json: serde_json::to_string(&done)?,
                ..CatalogDurableDelta::default()
            }
        } else {
            CatalogDurableDelta {
                stale_artist_key_deletes,
                artist_key_inserts,
                bindings,
                align_source_items: self.successors_changed,
                origin_memory_inserts,
                emptied_memory_deletes,
                emptied_memory_inserts,
                versions_json,
                touched,
                history,
                result_json: serde_json::to_string(&done)?,
            }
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
            unshown_groups: self.unshown_groups,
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
                    match_name = NULL, rev = ?1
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
                    display_date = NULL, display_year = NULL, display_image_id = NULL, rev = ?1
             WHERE id IN ({live_rels})"
        ),
        format!(
            "UPDATE track SET display_title = NULL, display_artist_credit_id = NULL,
                    display_disc_number = NULL, display_track_number = NULL,
                    display_duration_ms = NULL, display_added_at_ms = NULL, rev = ?1
             WHERE id IN ({live_apps})"
        ),
    ] {
        conn.execute(&sql, [rev])?;
    }
    conn.execute("DELETE FROM search_text", [])?;
    Ok(())
}

fn memory_item_rev(
    conn: &CatalogProjection<'_>,
    table: &str,
    entity_id: i64,
) -> Result<Option<(i64, i64)>, Error> {
    let sql = format!(
        "SELECT source_item_id, rev FROM {table}
         WHERE entity_id = ?1 ORDER BY rev DESC, source_item_id LIMIT 1"
    );
    Ok(conn
        .prepare_cached(&sql)?
        .query_row([entity_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?)
}

fn paired_entity(
    conn: &CatalogProjection<'_>,
    table: &str,
    item_id: i64,
    mem_rev: i64,
    kind: &str,
) -> Result<Option<i64>, Error> {
    let sql = format!(
        "SELECT m.entity_id FROM {table} m
         JOIN entity e ON e.id = m.entity_id AND e.kind = ?3
         WHERE m.source_item_id = ?1 AND m.rev = ?2
         ORDER BY m.entity_id LIMIT 1"
    );
    Ok(conn
        .prepare_cached(&sql)?
        .query_row((item_id, mem_rev, kind), |r| r.get(0))
        .optional()?)
}

struct ItemFactsSnapshot {
    audio: Option<AudioAssetKey>,
    facts: Facts,
    first_seen_at_ms: i64,
    image_id: Option<ImageKey>,
}

fn load_item_facts(
    conn: &CatalogProjection<'_>,
    item_id: i64,
    origin_rev: Option<i64>,
    emptied_rev: Option<i64>,
) -> Result<Option<ItemFactsSnapshot>, Error> {
    let Some((current_rev_id, retired, seen)) = conn
        .prepare_cached(
            "SELECT current_revision_id, retired_at_ms IS NOT NULL, first_seen_at_ms
             FROM source_item WHERE id = ?1",
        )?
        .query_row([item_id], |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let mut rev_stmt = conn.prepare_cached(
        "SELECT id, rev FROM source_item_revision
         WHERE source_item_id = ?1 ORDER BY rev DESC, id DESC",
    )?;
    let revisions: Vec<(i64, i64)> = rev_stmt
        .query_map([item_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let rev_stamps: Vec<i64> = revisions.iter().map(|&(_, r)| r).collect();
    let current_idx =
        current_rev_id.and_then(|cid| revisions.iter().position(|&(id, _)| id == cid));
    let Some(rev_id) =
        pick_dormant_revision(&rev_stamps, origin_rev, emptied_rev, retired, current_idx)
            .and_then(|idx| revisions.get(idx).map(|&(id, _)| id))
    else {
        return Ok(None);
    };
    let Some((audio_id, json, dur, payload_json)) = conn
        .prepare_cached(
            "SELECT sr.audio_asset_id, f.claims_json, aa.duration_ms,
                    CASE WHEN f.claims_json IS NULL
                         THEN CAST(zstd_decompress(sr.payload_zstd) AS TEXT) END
             FROM source_item_revision sr
             LEFT JOIN source_item_facts f ON f.revision_id = sr.id
             LEFT JOIN audio_asset aa ON aa.id = sr.audio_asset_id
             WHERE sr.id = ?1",
        )?
        .query_row([rev_id], |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let mut facts = if let Some(json) = json {
        let claims: Vec<ritornel_domain::Claim> = serde_json::from_str(&json)?;
        Facts::from_claims(&claims)
    } else if let Some(text) = payload_json {
        let (claims, _) = super::resident::extract_from_payload(&text, dur)?;
        Facts::from_claims(&claims)
    } else {
        Facts::default()
    };
    if facts.duration_ms.is_none() {
        facts.duration_ms = dur;
    }
    let mut img_stmt = conn.prepare_cached(
        "SELECT ri.image_id, ri.source_kind = 'embedded', ri.picture_type
         FROM revision_image ri
         WHERE ri.revision_id = ?1
         ORDER BY ri.position",
    )?;
    let mut best: Option<(u8, ImageKey)> = None;
    for r in img_stmt.query_map([rev_id], |row| {
        Ok((
            ImageKey::from_raw(row.get(0)?),
            row.get::<_, bool>(1)?,
            row.get::<_, Option<i64>>(2)?,
        ))
    })? {
        let (pic, embedded, ptype) = r?;
        let rank = super::resident::cover_rank(embedded, ptype);
        if best.is_none_or(|(b, _)| rank < b) {
            best = Some((rank, pic));
        }
    }
    Ok(Some(ItemFactsSnapshot {
        audio: audio_id.map(AudioAssetKey::from_raw),
        facts,
        first_seen_at_ms: seen,
        image_id: best.map(|(_, pic)| pic),
    }))
}

fn query_ids(conn: &CatalogProjection<'_>, sql: &str) -> Result<Vec<i64>, Error> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn entity_ids(conn: &CatalogProjection<'_>, sql: &str) -> Result<Vec<(i64, Vec<u8>)>, Error> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn load_item_evidence(
    conn: &CatalogProjection<'_>,
    item_id: i64,
    origin: Option<(i64, i64)>,
    emptied: Option<(i64, i64)>,
) -> Result<Option<DormantItemEvidence>, Error> {
    let origin_for_item = origin.filter(|o| o.0 == item_id);
    let emptied_for_item = emptied.filter(|e| e.0 == item_id);
    let origin_rev = origin_for_item.map(|o| o.1);
    let emptied_rev = emptied_for_item.map(|e| e.1);
    let Some(snap) = load_item_facts(conn, item_id, origin_rev, emptied_rev)? else {
        return Ok(None);
    };
    let pair = |kind: &str| -> Result<Option<i64>, Error> {
        if let Some((eid, erev)) = emptied_for_item
            && let Some(hit) = paired_entity(conn, "entity_emptied_memory", eid, erev, kind)?
        {
            return Ok(Some(hit));
        }
        if let Some((oid, orev)) = origin_for_item {
            return paired_entity(conn, "entity_origin_memory", oid, orev, kind);
        }
        Ok(None)
    };
    Ok(Some(DormantItemEvidence {
        source_item: SourceItemKey::from_raw(item_id),
        audio: snap.audio,
        facts: snap.facts,
        cover: snap.image_id,
        first_seen_at_ms: snap.first_seen_at_ms,
        paired_recording: pair("recording")?.map(RecordingKey::from_raw),
        paired_release: pair("release")?.map(ReleaseKey::from_raw),
        paired_group: pair("release_group")?.map(ReleaseGroupKey::from_raw),
        emptied_rev,
    }))
}

/// Reconstructs derived catalog rows for dormant/retired/merged entities by
/// delegating all domain decisions to `ritornel_domain::catalog::resolve_dormant`.
fn insert_dormant_entities(
    conn: &CatalogProjection<'_>,
    rev: i64,
    library: &Library,
    live: &Resolution,
    live_artists: &[i64],
    live_credits: &[i64],
) -> Result<(), Error> {
    let dormant_artists = query_ids(
        conn,
        "SELECT id FROM artist WHERE display_name IS NULL ORDER BY id",
    )?;
    let dormant_recs = query_ids(
        conn,
        "SELECT id FROM recording WHERE display_title IS NULL ORDER BY id",
    )?;
    let dormant_rels = entity_ids(
        conn,
        "SELECT e.id, e.public_uuid FROM entity e
         LEFT JOIN release r ON r.id = e.id
         WHERE e.kind = 'release' AND r.id IS NULL
           AND (EXISTS (SELECT 1 FROM entity_origin_memory m WHERE m.entity_id = e.id)
             OR EXISTS (SELECT 1 FROM entity_emptied_memory m WHERE m.entity_id = e.id)
             OR EXISTS (SELECT 1 FROM entity_successor s
                        WHERE s.entity_id = e.id OR s.successor_id = e.id))
         ORDER BY e.id",
    )?;
    let dormant_rgs = query_ids(
        conn,
        "SELECT id FROM release_group WHERE display_release_id IS NULL ORDER BY id",
    )?;
    let dormant_tracks = entity_ids(
        conn,
        "SELECT e.id, e.public_uuid FROM entity e
         LEFT JOIN track t ON t.id = e.id
         WHERE e.kind = 'track' AND t.id IS NULL
           AND (EXISTS (SELECT 1 FROM placement p WHERE p.track_id = e.id)
             OR EXISTS (SELECT 1 FROM history_adjustment h WHERE h.track_id = e.id)
             OR EXISTS (SELECT 1 FROM device_object d WHERE d.track_id = e.id)
             OR EXISTS (SELECT 1 FROM sync_action s WHERE s.track_id = e.id)
             OR EXISTS (SELECT 1 FROM entity_origin_memory m WHERE m.entity_id = e.id)
             OR EXISTS (SELECT 1 FROM entity_emptied_memory m WHERE m.entity_id = e.id)
             OR EXISTS (SELECT 1 FROM entity_successor s
                        WHERE s.entity_id = e.id OR s.successor_id = e.id))
         ORDER BY e.id",
    )?;

    let mut evidence = DormantEvidence {
        live_artists: live_artists
            .iter()
            .copied()
            .map(ArtistIdKey::from_raw)
            .collect(),
        live_credits: live_credits
            .iter()
            .copied()
            .map(CreditKey::from_raw)
            .collect(),
        artists: dormant_artists
            .into_iter()
            .map(ArtistIdKey::from_raw)
            .collect(),
        release_groups: dormant_rgs
            .into_iter()
            .map(ReleaseGroupKey::from_raw)
            .collect(),
        recording_merges: crate::curation_store::recording_merge_revs(conn)?,
        ..DormantEvidence::default()
    };

    for rec_id in dormant_recs {
        let emptied = memory_item_rev(conn, "entity_emptied_memory", rec_id)?;
        let origin = memory_item_rev(conn, "entity_origin_memory", rec_id)?;
        let placement_item: Option<i64> = if origin.is_none() && emptied.is_none() {
            conn.prepare_cached(
                "SELECT p.source_item_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE p.recording_id = ?1
                 ORDER BY si.retired_at_ms IS NOT NULL, si.first_seen_at_ms, p.source_item_id
                 LIMIT 1",
            )?
            .query_row([rec_id], |r| r.get(0))
            .optional()?
        } else {
            None
        };
        let item = if let Some((it, _)) = origin.or(emptied) {
            load_item_evidence(conn, it, origin, emptied)?
        } else if let Some(it) = placement_item {
            load_item_evidence(conn, it, None, None)?
        } else {
            None
        };
        evidence
            .recordings
            .push((RecordingKey::from_raw(rec_id), item));
    }

    let mut rel_uuids: HashMap<i64, Vec<u8>> = HashMap::new();
    for (rel_id, public_uuid) in dormant_rels {
        rel_uuids.insert(rel_id, public_uuid);
        let emptied = memory_item_rev(conn, "entity_emptied_memory", rel_id)?;
        let origin = memory_item_rev(conn, "entity_origin_memory", rel_id)?;
        let item = if let Some((it, _)) = origin.or(emptied) {
            load_item_evidence(conn, it, origin, emptied)?
        } else {
            None
        };
        evidence.releases.push((ReleaseKey::from_raw(rel_id), item));
    }

    let mut track_uuids: HashMap<i64, Vec<u8>> = HashMap::new();
    for (tid, public_uuid) in dormant_tracks {
        track_uuids.insert(tid, public_uuid);
        let emptied = memory_item_rev(conn, "entity_emptied_memory", tid)?;
        let origin = memory_item_rev(conn, "entity_origin_memory", tid)?;
        let fallback_item: Option<i64> = if emptied.is_none() && origin.is_none() {
            conn.prepare_cached(
                "SELECT source_item_id FROM (
                    SELECT 0 AS prio, source_item_id, source_item_id AS tie
                    FROM placement WHERE track_id = ?1
                    UNION ALL
                    SELECT 1 AS prio, source_item_id, id AS tie
                    FROM device_object WHERE track_id = ?1
                    UNION ALL
                    SELECT 2 AS prio, source_item_id, id AS tie
                    FROM sync_action WHERE track_id = ?1
                 ) ORDER BY prio, tie LIMIT 1",
            )?
            .query_row([tid], |r| r.get(0))
            .optional()?
        } else {
            None
        };
        let item_id = emptied.or(origin).map(|x| x.0).or(fallback_item);
        let item = if let Some(it) = item_id {
            load_item_evidence(conn, it, origin, emptied)?
        } else {
            None
        };
        let mut pin_stmt = conn.prepare_cached(
            "SELECT DISTINCT recording_id FROM (
                SELECT recording_id FROM placement WHERE track_id = ?1
                UNION ALL
                SELECT recording_id FROM history_adjustment
                WHERE track_id = ?1 AND recording_id IS NOT NULL
             )",
        )?;
        let pinned_recs: Vec<RecordingKey> = pin_stmt
            .query_map([tid], |r| r.get::<_, i64>(0))?
            .map(|r| r.map(RecordingKey::from_raw))
            .collect::<Result<_, _>>()?;
        evidence
            .tracks
            .push((TrackKey::from_raw(tid), pinned_recs, item));
    }

    let dormant = resolve_dormant(library, live, &evidence).map_err(Error::Corrupt)?;

    for a in &dormant.artists {
        conn.prepare_cached(
            "UPDATE artist SET display_name = ?2, display_sort_name = ?3,
                    match_name = ?4, rev = ?5
             WHERE id = ?1 AND display_name IS NULL",
        )?
        .execute((a.id.raw(), &a.name, &a.sort_name, &a.match_name, rev))?;
    }

    let mut new_credit_ids = Vec::with_capacity(dormant.new_credits.len());
    for c in &dormant.new_credits {
        conn.prepare_cached("INSERT INTO artist_credit (display_text, rev) VALUES (?1, ?2)")?
            .execute((c.text.as_str(), rev))?;
        let id = conn.last_insert_rowid();
        let mut ins = conn.prepare_cached(
            "INSERT INTO artist_credit_name
               (artist_credit_id, position, artist_id, credited_name, join_phrase, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for (pos, (aid, name, join)) in c.names.iter().enumerate() {
            ins.execute((id, pos as i64, aid.raw(), name, join, rev))?;
        }
        new_credit_ids.push(id);
    }
    let credit_id = |c: Option<Ref<CreditKey>>| -> Result<Option<i64>, Error> {
        match c {
            None => Ok(None),
            Some(Ref::Row(k)) => Ok(Some(k.raw())),
            Some(Ref::New(idx)) => new_credit_ids
                .get(idx)
                .copied()
                .ok_or(Error::Corrupt("missing dormant artist credit"))
                .map(Some),
        }
    };

    for rec in &dormant.recordings {
        conn.prepare_cached(
            "UPDATE recording SET display_title = ?2, display_artist_credit_id = ?3, rev = ?4
             WHERE id = ?1 AND display_title IS NULL",
        )?
        .execute((rec.id.raw(), &rec.title, credit_id(rec.credit)?, rev))?;
    }

    for rel in &dormant.releases {
        let uuid = rel_uuids
            .get(&rel.id.raw())
            .ok_or(Error::Corrupt("missing dormant release public_id"))?;
        conn.prepare_cached(
            "INSERT OR IGNORE INTO release
               (id, public_id, release_group_id, display_title, display_artist_credit_id,
                display_date, display_year, display_image_id, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?
        .execute((
            rel.id.raw(),
            uuid.as_slice(),
            rel.group.raw(),
            &rel.title,
            credit_id(rel.credit)?,
            &rel.date,
            rel.year,
            rel.image.map(ImageKey::raw),
            rev,
        ))?;
    }

    for rg in &dormant.groups {
        let sec_json = serde_json::to_string(&rg.secondary_types)?;
        conn.prepare_cached(
            "UPDATE release_group SET
                display_primary_type = ?2,
                display_secondary_types_json = ?3,
                display_first_date = ?4,
                display_first_year = ?5,
                display_release_id = ?6,
                presentation = ?7,
                rev = ?8
             WHERE id = ?1 AND display_release_id IS NULL",
        )?
        .execute((
            rg.id.raw(),
            &rg.primary_type,
            &sec_json,
            &rg.first_date,
            rg.first_year,
            rg.display_release.raw(),
            &rg.presentation,
            rev,
        ))?;
    }

    for trk in &dormant.tracks {
        let uuid = track_uuids
            .get(&trk.id.raw())
            .ok_or(Error::Corrupt("missing dormant track public_id"))?;
        conn.prepare_cached(
            "INSERT OR IGNORE INTO track
               (id, public_id, recording_id, release_id, display_title,
                display_artist_credit_id, display_disc_number, display_track_number,
                display_duration_ms, display_added_at_ms, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?
        .execute((
            trk.id.raw(),
            uuid.as_slice(),
            trk.recording.raw(),
            trk.release.map(ReleaseKey::raw),
            &trk.title,
            credit_id(trk.credit)?,
            trk.disc,
            trk.track,
            trk.duration_ms,
            trk.added_at_ms,
            rev,
        ))?;
    }

    Ok(())
}
