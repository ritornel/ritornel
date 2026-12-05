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

pub mod delivery_store;
#[cfg(feature = "portable-sync")]
pub mod device_counter;
#[cfg(feature = "portable-sync")]
pub mod device_log;
pub mod export;
pub mod history_facts;
pub mod history_heard;
pub mod history_pages;
pub mod history_store;
pub mod history_stream;
pub mod history_streams;
pub mod import_store;
pub mod ratings;
pub mod record_health;
pub mod stream_import;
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

/// Borrowed handle attaching server-side record-health operations to a
/// [`ritornel_store::ServerStore`].
#[derive(Debug, Clone, Copy)]
pub struct ServerHistory<'a>(&'a ritornel_store::ServerStore);

impl<'a> ServerHistory<'a> {
    /// Wraps `store` to access server-side record-health reads and writes.
    pub fn new(store: &'a ritornel_store::ServerStore) -> Self {
        Self(store)
    }
}

impl Deref for ServerHistory<'_> {
    type Target = ritornel_store::ServerStore;

    fn deref(&self) -> &Self::Target {
        self.0
    }
}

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
pub use export::{EXPORT_FORMAT, EXPORT_VERSION, Exported};
pub use history_pages::Today;
pub use history_store::{
    CorrectionTargets, INGEST_METHOD, IngestOutcome, Ingested, LISTEN_RECORD_VERSION, ListenRecord,
    ListenRow, ListenerZones, Observations, PlayCursor, PlayRow, Rebuilt, SendStamps,
    ZonePeriodRow,
};
pub use import_store::{
    Doubtful, ImportReport, LOVES_METHOD, LoveRow, MATCH_METHOD, SERVICES, ServiceAccount,
    TrackDetail,
};
pub use ratings::Said;
pub use record_health::{Dismissal, Failing, LostScrobbles};
pub use stream_import::{APPLY_METHOD, StoredRun, UNDO_METHOD};

pub(crate) use ritornel_store::{
    Client, Error, Id, InvalidationSet, JobCancel, WriteRequest, Written, library_store,
};
#[cfg(test)]
pub(crate) use ritornel_store::{LibraryStore, ServerStore};
