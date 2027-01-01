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
//! `sidecar`, `lookup_response`, `source_item`, and `curation_decision` rows.

mod evidence;
mod list_columns;
mod plan;
mod resident;
mod titles;
mod worker;

use std::collections::{BTreeSet, HashMap};

#[cfg(feature = "test-helpers")]
use ritornel_domain::Policy;
use ritornel_domain::library::Library;
use ritornel_domain::{CATALOG_VERSION, EXTRACTOR_VERSION, NORMALIZER_VERSION, RESOLVER_VERSION};
pub(crate) use ritornel_store::ops::unsigned;
use rusqlite::Connection;
use rusqlite::types::Value;
use serde::{Deserialize, Serialize};

use crate::scan_store::VERSIONS_SETTING;
use crate::{Catalog, Error, WriteRequest, Written};

const _: () = assert!(ritornel_store::NORMALIZER_VERSION == NORMALIZER_VERSION);

pub(crate) use evidence::{
    EvidenceCache, EvidenceKey, InRamDisc, StoredValue, disagree, evidence_key, file_value, method,
    paths_of, preview_shown, read_discs, read_discs_of,
};
pub(crate) use plan::Plan;
#[cfg(feature = "test-helpers")]
pub use plan::StagedPlan;
pub(crate) use resident::{
    ResidentCatalog, Shown, load_files, load_in, reset_answers_for_undo, without_sets_of,
};
pub use resident::{claims_for_revision, facts_upsert};
pub use titles::is_all_shown;
pub(crate) use titles::{TITLE, unresolved_titles};
pub(crate) use worker::ResolverHandle;
use worker::{ExplicitMode, INTERACTIVE_WAIT_TIMEOUT};

/// Method name recorded in `library_revision` for background catalog projection commits.
pub const CATALOG_PROJECT_METHOD: &str = "catalog.project";

type Text = Option<String>;

/// Which files are read.
#[derive(Clone, Copy)]
enum Which<'a> {
    /// Those that changed after this revision, or all without one. Also those
    /// that are retired.
    Since(Option<i64>),
    /// These, by their rows.
    Only(&'a BTreeSet<i64>),
}

impl Which<'_> {
    /// The condition for a file `si` with its revision `sr`, and its parameter,
    /// `?1`.
    fn condition(self) -> Result<(&'static str, Value), Error> {
        Ok(match self {
            Self::Since(rev) => ("(?1 IS NULL OR si.rev > ?1 OR sr.rev > ?1)", rev.into()),
            Self::Only(files) => (
                "si.id IN (SELECT value FROM json_each(?1))",
                serde_json::to_string(files)?.into(),
            ),
        })
    }
}

test_helper! {
    /// Library and catalog projection watermarks from `library_meta`.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    struct Watermarks {
        pub rev: i64,
        pub catalog_rev: i64,
        pub projected_catalog_rev: i64,
    }
}

