//! Backups, portable sync, inspection, and wiring over the catalog, history,
//! transcode, and store crates. A library with no listener: only
//! `ritornel-server` links it.
//!
//! What is here:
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
//! - How a release is identified at online services ([`identification`]), and
//!   how a provider's release reads to the merge of credits
//!   ([`album_credits`]).
//! - What an album's covers are looked for by ([`artwork`]), and what a listener
//!   chooses from ([`artwork_tiles`]).
//! - Backups, portable sync, and `library.db`/`server.db` inspection (`inspect`).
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

pub mod album_credits;
#[cfg(test)]
mod answer_tests;
pub mod artist_links;
#[cfg(test)]
mod artist_pictures_tests;
#[cfg(test)]
mod artist_redirect_tests;
pub mod artwork;
#[cfg(test)]
mod artwork_choice_tests;
#[cfg(test)]
mod artwork_tests;
pub mod artwork_tiles;
pub mod backup;

#[cfg(test)]
mod covers_tests;
mod credit_format;
pub mod credit_page;
pub mod credit_sources;
#[cfg(test)]
mod credit_tests;
#[cfg(test)]
mod evidence_tests;
#[cfg(all(test, feature = "portable-sync"))]
mod first_scan_series_tests;
#[cfg(test)]
mod first_scan_tests;
#[cfg(test)]
mod history_size;
#[cfg(test)]
mod history_tests;
pub mod identification;
#[cfg(test)]
mod identification_tests;
#[cfg(test)]
mod identity_tests;
mod inspect;
#[cfg(any(test, feature = "invent"))]
pub mod invent;
#[cfg(test)]
mod list_tests;
pub mod match_candidates;
#[cfg(test)]
mod media_fixtures;
#[cfg(test)]
mod platform;
#[cfg(test)]
mod proposal_tests;
pub mod reconciliation;
#[cfg(all(test, feature = "transcode"))]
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
#[cfg(feature = "transcode")]
pub(crate) use ritornel_transcode as transcode;

pub use ritornel_catalog::coverage;
pub use ritornel_catalog::covers;
#[cfg(test)]
pub(crate) use ritornel_catalog::media;
#[cfg(feature = "transcode")]
pub(crate) use ritornel_catalog::replay_gain;
use ritornel_catalog::scan;
pub(crate) use ritornel_catalog::{
    artist_pictures, list, lookup_store, resolver_task, scan_store, walk,
};

#[cfg(feature = "portable-sync")]
pub(crate) use ritornel_store::jobs;
#[cfg(any(test, feature = "invent", feature = "portable-sync"))]
pub(crate) use ritornel_store::library_store;
pub(crate) use ritornel_store::{migrate, service_session, sqlite};

/// The schema version of a freshly migrated `library.db`.
pub const LIBRARY_SCHEMA_VERSION: i64 = ritornel_store::LIBRARY_SCHEMA_VERSION;

/// The derived-table schema version expected in `library_meta`.
pub const DERIVED_SCHEMA_VERSION: i64 = ritornel_store::DERIVED_SCHEMA_VERSION;

/// The schema version of a freshly migrated `server.db`.
pub const SERVER_SCHEMA_VERSION: i64 = ritornel_store::SERVER_SCHEMA_VERSION;

