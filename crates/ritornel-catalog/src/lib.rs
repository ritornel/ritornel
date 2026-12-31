//! Scanning, artwork, catalog queries, curation and resident catalog projection.

// Rust visibility cannot be selected with cfg_attr. Keep one definition for
// helpers used by both the catalog and the engine's cross-crate tests.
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

pub mod artist_ids;
pub mod artist_pictures;
pub mod artwork_decisions;
pub mod artwork_store;
mod connections;
pub mod coverage;
pub mod covers;
pub mod credit_store;
pub mod curation_store;
pub mod identification;
pub mod identification_store;
pub mod list;
mod local_art;
pub mod lookup_store;
pub mod match_comparison;
pub mod match_decisions;
pub mod match_row;
mod match_state;
pub mod media;
mod one_release;
pub mod platform;
pub mod reconciliation;
pub mod replay_gain;
pub mod resolver_task;
pub mod scan;
pub mod scan_store;
mod stats;
mod stored_match;
pub mod walk;

use std::ops::Deref;
use std::sync::Arc;

pub use resolver_task::Resolved;
use ritornel_store::{
    Command, Error, Fingerprint, Id, InvalidationSet, JobCancel, ServerStore, WriteRequest,
    Written, jobs, library_store,
};

/// Catalog operations over one open library and its resident resolver.
#[derive(Debug)]
pub struct Catalog {
    // Drop signals resolver shutdown before releasing this store reference.
    // The resolver owns another reference; close() orders the explicit shutdown.
    resolver: resolver_task::ResolverHandle,
    inner: Arc<ritornel_store::LibraryStore>,
    match_imports: fn(&ritornel_store::LibraryStore, Option<JobCancel>) -> Result<usize, Error>,
    find_names_again: fn(&rusqlite::Connection, i64) -> Result<bool, Error>,
    artwork: ArtworkRules,
    connections: connections::Connections,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ArtworkRules {
    suggested: SuggestedCovers,
    artists: artist_ids::ArtistReader,
}

/// Whether an album that has only a suggested match has its covers looked for by that.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SuggestedCovers(pub(crate) bool);

impl Catalog {
    /// Starts the resolver. The scan invokes the supplied history operations
    /// after projection and in the transaction that retires a file, respectively.
    pub fn new(
        store: ritornel_store::LibraryStore,
        match_imports: fn(&ritornel_store::LibraryStore, Option<JobCancel>) -> Result<usize, Error>,
        find_names_again: fn(&rusqlite::Connection, i64) -> Result<bool, Error>,
        artists: artist_ids::ArtistReader,
    ) -> Self {
        store.on_catalog_projected(Arc::new(move |write| {
            artwork_decisions::project_shown(write, artists)
        }));
        let inner = Arc::new(store);
        let resolver = resolver_task::ResolverHandle::start(Arc::clone(&inner), artists);
        Self {
            resolver,
            inner,
            match_imports,
            find_names_again,
            artwork: ArtworkRules {
                suggested: SuggestedCovers::default(),
                artists,
            },
            connections: connections::Connections::default(),
        }
    }

    /// Has covers looked for by suggested matches too, or not, which is so without this.
    /// All that says which match a cover goes by asks here.
    #[must_use]
    pub fn with_suggested_covers(mut self, is_on: bool) -> Self {
        self.artwork.suggested = SuggestedCovers(is_on);
        self
    }

    /// Stops the resolver before draining the writer and closing the library.
    pub fn close(self) -> Result<(), Error> {
        drop(self.resolver);
        match Arc::into_inner(self.inner) {
            Some(inner) => inner.close(),
            None => Err(Error::Io(std::io::Error::other(
                "library store still has active references",
            ))),
        }
    }
}

impl Deref for Catalog {
    type Target = ritornel_store::LibraryStore;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[cfg(test)]
fn fixtures() -> std::path::PathBuf {
    std::path::PathBuf::from("../../fixtures/audio")
}