test_helper! {
    /// Reads `(rev, catalog_revision, projected_catalog_revision)` from `library_meta`.
    fn watermarks(connection: &Connection) -> Result<Watermarks, Error> {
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

test_helper! {
    /// Runs a parameterless SQL query and decodes every row with `read`.
    fn rows<T>(
        connection: &Connection,
        sql: &str,
        read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, Error> {
        let mut stmt = connection.prepare(sql)?;
        Ok(stmt.query_map([], read)?.collect::<Result<_, _>>()?)
    }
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

/// The library's current revision (`library_meta.rev`).
pub(crate) fn revision(connection: &Connection) -> Result<u64, Error> {
    Ok(unsigned(watermarks(connection)?.rev))
}

fn versions(resolver: i64) -> String {
    format!(
        "{{\"extractor\":{EXTRACTOR_VERSION},\
         \"resolver\":{resolver},\"catalog\":{CATALOG_VERSION}}}"
    )
}

/// Whether nothing but titles waits for a projection and the library's last one was by
/// this build's versions. `None` where it records no versions and nothing
/// else says that it was not.
fn projected_as_now(connection: &Connection) -> Result<Option<bool>, Error> {
    if !is_all_shown(connection)? {
        return Ok(Some(false));
    }
    Ok(connection.query_row(
        "SELECT derived_schema_version = ?1 AND normalizer_version = ?2
                AND (SELECT value_json = ?3 FROM library_setting WHERE key = ?4)
         FROM library_meta WHERE id = 1",
        (
            ritornel_store::DERIVED_SCHEMA_VERSION,
            NORMALIZER_VERSION,
            versions(RESOLVER_VERSION),
            VERSIONS_SETTING,
        ),
        |r| r.get(0),
    )?)
}

impl Catalog {
    /// Whether nothing derived from files can be stale, told without looking
    /// at any file. A write that gives a file another revision advances
    /// `catalog_revision`, and the projection that catches up with it
    /// extracts again whatever has no facts or another extractor's, in the
    /// transaction that records its versions. Where none are recorded, the
    /// files must be looked at. A title that a person corrected changes no file.
    pub fn catalog_is_current(&self) -> Result<bool, Error> {
        Ok(self.read(projected_as_now)? == Some(true))
    }

    test_helper! {
        fn load(&self) -> Result<(Library, Shown), Error> {
            self.read_snapshot(load_in)
        }
    }

    test_helper! {
        fn needs_resolving(&self) -> Result<bool, Error> {
            self.read_snapshot(|conn| {
                if projected_as_now(conn)? == Some(false) {
                    return Ok(true);
                }
                Ok(conn.query_row(
                    "SELECT EXISTS (
                       SELECT 1 FROM source_item si
                       JOIN source_item_revision sr ON sr.id = si.current_revision_id
                       LEFT JOIN source_item_facts f ON f.revision_id = sr.id
                       WHERE si.item_kind = 'file'
                         AND (f.revision_id IS NULL OR f.extractor_version <> ?1 OR NOT f.gain_read)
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
    }

    pub fn resolve(&self, request: WriteRequest) -> Result<Option<(Written, Resolved)>, Error> {
        self.resolve_with(request, None)
    }

    pub(crate) fn resolve_with(
        &self,
        request: WriteRequest,
        cancel: Option<crate::JobCancel>,
    ) -> Result<Option<(Written, Resolved)>, Error> {
        self.resolver
            .run_explicit(request, cancel, ExplicitMode::Resolve)
    }

    /// Has a look for joins, or a projection that nobody asked for, end soon, and none begin.
    /// The next start does what is left. Corrections, previews and jobs go on.
    pub fn stop_resolving(&self) {
        self.resolver.stop_resolving();
    }

    pub fn rebuild_display(&self, request: WriteRequest) -> Result<(Written, Resolved), Error> {
        self.resolver
            .run_explicit(request, None, ExplicitMode::RebuildDisplay)?
            .ok_or(Error::Unchanged)
    }

    fn catch_up_catalog_with_timeout(
        &self,
        timeout: Option<std::time::Duration>,
        on_begin: impl FnOnce(),
        progress: Option<std::sync::Arc<dyn Fn(u64, u64) + Send + Sync>>,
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
        on_begin();
        self.resolver
            .request_and_wait(wm.catalog_rev, stale, timeout, progress)
    }

    pub fn catch_up_catalog(&self) -> Result<ProjectionWait, Error> {
        self.catch_up_catalog_with_timeout(Some(INTERACTIVE_WAIT_TIMEOUT), || {}, None)
    }

    /// Waits until all that was changed is shown, for who only reads that. Titles are,
    /// while the library is still to be resolved after them.
    pub(crate) fn wait_until_shown(&self) -> Result<(), Error> {
        if self.read(unresolved_titles)?.is_none() {
            self.catch_up_catalog()?;
        }
        Ok(())
    }

    /// Catches up any pending catalog projection without the interactive RPC
    /// deadline, for server startup and migration catch-up.
    pub fn catch_up_catalog_unbounded(&self) -> Result<ProjectionWait, Error> {
        self.catch_up_catalog_with_timeout(None, || {}, None)
    }

    /// As [`catch_up_catalog_unbounded`](Self::catch_up_catalog_unbounded),
    /// invoking `on_begin` only when catalog work is actually pending and
    /// forwarding lock-free `(done, total)` track counts to `progress`.
    pub fn catch_up_catalog_unbounded_with(
        &self,
        on_begin: impl FnOnce(),
        progress: Option<std::sync::Arc<dyn Fn(u64, u64) + Send + Sync>>,
    ) -> Result<ProjectionWait, Error> {
        self.catch_up_catalog_with_timeout(None, on_begin, progress)
    }

    pub(crate) fn wait_for_projection(&self, target_catalog_rev: i64) -> ProjectionWait {
        self.resolver
            .request_and_wait(
                target_catalog_rev,
                false,
                Some(INTERACTIVE_WAIT_TIMEOUT),
                None,
            )
            .unwrap_or_default()
    }
}

#[cfg(feature = "test-helpers")]
impl Catalog {
    pub fn plan(&self) -> Result<Option<StagedPlan>, Error> {
        self.plan_by(&Policy::current())
    }

    pub fn plan_by(&self, policy: &Policy) -> Result<Option<StagedPlan>, Error> {
        let (mut library, shown) = self.load()?;
        self.read_snapshot(|connection| {
            let (artists, cache) = (self.artwork.artists, &mut Default::default());
            crate::reconciliation::load(connection, artists, cache, &mut library)
        })?;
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

    pub fn apply_plan(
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
            move |projection, allocated| staged.plan.project(projection, allocated, None),
        )?;
        let done: Resolved = serde_json::from_str(&commit.written.result_json)?;
        Ok((commit.written, done))
    }
}
