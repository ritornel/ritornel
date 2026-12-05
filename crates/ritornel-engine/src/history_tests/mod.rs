//! Cross-subsystem tests for `ritornel-history` that exercise `playback`,
//! `scan_tests::Rig`, `invent`, `sync`, and `transcode` alongside history.

use std::collections::HashMap;

use crate::{Error, LibraryStore, Said};

#[cfg(feature = "portable-sync")]
mod device_counter_tests;
#[cfg(feature = "portable-sync")]
mod device_log_tests;
mod history_facts_tests;
mod history_pages_tests;
mod history_store_tests;
mod history_stream_tests;
pub(crate) mod import_store_tests;
mod ratings_tests;

impl LibraryStore {
    pub(crate) fn said_of(&self, recordings: Vec<i64>) -> Result<HashMap<i64, Said>, Error> {
        self.read(move |connection| ritornel_history::ratings::said(connection, &recordings))
    }
}
