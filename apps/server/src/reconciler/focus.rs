//! What sessions have on screen, which is asked about before anything that nobody waits
//! for. See "Focus" in docs/internals/plugins.md.
//!
//! It is kept by the session of the hub's that said it. A satellite has a session here for
//! each client of its own, so one client that goes takes its own focus along and no other,
//! and a satellite that goes takes those of all its clients.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use ritornel_contract::{AlbumRef, LibrarySubject};
use ritornel_engine::artwork::{ArtworkOf, KnownBy};
use ritornel_engine::{Error, Id, LibraryStore};

use crate::dispatch::lock;

#[derive(Debug, Default)]
pub(crate) struct Focuses {
    by_session: Mutex<BTreeMap<u64, LibrarySubject>>,
    view: Mutex<Arc<View>>,
}

/// What all focuses stand for in the library as it was read last.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct View {
    /// The releases to identify, to credit and to find covers for.
    pub(crate) releases: BTreeSet<Id>,
    /// The artists to find pictures of.
    pub(crate) artists: BTreeSet<Id>,
    /// The albums whose people are shown.
    pub(crate) albums: Vec<AlbumRef>,
}

impl Focuses {
    /// Has a session's focus on this in place of what it was on. Says whether that is
    /// anything else.
    pub(crate) fn set(&self, session: u64, subject: Option<LibrarySubject>) -> bool {
        let mut by_session = lock(&self.by_session);
        let before = match subject {
            Some(subject) => by_session.insert(session, subject),
            None => by_session.remove(&session),
        };
        before != subject
    }

    #[cfg(test)]
    pub(crate) fn of(&self, session: u64) -> Option<LibrarySubject> {
        lock(&self.by_session).get(&session).copied()
    }

    /// What they stood for when it was worked out last.
    pub(crate) fn view(&self) -> Arc<View> {
        Arc::clone(&lock(&self.view))
    }

    /// Works out what they stand for now, as an album may be another since.
    pub(crate) fn resolve(&self, library: &LibraryStore) -> Result<(), Error> {
        let subjects: BTreeSet<_> = lock(&self.by_session).values().copied().collect();
        let mut view = View::default();
        for subject in subjects {
            view.add(library, subject)?;
        }
        *lock(&self.view) = Arc::new(view);
        Ok(())
    }
}

impl View {
    fn add(&mut self, library: &LibraryStore, subject: LibrarySubject) -> Result<(), Error> {
        match subject {
            LibrarySubject::Album { id } => self.albums.push(AlbumRef::ReleaseGroup { id }),
            LibrarySubject::Release { id } => self.albums.push(AlbumRef::Release { id }),
            LibrarySubject::Artist { id } => {
                let Some(record) = library.artwork_record(ArtworkOf::Portrait(id.into()))? else {
                    return Ok(());
                };
                self.artists.extend(record.of.of.library_id());
                // One whose tags have no ID gets it from the credits of an album.
                if !matches!(record.of.known_by, KnownBy::Artist(None)) {
                    return Ok(());
                }
            }
        }
        self.releases.extend(library.releases_of(subject)?);
        Ok(())
    }

    /// Whether the pictures of this are in view. Nobody who is only credited is ever looked
    /// for but for an album that is.
    pub(crate) fn has(&self, of: ArtworkOf) -> bool {
        match of {
            ArtworkOf::Cover(id) => self.releases.contains(&id),
            ArtworkOf::Portrait(id) | ArtworkOf::Header(id) => self.artists.contains(&id),
            ArtworkOf::Person(_) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_that_goes_takes_only_its_own() {
        let focuses = Focuses::default();
        let on = |byte| {
            let id = Id::from_bytes([byte; 16]).into();
            LibrarySubject::Release { id }
        };
        assert!(focuses.set(1, Some(on(1))));
        assert!(!focuses.set(1, Some(on(1))));
        assert!(focuses.set(2, Some(on(1))));
        assert!(focuses.set(1, None));
        assert!(!focuses.set(1, None));
        assert_eq!(*lock(&focuses.by_session), [(2, on(1))].into());
    }
}
