//! Whose album it is, and how each person stands in the library: what an album's page
//! goes by besides its credits. It knows no source by name.

use std::collections::BTreeSet;

use super::{Identifier, Key};

/// Whose album it is: people under their own names, and the members of bands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BandLineup {
    /// The artists of the album who are known to be one person.
    pub solo_artists: BTreeSet<Identifier>,
    /// The members of its other artists. Somebody who left and came back is here once for
    /// each time.
    pub members: Vec<BandMember>,
    /// The year that the album first came out.
    pub release_year: Option<i32>,
}

/// One time that somebody was in a band.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandMember {
    /// Who.
    pub id: Identifier,
    /// The year that they joined, where it is known.
    pub begin_year: Option<i32>,
    /// The year that they left, where it is known.
    pub end_year: Option<i32>,
    /// Whether they are known to have left.
    pub ended: bool,
    /// Whether they were only a guest, or with it on tour.
    pub guest_or_touring: bool,
}

/// How well the library knows somebody whom an album credits, from everything else in it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PersonSignals {
    /// How many albums are by them or by a band of theirs.
    pub artist_albums: u32,
    /// How many albums credit them. It is only told of somebody without any of their own.
    pub credited_albums: u32,
    /// Whether a portrait of them shows.
    pub has_portrait: bool,
}

impl BandMember {
    /// Whether their dates say that they were in it that year.
    fn is_in(&self, year: i32) -> bool {
        let is_dated = self.begin_year.is_some() || self.end_year.is_some();
        // They left at a time that nobody gives, which may be before that year.
        let left_unknown = self.ended && self.end_year.is_none();
        is_dated
            && !left_unknown
            && self.begin_year.is_none_or(|begin| begin <= year)
            && self.end_year.is_none_or(|end| year <= end)
    }

    fn is_undated(&self) -> bool {
        self.begin_year.is_none() && self.end_year.is_none()
    }
}

impl BandLineup {
    /// Whether whoever has these keys leads the page once they have a credit of the first
    /// headings.
    pub(super) fn leads(&self, keys: &[Key]) -> bool {
        let is_solo = |key: &Key| matches!(key, Key::Id(id) if self.solo_artists.contains(id));
        keys.iter().any(is_solo) || self.times(keys).any(|of| self.is_confirmed(of))
    }

    /// Whether they were in the band by their dates, or may have been: as there are none,
    /// or as they are not known to have left and nobody says when the album came out.
    pub(super) fn has_member(&self, keys: &[Key]) -> bool {
        self.times(keys).any(|of| {
            let is_in = match self.release_year {
                Some(year) => of.is_in(year),
                None => !of.ended && of.end_year.is_none(),
            };
            of.is_undated() || is_in
        })
    }

    fn is_confirmed(&self, of: &BandMember) -> bool {
        self.release_year.is_some_and(|year| of.is_in(year))
    }

    /// Each time that they were in a band as more than a guest.
    fn times(&self, keys: &[Key]) -> impl Iterator<Item = &BandMember> {
        let members = self.members.iter().filter(|of| !of.guest_or_touring);
        members.filter(|of| {
            let mut keys = keys.iter();
            keys.any(|key| matches!(key, Key::Id(id) if *id == of.id))
        })
    }
}
