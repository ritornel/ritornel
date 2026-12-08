use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ritornel_contract::Id;
use ritornel_domain::Policy;
use ritornel_domain::key::{RecordingKey, ReleaseKey, TrackKey};
use ritornel_domain::library::{Candidate, Item, ItemOut, Ref, Resolution};
use rusqlite::Connection;

use super::{Lookup, diag_unsigned, read_diagnostic};
use crate::dry_run::{
    Binding, DryRun, DryRunParams, ItemChange, ItemOutcome, PolicyOverrides, PolicyValues,
};
use crate::resolver_task::{Plan, rows};
use crate::{Catalog, Error};

struct DryRunRows {
    claims_stale: bool,
    releases: HashMap<ReleaseKey, (Id, Option<String>)>,
}

impl DryRunRows {
    fn read(connection: &Connection) -> Result<Self, Error> {
        let claims_stale = connection.query_row(
            "SELECT EXISTS (
               SELECT 1 FROM source_item si
               JOIN source_item_revision sr ON sr.id = si.current_revision_id
               LEFT JOIN source_item_facts f ON f.revision_id = sr.id
               WHERE si.item_kind = 'file'
                 AND (f.revision_id IS NULL OR f.extractor_version <> ?1)
             )",
            [ritornel_domain::EXTRACTOR_VERSION],
            ritornel_store::sql_row::scalar,
        )?;
        let releases = rows(
            connection,
            "SELECT id, public_uuid, display_title FROM release",
            |row| {
                let key = ReleaseKey::from_raw(row.get("id")?);
                let id = Id::from_bytes(row.get("public_uuid")?);
                Ok((key, (id, row.get("display_title")?)))
            },
        )?;
        Ok(Self {
            claims_stale,
            releases: releases.into_iter().collect(),
        })
    }
}

fn policy_with(overrides: &PolicyOverrides) -> Policy {
    let base = overrides
        .version
        .and_then(|version| i64::try_from(version).ok())
        .and_then(Policy::of_version)
        .unwrap_or_else(Policy::current);
    Policy {
        bind_max: overrides.bind_max.unwrap_or(base.bind_max),
        min_gap: overrides.min_gap.unwrap_or(base.min_gap),
        review_below: overrides.review_below.unwrap_or(base.review_below),
        duration_grace_ms: overrides
            .duration_grace_ms
            .map_or(base.duration_grace_ms, |ms| {
                i64::try_from(ms).unwrap_or(i64::MAX)
            }),
        fold_accents: overrides.fold_accents.unwrap_or(base.fold_accents),
        discs_from_folders: overrides
            .discs_from_folders
            .unwrap_or(base.discs_from_folders),
        disc_from_album_title: overrides
            .disc_from_album_title
            .unwrap_or(base.disc_from_album_title),
        tags_bind_across_albums: overrides
            .tags_bind_across_albums
            .unwrap_or(base.tags_bind_across_albums),
        across_albums_within_ms: overrides
            .across_albums_within_ms
            .map_or(base.across_albums_within_ms, |ms| {
                i64::try_from(ms).unwrap_or(i64::MAX)
            }),
        tracks_of_one_release_differ: overrides
            .tracks_of_one_release_differ
            .unwrap_or(base.tracks_of_one_release_differ),
        marker_list: overrides
            .marker_list
            .and_then(|list| u8::try_from(list).ok())
            .unwrap_or(base.marker_list),
        ..base.clone()
    }
}

fn policy_values(policy: &Policy) -> PolicyValues {
    PolicyValues {
        resolver_version: diag_unsigned(policy.version).unwrap_or(0),
        exact: Policy::of_version(policy.version).as_ref() == Some(policy),
        bind_max: policy.bind_max,
        min_gap: policy.min_gap,
        review_below: policy.review_below,
        duration_grace_ms: diag_unsigned(policy.duration_grace_ms).unwrap_or(0),
        fold_accents: policy.fold_accents,
        discs_from_folders: policy.discs_from_folders,
        disc_from_album_title: policy.disc_from_album_title,
        tags_bind_across_albums: policy.tags_bind_across_albums,
        across_albums_within_ms: diag_unsigned(policy.across_albums_within_ms).unwrap_or(0),
        tracks_of_one_release_differ: policy.tracks_of_one_release_differ,
        marker_list: u64::from(policy.marker_list),
    }
}

