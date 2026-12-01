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
//!   each listen to the history ingest call in `history_store`.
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

mod answer_store;
#[cfg(test)]
mod answer_tests;
mod artist_pictures;
pub mod backup;
mod clock;
pub mod covers;
mod delivery_store;
#[cfg(feature = "portable-sync")]
mod device_counter;
#[cfg(feature = "portable-sync")]
mod device_log;
mod entropy;
mod error;
mod evidence_store;
#[cfg(test)]
mod evidence_tests;
mod export;
mod history_facts;
mod history_heard;
mod history_pages;
#[cfg(test)]
mod history_size;
mod history_store;
mod history_stream;
mod history_streams;
mod id;
mod identity_store;
#[cfg(test)]
mod identity_tests;
mod import_store;
mod inspect;
pub mod invent;
mod jobs;
mod library_store;
mod link_store;
mod list;
mod lookup_store;
mod media;
#[cfg(test)]
mod media_fixtures;
mod migrate;
mod platform;
pub mod playback;
mod proposal_store;
#[cfg(test)]
mod proposal_tests;
mod ratings;
mod record_health;
mod replay_gain;
mod resolve_store;
mod scan;
mod scan_store;
#[cfg(test)]
mod scan_tests;
#[cfg(test)]
mod schema_snapshot;
mod secret;
mod server_store;
mod service_session;
mod sqlite;
mod stats;
mod stream_import;
#[cfg(feature = "portable-sync")]
pub mod sync;
#[cfg(test)]
mod sync_schema_tests;
#[cfg(test)]
mod testing;
mod timekeeping;
pub mod transcode;
mod walk;

/// The schema version of a freshly migrated `library.db`.
pub const LIBRARY_SCHEMA_VERSION: i64 = migrate::LIBRARY.len() as i64;

/// The schema version of a freshly migrated `server.db`.
pub const SERVER_SCHEMA_VERSION: i64 = migrate::SERVER.len() as i64;

pub use artist_pictures::{
    KnownPictureFolder, LastPictureImport, PictureFolder, PicturesImported, check_picture_folder,
};
pub use clock::{Clock, SystemClock};
pub use delivery_store::{
    DELIVERY_METHOD, Due, ELIGIBILITY_VERSION, Held, Playing, RECHECK_AFTER_MS, SEND_WITHIN_MS,
    Settled,
};
#[cfg(feature = "portable-sync")]
pub use device_counter::{
    COUNTER_INGEST_METHOD, CounterEntry, DeviceCounterIngested, DeviceCounterRead, LatestCounter,
    MAX_PLAUSIBLE_DELTA,
};
#[cfg(feature = "portable-sync")]
pub use device_log::{DeviceLogIngested, DeviceLogInventory, DeviceLogRead, SendingTo};
pub use entropy::{Entropy, OsEntropy};
pub use error::Error;
pub use evidence_store::{LAYOUTS_METHOD, SIDECARS_METHOD};
pub use export::{EXPORT_FORMAT, EXPORT_VERSION, Exported};
pub use history_pages::Today;
pub use history_store::{
    CorrectionTargets, INGEST_METHOD, IngestOutcome, Ingested, LISTEN_RECORD_VERSION, ListenRecord,
    ListenRow, ListenerZones, Observations, PlayCursor, PlayRow, Rebuilt, SendStamps,
    ZonePeriodRow,
};
pub use id::new_id;
pub use identity_store::is_policy;
pub use import_store::{
    Doubtful, ImportReport, LOVES_METHOD, LoveRow, MATCH_METHOD, SERVICES, ServiceAccount,
    TrackDetail,
};
pub use inspect::{
    InspectTableError, LibraryConflicts, LibraryQueueDepths, ServerOutboxPage, ServerQueueDepths,
};
pub use jobs::{Job, JobCancel, JobState, JobStop, NewJob, Progress, step_command};
pub use library_store::{
    Client, Command, CommitHook, Committed, Fingerprint, LibraryMeta, LibraryStore, SubjectKind,
    WriteRequest, Written,
};
pub use link_store::{HubLink, LinkSession};
pub use list::{ListError, View};
pub use lookup_store::{Asked, FACTS_METHOD, KeptReply, reads_as_disc_reply};
pub use ratings::Said;
pub use record_health::{Dismissal, Failing, LostScrobbles};
pub use resolve_store::Resolved;
/// What a server, a session and every stored entity is named by. The type
/// is the contract's.
pub use ritornel_contract::Id;
pub use ritornel_domain::history::GROUPER_VERSION;
/// The wall clock in a zone at an instant: what a local date is read with.
pub use ritornel_domain::history::{LocalTime, known_zone, local_time, start_of_day_ms};
pub use scan::{ScanRun, ScanSettings, run_scan, scan_summary};
pub use scan_store::Source;
pub use secret::{SessionToken, Signer, verify_signature};
pub use server_store::{
    BackupFailed, BackupTaken, Changed, Role, ServerIdentity, ServerStore, SettingChange,
};
pub use service_session::{PlaceCheck, ScrobblingPlace, ServiceKey, ServiceSession};
pub use sqlite::SQLITE_VERSION;
pub use stream_import::{APPLY_METHOD, StoredRun, UNDO_METHOD};

/// The version of the play rule in force, which a dry run's report records.
pub const PLAY_RULE_VERSION: i64 = ritornel_domain::history::PlayRule::CURRENT.version;
pub use timekeeping::{SystemTimekeeper, Timekeeper, clock_boot};
pub use walk::{FolderId, folder_id, is_hidden_name};
