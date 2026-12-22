//! Listening history, external imports, scrobble delivery, portable play logs
//! and counters, ratings, export, and record health over [`ritornel_store`].

use std::ops::Deref;

// Rust visibility cannot be selected with cfg_attr. Keep one definition for
// helpers used by both history and cross-crate tests.
macro_rules! test_helper {
    ($(#[$attr:meta])* $kind:ident $($rest:tt)*) => {
        #[cfg(feature = "test-helpers")]
        $(#[$attr])*
        pub $kind $($rest)*

        #[cfg(not(feature = "test-helpers"))]
        $(#[$attr])*
        pub(crate) $kind $($rest)*
    };
}

mod answer;
mod delivery_store;
#[cfg(feature = "portable-sync")]
mod device_counter;
#[cfg(feature = "portable-sync")]
mod device_log;
mod export;
mod history_facts;
mod history_heard;
mod history_neighbors;
mod history_pages;
mod history_plays;
mod history_projector;
#[cfg(test)]
mod history_schema_tests;
mod history_search;
mod history_span;
mod history_store;
mod history_stream;
mod history_streams;
mod import_store;
mod ratings;
mod record_health;
mod stream_import;
#[cfg(test)]
mod testing;
mod totals;

/// Borrowed handle attaching listening-history operations to a
/// [`ritornel_store::LibraryStore`].
#[derive(Debug, Clone, Copy)]
pub struct History<'a>(&'a ritornel_store::LibraryStore);

impl<'a> History<'a> {
    /// Wraps `store` to access listening-history reads and writes.
    pub fn new(store: &'a ritornel_store::LibraryStore) -> Self {
        Self(store)
    }
}

impl Deref for History<'_> {
    type Target = ritornel_store::LibraryStore;

    fn deref(&self) -> &Self::Target {
        self.0
    }
}

pub use answer::recent_answer;
pub use delivery_store::{
    DELIVERY_METHOD, Due, ELIGIBILITY_VERSION, Held, LONGEST_RETRY_MS, Playing, RECHECK_AFTER_MS,
    SEND_WITHIN_MS, Settled, hold_sending,
};
#[cfg(feature = "portable-sync")]
pub use device_counter::{
    CounterEntry, DeviceCounterIngested, DeviceCounterRead, LatestCounter, MAX_PLAUSIBLE_DELTA,
    seed_written_snapshot,
};
#[cfg(feature = "portable-sync")]
pub use device_log::{DeviceLogIngested, DeviceLogInventory, DeviceLogRead, SendingTo};
pub use export::{EXPORT_FORMAT, EXPORT_VERSION, Exported};
pub use history_heard::{
    find_names_again, validate_history_albums, validate_history_artists, validate_history_songs,
};
pub use history_neighbors::validate_history_neighbors;
pub use history_pages::Today;
pub use history_plays::{
    HistoryPlayEntry, HistoryPlaysPage, HistorySessionEntry, HistorySessionPlayEntry,
    HistorySessionResult, HistorySessionsResult, validate_history_plays, validate_history_session,
    validate_history_sessions,
};
pub use history_search::{SearchWarmCancel, validate_history_search};
pub use history_span::validate_history_span;
#[cfg(feature = "portable-sync")]
pub use history_store::rederive_endpoint_plays;
pub use history_store::{
    ContextId, CorrectionTargets, IngestOutcome, Ingested, LISTEN_RECORD_VERSION, ListenRecord,
    ListenRow, ListenerZones, Observations, PlayCursor, PlayRow, Rebuilt, SendStamps,
    ZonePeriodRow, catalog_changed, zone_periods,
};
pub use import_store::{
    Doubtful, ImportReport, LOVES_METHOD, LoveRow, MATCH_METHOD, SERVICES, TrackDetail,
};
pub use ratings::Said;
pub use record_health::{
    Dismissal, Failing, LostScrobbles, dismiss_record, failing_deliveries, failing_jobs,
    record_dismissal, session_refused,
};
pub use stream_import::{APPLY_METHOD, StoredRun, StoredStream, UNDO_METHOD};

/// Internal test hooks used by cross-crate tests.
#[cfg(feature = "test-helpers")]
pub mod test_helpers {
    pub use crate::delivery_store::{ALREADY_SCROBBLED, SEND_AGAIN};
    pub use crate::history_store::{
        derived_history, exclude, ingest_listen_by, ingest_listen_unread, rebind,
        rebuild_history_between, rebuild_history_by, rederive_delivery,
    };
    pub use crate::import_store::{
        DUPLICATE_NOTE, LOVED_NOW, catalog_recordings, match_account_in_write,
        match_subjects_in_write, provider_key,
    };
}

pub(crate) use ritornel_store::{
    Client, Error, Id, InvalidationSet, JobCancel, WriteRequest, Written, library_store,
};
#[cfg(test)]
pub(crate) use ritornel_store::{LibraryStore, ServerStore};
