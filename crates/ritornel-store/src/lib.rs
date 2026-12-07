//! Pure-SQLite storage layer: connection pools, migrations, typed row decoding,
//! `ServerStore`, `LibraryStore`, jobs, links, service sessions, and store-owned
//! invalidation tracking.
//!
//! Nothing in this crate reads the system clock or system entropy directly:
//! stores take a [`Clock`] and an [`Entropy`], and tests run in memory with
//! deterministic ones.

// Tests may unwrap and index. Everything else is held to the workspace's
// lints, which CI denies.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

mod clock;
pub mod cold;
pub mod curation;
mod entropy;
mod error;
pub mod history_record;
pub mod id;
pub mod invalidation;
pub mod jobs;
pub mod library_store;
pub mod link_store;
pub mod migrate;
pub mod ops;
mod platform;
pub mod ratings;
pub mod replica;
mod secret;
mod server_store;
pub mod service_session;
pub mod sql_row;
pub mod sqlite;
#[cfg(test)]
mod testing;

#[doc(hidden)]
pub use rusqlite;

/// The schema version of a freshly migrated `library.db`.
pub const LIBRARY_SCHEMA_VERSION: i64 = migrate::LIBRARY.len() as i64;

/// The schema version of a freshly migrated `server.db`.
pub const SERVER_SCHEMA_VERSION: i64 = migrate::SERVER.len() as i64;

pub use clock::{Clock, SystemClock};
pub use curation::{ExcludeRecord, active_curation_rows, active_exclusions};
pub use entropy::{Entropy, OsEntropy};
pub use error::Error;
pub use history_record::{HistorySnapshotToken, observation_uuid};
pub use id::{new_id, new_ids};
pub use invalidation::InvalidationSet;
pub use jobs::{Job, JobCancel, JobState, JobStop, NewJob, Progress, step_command};
pub use library_store::{
    AllocatedEntity, BindingRecord, CatalogDurableDelta, CatalogProjection,
    CatalogProjectionCommit, Client, Command, CommitHook, Committed, DERIVED_SCHEMA_VERSION,
    Fingerprint, HistoryInputHook, HistoryInputs, HistoryProjection, HistoryRebuildGuard,
    LibraryMeta, LibraryStore, NORMALIZER_VERSION, OWN_PLAYER, SubjectKind, Write, WriteRequest,
    Written, add_player_endpoint, list_catalog_revisions,
};
pub use link_store::{HubLink, LinkSession};
pub use ops::{
    LIBRARY_TABLES, LibraryTableManifest, LibraryTableRole, OpsTableError, SERVER_TABLES,
    TableManifest, library_table, server_table,
};
#[cfg(feature = "test-helpers")]
pub use replica::totals_since_sql;
pub use replica::{
    REPLICA_SCHEMA, ReplicaAlbumTotal, ReplicaRecordingState, read_totals_since,
    sync_replica_totals,
};
/// What a server, a session and every stored entity is named by. The type
/// is the contract's.
pub use ritornel_contract::Id;
pub use secret::{SessionToken, Signer, verify_signature};
pub use server_store::{
    BackupFailed, BackupTaken, Changed, Role, ServerIdentity, ServerStore, SettingChange,
};
pub use service_session::{PlaceCheck, ScrobblingPlace, ServiceKey, ServiceSession};
pub use sql_row::SelectSpec;
pub use sqlite::SQLITE_VERSION;