impl Lookup<'_> {
    fn release_now(&self, item: &Item) -> Option<ReleaseKey> {
        let appearance = item.current?.appearance?;
        let release = self.library.appearances.get(&appearance)?.1?;
        Some(self.canonical(release))
    }

    fn now(&self, item: &Item, rows: &DryRunRows) -> Result<Option<Binding>, Error> {
        let Some(current) = item.current else {
            return Ok(None);
        };
        let decision = self.decision(item.id);
        let nearest = decision
            .map(|d| self.nearest_from_evidence(&d.evidence, None))
            .transpose()?
            .flatten();
        let release = self.release_now(item);
        let shown = release.and_then(|row| rows.releases.get(&row));
        Ok(Some(Binding {
            recording_id: self.recording_id(current.recording).map(Into::into),
            method: Some(current.method.as_str().to_owned()),
            score: decision.map(|d| d.score),
            needs_review: current.needs_review,
            release_id: (shown.map(|(id, _)| *id)).map(Into::into),
            release_title: shown.and_then(|(_, title)| title.clone()),
            disc: item.facts.disc.and_then(diag_unsigned),
            nearest,
        }))
    }
}

type Placed = HashMap<Ref<TrackKey>, (Option<Ref<ReleaseKey>>, Option<i64>)>;

fn placed(resolution: &Resolution) -> Placed {
    resolution
        .appearances
        .iter()
        .map(|appearance| {
            let release = appearance
                .release
                .and_then(|at| resolution.releases.get(at))
                .map(|release| release.r);
            (appearance.r, (release, appearance.disc))
        })
        .collect()
}

fn release_after(lookup: &Lookup<'_>, placed: &Placed, out: &ItemOut) -> Option<Ref<ReleaseKey>> {
    let appearance = out.appearance?;
    match placed.get(&appearance) {
        Some((release, _)) => *release,
        None => match appearance {
            Ref::Row(row) => {
                let release = lookup.library.appearances.get(&row)?.1?;
                Some(Ref::Row(lookup.canonical(release)))
            }
            Ref::New(_) => None,
        },
    }
}

fn after_binding(
    lookup: &Lookup<'_>,
    rows: &DryRunRows,
    resolution: &Resolution,
    placed: &Placed,
    item: &Item,
    out: &ItemOut,
) -> Result<Option<Binding>, Error> {
    let Some(recording) = out.recording else {
        return Ok(None);
    };
    let release = release_after(lookup, placed, out);
    let projected = release.and_then(|release| {
        resolution
            .releases
            .iter()
            .find(|out| out.r == release)
            .map(|out| out.title.clone())
    });
    let (release_id, release_title) = match release {
        Some(Ref::Row(row)) => match rows.releases.get(&row) {
            Some((id, title)) => (Some(*id), projected.unwrap_or_else(|| title.clone())),
            None => (None, projected.flatten()),
        },
        Some(Ref::New(_)) => (None, projected.flatten()),
        None => (None, None),
    };
    let decision = out.decision.as_ref();
    let nearest = match decision.and_then(|decision| decision.evidence.candidates.first()) {
        Some(Candidate {
            item,
            distance,
            penalties,
        }) => {
            let held = decision
                .and_then(|decision| decision.evidence.withheld)
                .map(|withheld| match withheld.recording {
                    Some(Ref::Row(row)) => Some(row),
                    _ => None,
                });
            lookup.nearest(*item, *distance, penalties.as_ref(), held)?
        }
        None => None,
    };
    let disc = match out
        .appearance
        .and_then(|appearance| placed.get(&appearance))
    {
        Some((_, disc)) => *disc,
        None => item.facts.disc,
    };
    Ok(Some(Binding {
        recording_id: match recording {
            Ref::Row(row) => lookup.recording_id(row).map(Into::into),
            Ref::New(_) => None,
        },
        method: decision
            .map(|decision| decision.method.as_str().to_owned())
            .or_else(|| {
                item.current
                    .map(|current| current.method.as_str().to_owned())
            }),
        score: decision.map(|decision| decision.score),
        needs_review: match decision {
            Some(decision) => decision.needs_review,
            None => item.current.is_some_and(|c| c.needs_review),
        },
        release_id: release_id.map(Into::into),
        release_title,
        disc: disc.and_then(diag_unsigned),
        nearest,
    }))
}