pub use artist_pictures::{
    ImageFolder, ImagesImported, KnownPictureFolder, LastPictureImport, REFRESH_PICTURES,
    check_picture_folder,
};
pub use inspect::{
    InspectTableError, LibraryConflicts, LibraryQueueDepths, ServerOutboxPage, ServerQueueDepths,
};
pub use list::{ListError, MAX_PAGE_ROWS};
pub use lookup_store::{Asked, KeptReply, reads_as_disc_reply};
pub use resolver_task::{CATALOG_PROJECT_METHOD, ProjectedWrite, ProjectionWait, Resolved};
/// What a server, a session and every stored entity is named by. The type
/// is the contract's.
pub use ritornel_contract::Id;
pub use ritornel_domain::history::GROUPER_VERSION;
/// The wall clock in a zone at an instant: what a local date is read with.
pub use ritornel_domain::history::{LocalTime, known_zone, local_time, start_of_day_ms};
pub use ritornel_domain::library::Kind as EntityKind;
pub use ritornel_domain::needs;
pub use ritornel_domain::{
    CATALOG_VERSION, EXTRACTOR_VERSION, NORMALIZER_VERSION, RESOLVER_VERSION,
};
pub use ritornel_history::{
    APPLY_METHOD, ContextId, CorrectionTargets, DELIVERY_METHOD, Dismissal, Doubtful, Due,
    EXPORT_FORMAT, EXPORT_VERSION, Exported, Failing, Held, History, ImportReport, IngestOutcome,
    Ingested, LISTEN_RECORD_VERSION, LONGEST_RETRY_MS, LOVES_METHOD, ListenRecord, ListenRow,
    ListenerZones, LostScrobbles, LoveRow, MATCH_METHOD, Observations, PlayCursor, PlayRow,
    Playing, RECHECK_AFTER_MS, Rebuilt, SEND_WITHIN_MS, SERVICES, Said, SearchWarmCancel,
    SendStamps, Settled, StoredRun, StoredStream, Today, TrackDetail, UNDO_METHOD, ZonePeriodRow,
    dismiss_record, failing_deliveries, failing_jobs, recent_answer, record_dismissal,
    session_refused, validate_history_albums, validate_history_artists, validate_history_neighbors,
    validate_history_plays, validate_history_search, validate_history_session,
    validate_history_sessions, validate_history_songs, validate_history_span,
};
#[cfg(feature = "portable-sync")]
pub use ritornel_history::{
    CounterEntry, DeviceCounterIngested, DeviceCounterRead, DeviceLogIngested, DeviceLogInventory,
    DeviceLogRead, LatestCounter, MAX_PLAUSIBLE_DELTA, SendingTo,
};
pub use ritornel_store::ops::unsigned;
pub use ritornel_store::provider_state;
pub use ritornel_store::{
    BackupFailed, BackupTaken, Changed, Client, Clock, Command, CommitHook, Committed, Entropy,
    Error, Fingerprint, HubLink, InvalidationSet, Job, JobCancel, JobState, JobStop, LibraryMeta,
    LinkSession, NewJob, OsEntropy, PlaceCheck, Progress, Role, SQLITE_VERSION, ScopedWriteRequest,
    ScrobblingPlace, SearchCacheSlot, SearchIndexStamp, SearchSnapshotMeta, SelectSpec,
    ServerIdentity, ServiceKey, ServiceSession, SessionToken, SettingChange, Signer, SubjectKind,
    SystemClock, WriteRequest, WriteScope, Written, new_id, step_command, verify_signature,
};
pub use scan::{ScanRun, ScanSettings, run_scan, scan_summary};
pub use scan_store::Source;
pub use store_bridge::{LibraryStore, ServerStore};

/// The version of the play rule in force, which a dry run's report records.
pub const PLAY_RULE_VERSION: i64 = ritornel_domain::history::PlayRule::CURRENT.version;
pub use walk::{FolderId, folder_id, is_hidden_name};

/// The copy of an appearance on `server` to send in `profile`, by
/// [`ritornel_transcode::choose_source`], with what the scan recorded of it.
/// A copy whose file is not there now is passed over, and no file is opened.
#[cfg(feature = "transcode")]
pub fn transcode_master(
    library: &LibraryStore,
    appearance: Id,
    server: Id,
    roots: &std::collections::HashMap<String, std::path::PathBuf>,
    profile: transcode::Profile,
    accepts: impl Fn(transcode::Codec) -> bool,
) -> Result<transcode::MasterChoice, Error> {
    use transcode::{AudioAsset, Master, MasterChoice, SourceChoice, SourceCopy, choose_source};
    let copies = ritornel_playback::ranked_copies(library, appearance, server)?;
    let mut found = Vec::new();
    for (candidate, copy) in copies {
        let Some(path) = copy.path(roots).filter(|path| path.is_file()) else {
            continue;
        };
        let revision = copy.revision_number();
        let (audio, codec, container, gain) = library.read(|db| {
            let (audio, codec, row, container): (AudioAsset, String, i64, Option<String>) = db
                .query_row(
                    "SELECT aa.hash_scheme, aa.audio_hash, aa.codec, si.id, sr.container
                     FROM source_item si
                     JOIN source_item_revision sr
                       ON sr.source_item_id = si.id AND sr.revision_number = ?2
                     JOIN audio_asset aa ON aa.id = sr.audio_asset_id
                     WHERE si.public_uuid = ?1",
                    (copy.source_item().as_bytes(), revision),
                    |row| {
                        let audio = AudioAsset {
                            scheme: row.get(0)?,
                            hash: row.get::<_, [u8; 32]>(1)?.into(),
                        };
                        Ok((audio, row.get(2)?, row.get(3)?, row.get(4)?))
                    },
                )?;
            let gain = replay_gain::of_revision(db, row, revision)?;
            Ok((audio, codec, container, gain))
        })?;
        found.push((
            candidate,
            codec,
            container,
            Master {
                path,
                asset: audio,
                facts: copy.facts(),
                gain,
            },
        ));
    }
    let copies: Vec<_> = found
        .iter()
        .map(|(candidate, codec, container, _)| SourceCopy {
            candidate,
            codec,
            container: container.as_deref(),
        })
        .collect();
    let master = |chosen: &ritornel_domain::selection::Candidate| {
        found
            .iter()
            .find(|(candidate, ..)| candidate == chosen)
            .map(|(.., master)| master.clone())
            .ok_or(Error::Corrupt("a master was chosen from no copy"))
    };
    match choose_source(&copies, profile, accepts).map_err(Error::Io)? {
        SourceChoice::PassThrough(c, codec) => Ok(MasterChoice::PassThrough(master(c)?, codec)),
        SourceChoice::Encode(chosen) => Ok(MasterChoice::Encode(master(chosen)?)),
        SourceChoice::Blocked(reason) => Ok(MasterChoice::Blocked(reason)),
    }
}
