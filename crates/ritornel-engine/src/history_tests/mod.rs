//! Cross-subsystem tests for `ritornel-history` that exercise `playback`,
//! `scan_tests::Rig`, `invent`, `sync`, and `transcode` alongside history.

use std::collections::HashMap;

use crate::{Error, LibraryStore, Said};

#[cfg(feature = "portable-sync")]
mod device_counter_tests;
#[cfg(feature = "portable-sync")]
mod device_log_tests;
mod fetched_covers_tests;
mod history_facts_tests;
mod history_foundation_tests;
mod history_pages_tests;
mod history_reads_tests;
mod history_store_tests;
mod history_stream_tests;
pub(crate) mod import_store_tests;
mod ratings_tests;
mod search_invalidation_tests;
#[cfg(feature = "portable-sync")]
mod zone_tests;

impl LibraryStore {
    /// The history endpoint a service account's plays are observations of.
    pub(crate) fn account_endpoint(&self, account: crate::Id) -> Result<crate::Id, Error> {
        self.read(move |connection| {
            Ok(connection.query_row(
                "SELECT e.public_uuid AS endpoint FROM service_account sa
                 JOIN history_endpoint e ON e.id = sa.endpoint_id
                 WHERE sa.public_uuid = ?1",
                [account.as_bytes()],
                |row| Ok(crate::Id::from_bytes(row.get("endpoint")?)),
            )?)
        })
    }

    pub(crate) fn said_of(&self, recordings: Vec<i64>) -> Result<HashMap<i64, Said>, Error> {
        self.read(move |connection| ritornel_store::ratings::said(connection, &recordings))
    }
}

#[cfg(feature = "portable-sync")]
fn assert_non_catalog_commit(
    library: &LibraryStore,
    touched: crate::InvalidationSet,
    work: impl FnOnce(),
) {
    let since = library.meta().unwrap().revision;
    let (send, commits) = std::sync::mpsc::channel();
    library.on_commit(std::sync::Arc::new(move |commit| {
        let _ = send.send(commit);
    }));
    work();
    let commit = commits.try_recv().expect("write must commit");
    assert_eq!(
        (library.write_revs_since(since), commit.touched),
        ((false, false, false), touched),
        "unexpected effects of {}",
        commit.method,
    );
    assert!(commits.try_recv().is_err());
}
