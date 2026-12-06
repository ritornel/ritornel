//! Both stores, migrations, writers, jobs, outbox, scanner, playback and the
//! sync module. A library with no listener: only `ritornel-server` links it.
//!
//! What is here so far is the two stores and the first job:
//!
//! - How a database file is opened ([`SQLITE_VERSION`], one writer thread,
//!   read-only readers), and the migration runner.
//! - The [`ServerStore`], which holds this server's identity, the local
//!   credential's session, where each named root is, and the jobs.
//! - The [`LibraryStore`], which creates and opens a library and is the one
//!   way to write it.
//! - The scan ([`ScanRun`]): it walks a root, reads what is new or changed
//!   without writing anything there, records it, and resolves the library
//!   with the pure resolver in `ritornel-domain`.
//! - The [`playback`] module: the player, its queue and session, the
//!   listen recorder and the audio pipeline, and the outbox that delivers
//!   each listen to the history ingest call in `ritornel-history`.
//!
//! Nothing reads the system clock or the system's random numbers directly.
//! A store is given a [`Clock`] and an [`Entropy`], and every time, ID, key
//! and token comes from those, so a test runs in memory with fixed ones.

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

#[cfg(test)]
mod answer_tests;
#[cfg(test)]
mod artist_pictures_tests;
pub mod backup;
#[cfg(test)]
mod covers_tests;
#[cfg(test)]
mod evidence_tests;
#[cfg(test)]
mod history_size;
#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod identity_tests;
mod inspect;
pub mod invent;
#[cfg(test)]
mod list_tests;
#[cfg(test)]
mod media_fixtures;
mod platform;
pub mod playback;
#[cfg(test)]
mod proposal_tests;
#[cfg(test)]
mod replay_gain_tests;
#[cfg(test)]
mod resolver_task_tests;
#[cfg(test)]
mod scan_tests;
#[cfg(test)]
mod schema_snapshot;
mod store_bridge;
#[cfg(test)]
mod store_tests;
#[cfg(feature = "portable-sync")]
pub mod sync;
#[cfg(test)]
mod sync_schema_tests;
#[cfg(test)]
mod testing;
mod timekeeping;
#[cfg(feature = "transcode")]
pub(crate) use ritornel_transcode as transcode;

pub use ritornel_catalog::covers;
#[cfg(test)]
pub(crate) use ritornel_catalog::media;
#[cfg(feature = "transcode")]
pub(crate) use ritornel_catalog::replay_gain;
use ritornel_catalog::scan;
pub(crate) use ritornel_catalog::{
    artist_pictures, curation_store, list, lookup_store, resolver_task, scan_store, walk,
};

pub(crate) use ritornel_store::{
    id, jobs, library_store, link_store, migrate, service_session, sqlite,
};

/// The schema version of a freshly migrated `library.db`.
pub const LIBRARY_SCHEMA_VERSION: i64 = ritornel_store::LIBRARY_SCHEMA_VERSION;

/// The schema version of a freshly migrated `server.db`.
pub const SERVER_SCHEMA_VERSION: i64 = ritornel_store::SERVER_SCHEMA_VERSION;

pub use artist_pictures::{
    ImageFolder, ImagesImported, KnownPictureFolder, LastPictureImport, check_picture_folder,
};
pub use curation_store::is_policy;
pub use inspect::{
    InspectTableError, LibraryConflicts, LibraryQueueDepths, ServerOutboxPage, ServerQueueDepths,
};
pub use list::{ListError, View};
pub use lookup_store::{Asked, KeptReply, reads_as_disc_reply};
pub use resolver_task::{CATALOG_PROJECT_METHOD, ProjectedWrite, ProjectionWait, Resolved};
/// What a server, a session and every stored entity is named by. The type
/// is the contract's.
pub use ritornel_contract::Id;
pub use ritornel_domain::history::GROUPER_VERSION;
/// The wall clock in a zone at an instant: what a local date is read with.
pub use ritornel_domain::history::{LocalTime, known_zone, local_time, start_of_day_ms};
pub use ritornel_domain::library::Kind as EntityKind;
pub use ritornel_domain::{
    CATALOG_VERSION, EXTRACTOR_VERSION, NORMALIZER_VERSION, RESOLVER_VERSION,
};
pub use ritornel_history::{
    APPLY_METHOD, CorrectionTargets, DELIVERY_METHOD, Dismissal, Doubtful, Due,
    ELIGIBILITY_VERSION, EXPORT_FORMAT, EXPORT_VERSION, Exported, Failing, Held, History,
    INGEST_METHOD, ImportReport, IngestOutcome, Ingested, LISTEN_RECORD_VERSION, LOVES_METHOD,
    ListenRecord, ListenRow, ListenerZones, LostScrobbles, LoveRow, MATCH_METHOD, Observations,
    PlayCursor, PlayRow, Playing, RECHECK_AFTER_MS, Rebuilt, SEND_WITHIN_MS, SERVICES, Said,
    SendStamps, ServiceAccount, Settled, StoredRun, Today, TrackDetail, UNDO_METHOD, ZonePeriodRow,
    dismiss_record, failing_deliveries, failing_jobs, record_dismissal, session_refused,
};
#[cfg(feature = "portable-sync")]
pub use ritornel_history::{
    COUNTER_INGEST_METHOD, CounterEntry, DeviceCounterIngested, DeviceCounterRead,
    DeviceLogIngested, DeviceLogInventory, DeviceLogRead, LatestCounter, MAX_PLAUSIBLE_DELTA,
    SendingTo,
};
pub use ritornel_store::{
    BackupFailed, BackupTaken, Changed, Client, Clock, Command, CommitHook, Committed, Entropy,
    Error, Fingerprint, HubLink, InvalidationSet, Job, JobCancel, JobState, JobStop, LibraryMeta,
    LinkSession, NewJob, OsEntropy, PlaceCheck, Progress, Role, SQLITE_VERSION, ScrobblingPlace,
    SelectSpec, ServerIdentity, ServiceKey, ServiceSession, SessionToken, SettingChange, Signer,
    SubjectKind, SystemClock, WriteRequest, Written, new_id, step_command, verify_signature,
};
pub use scan::{ScanRun, ScanSettings, run_scan, scan_summary};
pub use scan_store::{SIDECARS_METHOD, Source};
pub use store_bridge::{LibraryStore, ServerStore};

/// The version of the play rule in force, which a dry run's report records.
pub const PLAY_RULE_VERSION: i64 = ritornel_domain::history::PlayRule::CURRENT.version;
pub use timekeeping::{SystemTimekeeper, Timekeeper, clock_boot};
pub use walk::{FolderId, folder_id, is_hidden_name};