fn compare_dry_run(
    lookup: &Lookup<'_>,
    rows: &DryRunRows,
    plan: &Plan,
    policy: &Policy,
    detail: bool,
) -> Result<DryRun, Error> {
    let library = lookup.library;
    let resolution = plan.resolution();
    let placed = placed(resolution);
    let mut run = DryRun {
        policy: policy_values(policy),
        library_revision: lookup.rows.revision,
        claims_stale: rows.claims_stale,
        would_write: !plan.is_empty(),
        items: library.items.len() as u64,
        unchanged: 0,
        would_change: 0,
        recordings_changed: 0,
        pinned: 0,
        blocked: 0,
        merges: 0,
        splits: 0,
        reviews_now: 0,
        reviews_after: 0,
        reviews_cleared: 0,
        reviews_added: 0,
        releases_now: 0,
        releases_after: 0,
        changes: Vec::new(),
    };
    let mut joined: HashMap<Ref<RecordingKey>, BTreeSet<RecordingKey>> = HashMap::new();
    let mut parted: BTreeMap<RecordingKey, HashSet<Ref<RecordingKey>>> = BTreeMap::new();
    let (mut releases_now, mut releases_after) = (HashSet::new(), HashSet::new());
    for (item, out) in library.items.iter().zip(&resolution.items) {
        let outcome = if out.pinned {
            ItemOutcome::Pinned
        } else if out.changed {
            ItemOutcome::WouldChange
        } else if out.blocked {
            ItemOutcome::Blocked
        } else {
            ItemOutcome::Unchanged
        };
        let now = item
            .current
            .map(|current| lookup.canonical(current.recording));
        let next = out.recording.map(|recording| match recording {
            Ref::Row(row) => Ref::Row(lookup.canonical(row)),
            Ref::New(at) => Ref::New(at),
        });
        match outcome {
            ItemOutcome::Unchanged => run.unchanged += 1,
            ItemOutcome::WouldChange => {
                run.would_change += 1;
                if next != now.map(Ref::Row) {
                    run.recordings_changed += 1;
                }
            }
            ItemOutcome::Pinned => run.pinned += 1,
            ItemOutcome::Blocked => run.blocked += 1,
        }
        if item.retired {
            continue;
        }
        let reviewed_now = item.current.is_some_and(|c| c.needs_review);
        let reviewed_after = out
            .decision
            .as_ref()
            .map_or(reviewed_now, |decision| decision.needs_review);
        run.reviews_now += u64::from(reviewed_now);
        run.reviews_after += u64::from(reviewed_after);
        run.reviews_cleared += u64::from(reviewed_now && !reviewed_after);
        run.reviews_added += u64::from(reviewed_after && !reviewed_now);
        if let (Some(now), Some(next)) = (now, next) {
            joined.entry(next).or_default().insert(now);
            parted.entry(now).or_default().insert(next);
        }
        releases_now.extend(lookup.release_now(item));
        releases_after.extend(release_after(lookup, &placed, out));
        if detail && outcome != ItemOutcome::Unchanged {
            run.changes.push(ItemChange {
                outcome,
                file: lookup.file(item)?,
                now: lookup.now(item, rows)?,
                after: after_binding(lookup, rows, resolution, &placed, item, out)?,
            });
        }
    }
    let less_one = |count: usize| count.saturating_sub(1) as u64;
    run.merges = joined.values().map(|now| less_one(now.len())).sum();
    run.splits = parted.values().map(|next| less_one(next.len())).sum();
    run.releases_now = releases_now.len() as u64;
    run.releases_after = releases_after.len() as u64;
    Ok(run)
}

impl Catalog {
    /// A policy dry run: resolves the library again by the policy scans use,
    /// or by the policy and overrides `params` names, without writing.
    pub fn dry_run(&self, params: &DryRunParams) -> Result<DryRun, Error> {
        let ((library, shown, rows), dry_rows) = self.read_snapshot(|connection| {
            Ok((read_diagnostic(connection)?, DryRunRows::read(connection)?))
        })?;
        let lookup = Lookup::new(&library, &shown, &rows);
        let policy = policy_with(&params.policy);
        let resolution = ritornel_domain::resolve(&library, &policy);
        let plan = Plan::new(resolution, &library, &shown, policy.version);
        compare_dry_run(&lookup, &dry_rows, &plan, &policy, params.detail)
    }
}
