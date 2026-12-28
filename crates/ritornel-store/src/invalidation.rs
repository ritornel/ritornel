//! Store-owned invalidation tracking for committed library writes.
//!
//! Every write declares its initial domains. [`Write::touch`](crate::Write::touch)
//! adds domains discovered in the transaction. [`Written`](crate::Written)
//! and [`Committed`](crate::Committed) carry the result.

use std::ops::{BitOr, BitOrAssign};

use ritornel_contract::LibraryChange;

/// Visible library domains touched by a committed library write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct InvalidationSet(u8);

impl InvalidationSet {
    /// No visible domain was touched.
    pub const NONE: Self = Self(0);
    /// Catalog membership changed (artists, releases, release groups, or tracks added/removed).
    pub const MEMBERSHIP: Self = Self(1 << 0);
    /// Catalog display metadata or covers changed.
    pub const METADATA: Self = Self(1 << 1);
    /// Artist portraits changed (refreshes artist views without reordering lists).
    pub const PORTRAITS: Self = Self(1 << 2);
    /// Play counts or derived listening history changed.
    pub const STATS: Self = Self(1 << 3);
    /// Listener ratings or loves changed.
    pub const RATINGS: Self = Self(1 << 4);
    /// What is found or decided about which album a release is changed. Nothing
    /// else shows it, so [`ALL_VISIBLE`](Self::ALL_VISIBLE) leaves it out.
    pub const IDENTIFICATION: Self = Self(1 << 5);
    /// Which downloaded album cover, artist portrait, or artist header shows changed.
    /// It is no part of the catalog and of nothing that a device is sent, so
    /// [`ALL_VISIBLE`](Self::ALL_VISIBLE) leaves it out. What services offer marks
    /// nothing: the server tells of that itself, while a listener looks at it.
    pub const ARTWORK: Self = Self(1 << 6);
    /// Which downloaded portrait shows for somebody credited on an album changed.
    /// Only `albums.credits` shows it and no device is synced by it, so
    /// [`ALL_VISIBLE`](Self::ALL_VISIBLE) leaves it out. Fetched album credits
    /// themselves are announced separately by the server.
    pub const CREDITS: Self = Self(1 << 7);

    /// Every user-visible library change (`MEMBERSHIP | METADATA | STATS | RATINGS`).
    pub const ALL_VISIBLE: Self =
        Self(Self::MEMBERSHIP.0 | Self::METADATA.0 | Self::STATS.0 | Self::RATINGS.0);

    /// Whether no domains are marked.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Whether every bit in `other` is set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// The wire-level [`LibraryChange`] kinds implied by this set, in canonical
    /// order without duplicates.
    pub fn library_changes(self) -> Vec<LibraryChange> {
        let mut out = Vec::with_capacity(LibraryChange::ALL.len());
        if self.contains(Self::MEMBERSHIP) {
            out.push(LibraryChange::Membership);
        }
        if self.contains(Self::METADATA) || self.contains(Self::PORTRAITS) {
            out.push(LibraryChange::Metadata);
        }
        if self.contains(Self::STATS) {
            out.push(LibraryChange::Stats);
        }
        if self.contains(Self::RATINGS) {
            out.push(LibraryChange::Ratings);
        }
        if self.contains(Self::IDENTIFICATION) {
            out.push(LibraryChange::Identification);
        }
        if self.contains(Self::CREDITS) {
            out.push(LibraryChange::Credits);
        }
        if self.contains(Self::ARTWORK) {
            out.push(LibraryChange::Artwork);
        }
        out
    }
}

impl BitOr for InvalidationSet {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for InvalidationSet {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_set_reports_no_changes() {
        assert!(InvalidationSet::NONE.is_empty());
        assert!(InvalidationSet::NONE.library_changes().is_empty());
    }

    #[test]
    fn union_preserves_canonical_library_change_order() {
        let mut set = InvalidationSet::RATINGS | InvalidationSet::MEMBERSHIP;
        set |= InvalidationSet::STATS | InvalidationSet::PORTRAITS;
        set |= InvalidationSet::ARTWORK | InvalidationSet::IDENTIFICATION;
        set |= InvalidationSet::CREDITS;
        // Changed offers are told by whoever fetched them.
        let all = LibraryChange::ALL.iter();
        let all = all
            .filter(|of| **of != LibraryChange::ArtworkOffers)
            .cloned();
        assert_eq!(set.library_changes(), all.collect::<Vec<_>>());
        assert!(set.contains(InvalidationSet::MEMBERSHIP | InvalidationSet::RATINGS));
    }

    #[test]
    fn credits_is_a_change_of_its_own() {
        let told = InvalidationSet::CREDITS.library_changes();
        assert_eq!(told, [LibraryChange::Credits]);
        assert!(!InvalidationSet::ALL_VISIBLE.contains(InvalidationSet::CREDITS));
    }

    #[test]
    fn artwork_is_a_change_of_its_own() {
        let told = InvalidationSet::ARTWORK.library_changes();
        assert_eq!(told, [LibraryChange::Artwork]);
        assert!(!InvalidationSet::ALL_VISIBLE.contains(InvalidationSet::ARTWORK));
    }

    #[test]
    fn portraits_flag_emits_metadata_change() {
        let set = InvalidationSet::PORTRAITS;
        assert!(!set.is_empty());
        assert_eq!(set.library_changes(), vec![LibraryChange::Metadata]);
        assert!(!set.contains(InvalidationSet::METADATA));
    }
}
