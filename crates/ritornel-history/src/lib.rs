//! Listening history, external imports, scrobble delivery, portable play logs
//! and counters, ratings, export, and record health over [`ritornel_store`].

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

use std::ops::Deref;

mod delivery_store;
#[cfg(feature = "portable-sync")]
mod device_counter;
#[cfg(feature = "portable-sync")]
mod device_log;
mod export;
mod history_facts;
mod history_heard;
mod history_pages;
mod history_projector;
#[cfg(test)]
mod history_schema_tests;
mod history_store;
mod history_stream;
mod history_streams;
mod import_store;
mod ratings;
mod record_health;
mod stream_import;
#[cfg(test)]
mod testing;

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

pub use delivery_store::{
    DELIVERY_METHOD, Due, ELIGIBILITY_VERSION, Held, Playing, RECHECK_AFTER_MS, SEND_WITHIN_MS,
    Settled, hold_sending,
};
#[cfg(feature = "portable-sync")]
pub use device_counter::{
    COUNTER_INGEST_METHOD, CounterEntry, DeviceCounterIngested, DeviceCounterRead, LatestCounter,
    MAX_PLAUSIBLE_DELTA, seed_written_snapshot,
};
#[cfg(feature = "portable-sync")]
pub use device_log::{DeviceLogIngested, DeviceLogInventory, DeviceLogRead, SendingTo};
pub use export::{EXPORT_FORMAT, EXPORT_VERSION, Exported};
pub use history_heard::find_names_again;
pub use history_pages::Today;
#[cfg(feature = "portable-sync")]
pub use history_store::rederive_endpoint_plays;
pub use history_store::{
    CorrectionTargets, INGEST_METHOD, IngestOutcome, Ingested, LISTEN_RECORD_VERSION, ListenRecord,
    ListenRow, ListenerZones, Observations, PlayCursor, PlayRow, Rebuilt, SendStamps,
    ZonePeriodRow, catalog_changed, zone_periods,
};
pub use import_store::{
    Doubtful, ImportReport, LOVES_METHOD, LoveRow, MATCH_METHOD, SERVICES, ServiceAccount,
    TrackDetail,
};
pub use ratings::Said;
pub use record_health::{
    Dismissal, Failing, LostScrobbles, dismiss_record, failing_deliveries, failing_jobs,
    record_dismissal, session_refused,
};
pub use stream_import::{APPLY_METHOD, StoredRun, UNDO_METHOD};

/// Internal test hooks used by cross-crate tests.
#[cfg(feature = "test-helpers")]
pub mod test_helpers {
    pub const ALREADY_SCROBBLED: &str = crate::delivery_store::ALREADY_SCROBBLED;
    pub const DUPLICATE_NOTE: &str = crate::import_store::DUPLICATE_NOTE;
    pub const HELD_SETTING: &str = crate::delivery_store::HELD_SETTING;
    pub const LOVED_NOW: &str = crate::import_store::LOVED_NOW;
    pub const SEND_AGAIN: &str = crate::delivery_store::SEND_AGAIN;
    pub use crate::import_store::{match_account_in_write, match_subjects_in_write};

    pub fn catalog_recordings(
        connection: &rusqlite::Connection,
    ) -> Result<Vec<ritornel_domain::scrobble::Recording>, crate::Error> {
        crate::import_store::catalog_recordings(connection)
    }

    pub fn exclude(
        write: &ritornel_store::Write<'_>,
        targets: &[i64],
        note: &str,
        reason: Option<&str>,
        rule: ritornel_domain::history::PlayRule,
    ) -> Result<(), crate::Error> {
        crate::history_store::exclude(write, targets, note, reason, rule)
    }

    pub fn provider_key(artist: &str, album: Option<&str>, title: &str) -> String {
        crate::import_store::provider_key(artist, album, title)
    }

    pub fn rebind(write: &ritornel_store::Write<'_>) -> Result<(), crate::Error> {
        crate::history_store::rebind(write)
    }

    pub fn rederive_delivery(
        write: &ritornel_store::Write<'_>,
        delivery: i64,
    ) -> Result<(), crate::Error> {
        crate::history_store::rederive_delivery(write, delivery)
    }
}

pub(crate) use ritornel_store::{
    Client, Error, Id, InvalidationSet, JobCancel, WriteRequest, Written, library_store,
};
#[cfg(test)]
pub(crate) use ritornel_store::{LibraryStore, ServerStore};
