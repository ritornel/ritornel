//! What sessions have on screen, which is asked about before anything that nobody waits
//! for. See "Focus" in docs/internals/plugins.md.
//!
//! It is kept by the session of the hub's that said it. A satellite has a session here for
//! each client of its own, so one client that goes takes its own focus along and no other,
//! and a satellite that goes takes those of all its clients.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use ritornel_contract::{AlbumRef, LibrarySubject};
use ritornel_engine::artwork::{ArtworkOf, KnownBy};
use ritornel_engine::{Error, Id, LibraryStore};

use crate::dispatch::lock;

#[derive(Debug, Default)]
pub(crate) struct Focuses {
    by_session: Mutex<BTreeMap<u64, LibrarySubject>>,
    /// What each subject stood for in the library as it was read last.
    resolved: Mutex<BTreeMap<LibrarySubject, View>>,
}

/// What focuses stand for in the library.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct View {
    /// The releases to identify, to credit and to find covers for.
    pub(crate) releases: BTreeSet<Id>,
    /// The artists to find pictures of.
    pub(crate) artists: BTreeSet<Id>,
    /// The albums whose people are shown, and what each is the focus on.
    pub(crate) albums: Vec<(LibrarySubject, AlbumRef)>,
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

    fn subjects(&self) -> BTreeSet<LibrarySubject> {
        lock(&self.by_session).values().copied().collect()
    }

    /// Whether any of these is still in focus.
    pub(crate) fn has_any(&self, subjects: &[LibrarySubject]) -> bool {
        let by_session = lock(&self.by_session);
        by_session.values().any(|of| subjects.contains(of))
    }

    /// What the focuses of now stand for, as far as that was worked out. What is no longer
    /// in focus is not among it, whenever that was.
    pub(crate) fn view(&self) -> View {
        let subjects = self.subjects();
        let resolved = lock(&self.resolved);
        let mut view = View::default();
        for of in subjects.iter().filter_map(|subject| resolved.get(subject)) {
            view.releases.extend(&of.releases);
            view.artists.extend(&of.artists);
            view.albums.extend(&of.albums);
        }
        view
    }

    /// Works out what they stand for now, as an album may be another since.
    pub(crate) fn resolve(&self, library: &LibraryStore) -> Result<(), Error> {
        let resolved = self.subjects().into_iter();
        let resolved = resolved.map(|subject| Ok((subject, View::of(library, subject)?)));
        *lock(&self.resolved) = resolved.collect::<Result<_, Error>>()?;
        Ok(())
    }
}

impl View {
    fn of(library: &LibraryStore, subject: LibrarySubject) -> Result<Self, Error> {
        let mut view = Self::default();
        match subject {
            LibrarySubject::Album { id } => {
                view.albums.push((subject, AlbumRef::ReleaseGroup { id }));
            }
            LibrarySubject::Release { id } => {
                view.albums.push((subject, AlbumRef::Release { id }));
            }
            LibrarySubject::Artist { id } => {
                let Some(record) = library.artwork_record(ArtworkOf::Portrait(id.into()))? else {
                    return Ok(view);
                };
                view.artists.extend(record.of.of.library_id());
                // One whose tags have no ID gets it from the credits of an album.
                if !matches!(record.of.known_by, KnownBy::Artist(None)) {
                    return Ok(view);
                }
            }
        }
        view.releases.extend(library.releases_of(subject)?);
        Ok(view)
    }

    /// Whether the pictures of this are in view. Those of somebody who is only credited go
    /// by the album that they are looked for because of.
    pub(crate) fn has(&self, of: ArtworkOf) -> bool {
        match of {
            ArtworkOf::Cover(id) => self.releases.contains(&id),
            ArtworkOf::Portrait(id) | ArtworkOf::Header(id) => self.artists.contains(&id),
            ArtworkOf::Person(_) => false,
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

    /// It is not waited for that the library is read again.
    #[test]
    fn view_loses_a_focus_as_it_ends() {
        let focuses = Focuses::default();
        let on = |byte| LibrarySubject::Release {
            id: Id::from_bytes([byte; 16]).into(),
        };
        for byte in [1, 2] {
            focuses.set(byte.into(), Some(on(byte)));
            let view = View {
                releases: [Id::from_bytes([byte; 16])].into(),
                ..View::default()
            };
            lock(&focuses.resolved).insert(on(byte), view);
        }
        assert_eq!(focuses.view().releases.len(), 2);
        focuses.set(1, None);
        assert_eq!(focuses.view().releases, [Id::from_bytes([2; 16])].into());
        assert!(focuses.has_any(&[on(1), on(2)]) && !focuses.has_any(&[on(1)]));
    }
}
