//! Store-owned invalidation tracking for committed library writes.
//!
//! Each write records which domains it touched on [`Write::touch`](crate::Write::touch).
//! After commit, callers and the event bus react to the committed
//! [`InvalidationSet`] instead of matching RPC method names.

use std::ops::{BitOr, BitOrAssign};

use ritornel_contract::LibraryChange;

/// Domains touched by a committed library write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct InvalidationSet(u16);

impl InvalidationSet {
    /// No domain was touched.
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
    /// Source-item-to-recording placements changed (history bindings may need refresh).
    pub const PLACEMENTS: Self = Self(1 << 5);
    /// Durable curation decisions or source evidence changed (catalog projections may need refresh).
    pub const CURATION: Self = Self(1 << 6);
    /// Portable sync device configuration or state changed.
    pub const DEVICES: Self = Self(1 << 7);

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

    /// Whether `self` and `other` share at least one bit.
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns the union of `self` and `other`.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Adds all domains in `other` to `self`.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Whether this set touches artist portraits and no other user-visible library domain.
    pub const fn is_portraits_only(self) -> bool {
        self.contains(Self::PORTRAITS) && !self.intersects(Self::ALL_VISIBLE)
    }

    /// The wire-level [`LibraryChange`] kinds implied by this set, in canonical
    /// order without duplicates.
    pub fn library_changes(self) -> Vec<LibraryChange> {
        let mut out = Vec::with_capacity(LibraryChange::ALL.len());
        if self.contains(Self::MEMBERSHIP) {
            out.push(LibraryChange::Membership);
        }
        if self.intersects(Self::METADATA.union(Self::PORTRAITS)) {
            out.push(LibraryChange::Metadata);
        }
        if self.contains(Self::STATS) {
            out.push(LibraryChange::Stats);
        }
        if self.contains(Self::RATINGS) {
            out.push(LibraryChange::Ratings);
        }
        out
    }
}

impl BitOr for InvalidationSet {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl BitOrAssign for InvalidationSet {
    fn bitor_assign(&mut self, rhs: Self) {
        self.insert(rhs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_set_reports_no_changes() {
        assert!(InvalidationSet::NONE.is_empty());
        assert!(InvalidationSet::NONE.library_changes().is_empty());
        assert!(!InvalidationSet::NONE.is_portraits_only());
    }

    #[test]
    fn union_preserves_canonical_library_change_order() {
        let mut set = InvalidationSet::RATINGS | InvalidationSet::MEMBERSHIP;
        set |= InvalidationSet::STATS | InvalidationSet::PORTRAITS;
        assert_eq!(set.library_changes(), LibraryChange::ALL);
        assert!(set.contains(InvalidationSet::MEMBERSHIP | InvalidationSet::RATINGS));
        assert!(!set.is_portraits_only());
    }

    #[test]
    fn portraits_only_emits_metadata_without_marking_other_visible_domains() {
        let set = InvalidationSet::PORTRAITS | InvalidationSet::CURATION;
        assert!(set.is_portraits_only());
        assert_eq!(set.library_changes(), vec![LibraryChange::Metadata]);
    }

    #[test]
    fn internal_only_flags_emit_no_wire_library_changes() {
        let set =
            InvalidationSet::PLACEMENTS | InvalidationSet::CURATION | InvalidationSet::DEVICES;
        assert!(!set.is_empty());
        assert!(set.library_changes().is_empty());
    }
}
