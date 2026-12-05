//! Resident catalog resolver (`ResolverTask`) and in-RAM corrections
//! evidence/proposal cache.
//!
//! Durable scan and curation writes advance `library_meta.catalog_revision` and
//! release the SQLite writer lock before waking `ResolverTask`. The resident
//! worker syncs committed durable changes into RAM, resolves the in-RAM catalog
//! off the SQLite writer, and commits derived catalog rows through
//! [`ritornel_store::LibraryStore::commit_catalog_projection`] under its
//! projection write authorizer.
//!
//! Disc layouts and album proposals are derived on demand in RAM from durable
//! `sidecar`, `lookup_response`, `source_item`, and `curation_decision` rows —
//! zero SQLite claim, evidence, or proposal tables remain.

mod evidence;
mod plan;
mod resident;
mod worker;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
#[cfg(test)]
use std::sync::mpsc;

#[cfg(test)]
use ritornel_domain::Policy;
use ritornel_domain::library::Library;
use ritornel_domain::{CATALOG_VERSION, EXTRACTOR_VERSION, NORMALIZER_VERSION, RESOLVER_VERSION};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::scan_store::VERSIONS_SETTING;
use crate::{Error, LibraryStore, WriteRequest, Written};

pub(crate) use evidence::{
    EvidenceCache, StoredValue, disagree, evidence_key, file_value, method, paths_of,
};
#[cfg(test)]
pub(crate) use evidence::{now_of, values_of};
pub(crate) use plan::Plan;
#[cfg(test)]
pub(crate) use plan::StagedPlan;
pub(crate) use resident::{
    Shown, claims_for_revision, facts_upsert, load_in, reset_answers_for_undo,
};
pub(crate) use worker::ResolverHandle;
use worker::{ExplicitMode, INTERACTIVE_WAIT_TIMEOUT};

/// Method name recorded in `library_revision` for background catalog projection commits.
pub const CATALOG_PROJECT_METHOD: &str = "catalog.project";

type Text = Option<String>;

/// Library and catalog projection watermarks from `library_meta`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Watermarks {
    pub(crate) rev: i64,
    pub(crate) catalog_rev: i64,
    pub(crate) projected_catalog_rev: i64,
}

/// Reads `(rev, catalog_revision, projected_catalog_revision)` from `library_meta`.
pub(crate) fn watermarks(connection: &Connection) -> Result<Watermarks, Error> {
    Ok(connection.query_row(
        "SELECT rev, catalog_revision, projected_catalog_revision
         FROM library_meta WHERE id = 1",
        [],
        |r| {
            Ok(Watermarks {
                rev: r.get(0)?,
                catalog_rev: r.get(1)?,
                projected_catalog_rev: r.get(2)?,
            })
        },
    )?)
}

/// What a resolution wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    pub assignments: u64,
    pub recordings: u64,
    pub releases: u64,
    pub displayed: u64,
}

/// Outcome of waiting for `ResolverTask` to project up to a target `catalog_revision`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectionWait {
    pub projected: bool,
    pub projected_catalog_revision: i64,
    pub resolved: Resolved,
}

/// Outcome of an interactive durable write followed by waiting for catalog projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedWrite {
    pub written: Written,
    pub projected: bool,
    pub projected_catalog_revision: i64,
}

