//! The way down the keys to the picture to show, and what the cover of an album has to
//! look like to end it.

use super::policy::has_several_fronts;
use super::{ArtworkRole, At, Key, MIN_OWN_COVER_PX, NextStep, Offered, OwnArt, Picture};

/// How many pixels wide and high a picture is.
type Size = (u32, u32);

/// The shorter side of an automatic portrait or header, after cropping.
const MIN_ARTIST_SIDE: u32 = 112;

/// A cover whose longer side has fewer pixels ends no search: a larger one is looked for.
const SMALL: u32 = MIN_OWN_COVER_PX;

/// What a cover has that ends the search for a larger one.
const LARGE: u32 = 500;

/// How many fronts of a source that has several are looked at by one key, from the first that
/// can show. One that was dropped counts too. Some releases have dozens.
const FRONTS: usize = 4;

/// Whether the shorter side is less than so many hundredths of the longer one.
fn is_narrower((width, height): Size, hundredths: u64) -> bool {
    let (shorter, longer) = (width.min(height), width.max(height));
    u64::from(shorter) * 100 < u64::from(longer) * hundredths
}

/// Whether a picture of this size may show without anybody picking it, for a subject that
/// has this of its own. The cover of an album may not where it is far from square, as an
/// unfolded sleeve and the card of a cassette are, or where it is as small as the album's
/// own. The front of a digipak may, at 0.84 to 0.89.
pub fn may_show(role: ArtworkRole, size: Option<Size>, own: OwnArt) -> bool {
    if role != ArtworkRole::Cover {
        return size.is_none_or(|(width, height)| width.min(height) >= MIN_ARTIST_SIDE);
    }
    let is_misshapen = size.is_some_and(|size| is_narrower(size, 72));
    let is_as_small = own == OwnArt::Small && OwnArt::of_cover(size) == OwnArt::Small;
    !(is_misshapen || is_as_small)
}

/// A picture that may show, once it is stored.
#[derive(Debug, Clone, Copy)]
struct Found {
    at: At,
    is: Offered,
}

impl Found {
    /// Its longer side. One of no known size counts as large, and is not judged by it.
    fn side(&self) -> u32 {
        let size = self.is.size;
        size.map_or(u32::MAX, |(width, height)| width.max(height))
    }

    /// Whether it is a front that may have its spine, a band or a slipcase on it. The clean
    /// front of a digipak has the same shape.
    fn is_askew(&self) -> bool {
        self.side() >= SMALL && self.is.size.is_some_and(|size| is_narrower(size, 90))
    }

    /// Whether it goes before such a one: it is nearly square, and large if that is.
    fn is_instead_of(&self, askew: &Self) -> bool {
        let least = if askew.side() >= LARGE { LARGE } else { SMALL };
        self.side() >= least && self.is.size.is_some_and(|size| !is_narrower(size, 94))
    }
}

/// A search, as far as it is.
pub(super) struct Search<F> {
    role: ArtworkRole,
    own: OwnArt,
    only_stored: bool,
    takes: F,
    /// The picture that ended it.
    found: Option<Found>,
    /// The largest cover so far, where the first one was small.
    fallback: Option<Found>,
}

impl<F: FnMut(Option<i64>) -> bool> Search<F> {
    /// One that asks `takes` at each step that would tell more whether to end with it. That
    /// is given when the source said that it has nothing, if it did. The search goes on
    /// without the step otherwise.
    pub(super) fn new((role, own): (ArtworkRole, OwnArt), only_stored: bool, takes: F) -> Self {
        Self {
            role,
            own,
            only_stored,
            takes,
            found: None,
            fallback: None,
        }
    }

    /// Whether a picture ended it. Only what is tried together with that is left.
    pub(super) fn is_over(&self) -> bool {
        self.found.is_some()
    }

    /// The picture to show, once all keys are gone through.
    pub(super) fn end(mut self) -> Result<Option<At>, NextStep> {
        // The album's own stays rather than give way to one that is as small.
        let is_better = |of: &Found| self.own != OwnArt::Small || of.side() >= SMALL;
        let Some(Found { at, is }) = self.found.or(self.fallback.filter(is_better)) else {
            return Ok(None);
        };
        match is.picture {
            Picture::Pending => self.step(NextStep::Download(at), None)?,
            Picture::NotNow => self.step(NextStep::Wait, None)?,
            Picture::Stored | Picture::Dropped => {}
        }
        Ok(Some(at))
    }

    /// An error is the step that ends the search.
    pub(super) fn step(&mut self, step: NextStep, none_at: Option<i64>) -> Result<(), NextStep> {
        if (self.takes)(none_at) {
            return Err(step);
        }
        Ok(())
    }

    /// A picture, if it may show and enough is known of it to tell.
    fn judged(&mut self, at: At, is: Offered) -> Result<Option<Found>, NextStep> {
        let is_known = is.size.is_some() && self.role == ArtworkRole::Cover && !self.only_stored;
        match is.picture {
            Picture::Stored => {}
            Picture::Pending | Picture::NotNow if is_known => {}
            Picture::Pending => {
                self.step(NextStep::Download(at), None)?;
                return Ok(None);
            }
            Picture::NotNow => {
                self.step(NextStep::Wait, None)?;
                return Ok(None);
            }
            Picture::Dropped => return Ok(None),
        }
        // Whether the album's own gives way to it is said at the end.
        Ok(may_show(self.role, is.size, OwnArt::None).then_some(Found { at, is }))
    }

    /// Goes through what the source has by one key.
    pub(super) fn go_through(
        &mut self,
        (key, by): (usize, &Key),
        offers: &[Offered],
    ) -> Result<(), NextStep> {
        let is_cover = self.role == ArtworkRole::Cover;
        let has_several = is_cover && has_several_fronts(&by.source, by.kind);
        let mut end = offers.len();
        for (offer, is) in offers.iter().enumerate() {
            if offer >= end {
                break;
            }
            let Some(mut cover) = self.judged(At { key, offer }, *is)? else {
                continue;
            };
            if has_several {
                end = end.min(offer + FRONTS);
            }
            if has_several && cover.is_askew() {
                // One that cannot be had now is not waited for, as there is one to show.
                let others = offers.iter().enumerate().take(end).skip(offer + 1);
                for (offer, is) in others {
                    if is.picture == Picture::NotNow {
                        continue;
                    }
                    let other = self.judged(At { key, offer }, *is)?;
                    if let Some(other) = other.filter(|other| other.is_instead_of(&cover)) {
                        cover = other;
                        break;
                    }
                }
            }
            let is_enough = !is_cover
                || cover.side() >= LARGE
                || cover.side() >= SMALL && self.fallback.is_none();
            // Another rule that is tried together with this one may have ended it.
            if is_enough || self.found.is_some() {
                self.found.get_or_insert(cover);
                break;
            }
            if self.fallback.is_none_or(|held| cover.side() > held.side()) {
                self.fallback = Some(cover);
            }
        }
        Ok(())
    }
}