/// Runs a parameterless SQL query and decodes every row with `read`.
pub(crate) fn rows<T>(
    connection: &Connection,
    sql: &str,
    read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, Error> {
    let mut stmt = connection.prepare(sql)?;
    Ok(stmt.query_map([], read)?.collect::<Result<_, _>>()?)
}

/// The MusicBrainz ID each artist row owns in `artist_key`.
pub(crate) fn artist_mbids(connection: &Connection) -> Result<HashMap<i64, String>, Error> {
    let mut mbids = HashMap::new();
    for (artist, mbid) in rows(
        connection,
        "SELECT artist_id, key_value FROM artist_key WHERE key_kind = 'mbid' ORDER BY id",
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )? {
        mbids.entry(artist).or_insert(mbid);
    }
    Ok(mbids)
}

pub(crate) fn unsigned(number: i64) -> u64 {
    u64::try_from(number).unwrap_or(0)
}

/// The library's current revision (`library_meta.rev`).
pub(crate) fn revision(connection: &Connection) -> Result<u64, Error> {
    Ok(unsigned(watermarks(connection)?.rev))
}

/// Sets a library setting at revision `rev`.
pub(crate) fn set_setting(
    connection: &Connection,
    key: &str,
    value: &str,
    rev: i64,
) -> Result<(), Error> {
    connection.execute(
        "INSERT INTO library_setting (key, value_json, rev) VALUES (?1, ?2, ?3)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, rev = excluded.rev",
        (key, value, rev),
    )?;
    Ok(())
}

fn versions(resolver: i64) -> String {
    format!(
        "{{\"extractor\":{EXTRACTOR_VERSION},\"resolver\":{resolver},\
         \"normalizer\":{NORMALIZER_VERSION},\"catalog\":{CATALOG_VERSION}}}"
    )
}

impl LibraryStore {
    pub(crate) fn load(&self) -> Result<(Library, Shown), Error> {
        self.read_snapshot(load_in)
    }

    pub(crate) fn needs_resolving(&self) -> Result<bool, Error> {
        self.read_snapshot(|conn| {
            let wm = watermarks(conn)?;
            if wm.projected_catalog_rev < wm.catalog_rev {
                return Ok(true);
            }
            let stored: Text = conn
                .query_row(
                    "SELECT value_json FROM library_setting WHERE key = ?1",
                    [VERSIONS_SETTING],
                    |r| r.get(0),
                )
                .optional()?;
            if stored.is_some_and(|v| v != versions(RESOLVER_VERSION)) {
                return Ok(true);
            }
            Ok(conn.query_row(
                "SELECT EXISTS (
                   SELECT 1 FROM source_item si
                   JOIN source_item_revision sr ON sr.id = si.current_revision_id
                   LEFT JOIN source_item_facts f ON f.revision_id = sr.id
                   WHERE si.item_kind = 'file'
                     AND (f.revision_id IS NULL OR f.extractor_version <> ?1)
                 ) OR EXISTS (
                   SELECT 1 FROM source_item si
                   JOIN source_item_revision sr ON sr.id = si.current_revision_id
                   WHERE si.item_kind = 'file'
                     AND sr.audio_asset_id IS NOT NULL AND si.retired_at_ms IS NULL
                     AND si.current_recording_id IS NULL
                 )",
                [EXTRACTOR_VERSION],
                |r| r.get(0),
            )?)
        })
    }

    pub fn resolve(&self, request: WriteRequest) -> Result<Option<(Written, Resolved)>, Error> {
        self.resolve_with(request, None)
    }

    pub(crate) fn resolve_with(
        &self,
        request: WriteRequest,
        cancel: Option<crate::JobCancel>,
    ) -> Result<Option<(Written, Resolved)>, Error> {
        self.resolver()
            .run_explicit(request, cancel, ExplicitMode::Resolve)
    }

    pub fn rebuild_display(&self, request: WriteRequest) -> Result<(Written, Resolved), Error> {
        self.resolver()
            .run_explicit(request, None, ExplicitMode::RebuildDisplay)?
            .ok_or(Error::Unchanged)
    }

    fn catch_up_catalog_with_timeout(
        &self,
        timeout: Option<std::time::Duration>,
    ) -> Result<ProjectionWait, Error> {
        let wm = self.read(watermarks)?;
        let stale = self.needs_resolving()?;
        if wm.projected_catalog_rev >= wm.catalog_rev && !stale {
            return Ok(ProjectionWait {
                projected: true,
                projected_catalog_revision: wm.projected_catalog_rev,
                resolved: Resolved::default(),
            });
        }
        Ok(self
            .resolver()
            .request_and_wait(wm.catalog_rev, stale, timeout))
    }

    pub fn catch_up_catalog(&self) -> Result<ProjectionWait, Error> {
        self.catch_up_catalog_with_timeout(Some(INTERACTIVE_WAIT_TIMEOUT))
    }

    /// Catches up any pending catalog projection without the interactive RPC
    /// deadline, for server startup and migration catch-up.
    pub fn catch_up_catalog_unbounded(&self) -> Result<ProjectionWait, Error> {
        self.catch_up_catalog_with_timeout(None)
    }

    pub(crate) fn wait_for_projection(&self, target_catalog_rev: i64) -> ProjectionWait {
        self.resolver()
            .request_and_wait(target_catalog_rev, false, Some(INTERACTIVE_WAIT_TIMEOUT))
    }

    #[cfg(test)]
    pub(crate) fn plan(&self) -> Result<Option<StagedPlan>, Error> {
        self.plan_by(&Policy::current())
    }

    #[cfg(test)]
    pub(crate) fn plan_by(&self, policy: &Policy) -> Result<Option<StagedPlan>, Error> {
        let (library, shown) = self.load()?;
        let plan = Plan::new(
            ritornel_domain::resolve(&library, policy),
            &library,
            &shown,
            policy.version,
        );
        Ok((!plan.is_empty()).then_some(StagedPlan {
            plan,
            catalog_revision: shown.catalog_revision,
        }))
    }

    #[cfg(test)]
    pub(crate) fn apply_plan(
        &self,
        request: WriteRequest,
        staged: StagedPlan,
    ) -> Result<(Written, Resolved), Error> {
        let expected = staged.catalog_revision;
        let new_entities = staged.plan.new_entities();
        let commit = self.commit_catalog_projection(
            request,
            expected,
            new_entities,
            None,
            move |projection, allocated| staged.plan.project(projection, allocated),
        )?;
        let done: Resolved = serde_json::from_str(&commit.written.result_json)?;
        Ok((commit.written, done))
    }

    #[cfg(test)]
    pub fn fail_next_catalog_projections(&self, count: usize) {
        self.resolver().fail_next_projections(count);
    }

    #[cfg(test)]
    pub fn panic_next_catalog_projection(&self) {
        self.resolver().panic_next_projection();
    }

    #[cfg(test)]
    pub fn install_catalog_pause_gate(&self) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
        self.resolver().install_pause_gate()
    }

    #[cfg(test)]
    pub fn resident_rehydrate_count(&self) -> usize {
        self.resolver().rehydrate_count()
    }
}
