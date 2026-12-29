//! Back and Forward keep whole pages except for Library visits, which
//! share one wall ("Frame and navigation" in docs/internals/desktop.md).

use gpui::NavigationDirection;

/// The tabs of the title bar, in their order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
    Today,
    Library,
    Playlists,
    History,
    Devices,
}

impl Tab {
    pub(crate) const ALL: [Self; 5] = [
        Self::Today,
        Self::Library,
        Self::Playlists,
        Self::History,
        Self::Devices,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Library => "Library",
            Self::Playlists => "Playlists",
            Self::History => "History",
            Self::Devices => "Devices",
        }
    }
}

/// What a page is, for knowing whether a place is the one already open.
pub(crate) trait Place {
    /// The tab the page is under: an album's is the Library, however it was reached.
    fn tab(&self) -> Tab;
    /// Whether it is the same page as `other`.
    fn same(&self, other: &Self) -> bool;
}

/// Maximum number of visits kept in addition to the current one.
pub(crate) const DEPTH: usize = 100;

/// The current page and up to DEPTH other pages split between both directions.
#[derive(Debug)]
pub(crate) struct History<P> {
    behind: Vec<P>,
    ahead: Vec<P>,
    current: P,
}

impl<P: Place> History<P> {
    pub(crate) fn new(first: P) -> Self {
        Self {
            behind: Vec::new(),
            ahead: Vec::new(),
            current: first,
        }
    }

    pub(crate) fn current(&self) -> &P {
        &self.current
    }

    /// Update the current visit before leaving it.
    pub(crate) fn current_mut(&mut self) -> &mut P {
        &mut self.current
    }

    pub(crate) fn can_move(&self, direction: NavigationDirection) -> bool {
        match direction {
            NavigationDirection::Back => !self.behind.is_empty(),
            NavigationDirection::Forward => !self.ahead.is_empty(),
        }
    }

    /// The page Back would go to.
    pub(crate) fn previous(&self) -> Option<&P> {
        self.behind.last()
    }

    /// Keep the nearest two pages in each direction warm.
    pub(crate) fn distant(&self) -> impl Iterator<Item = &P> {
        self.behind
            .iter()
            .rev()
            .skip(2)
            .chain(self.ahead.iter().rev().skip(2))
    }

    /// Opens `place`, keeping this page to come back to. The page already
    /// open opens nothing: `false`.
    pub(crate) fn go(&mut self, place: P) -> bool {
        if place.same(&self.current) {
            return false;
        }
        self.ahead.clear();
        let left = std::mem::replace(&mut self.current, place);
        self.behind.push(left);
        if self.behind.len() > DEPTH {
            self.behind.remove(0);
        }
        true
    }

    /// Move one step and return the page just left, if there was a step.
    pub(crate) fn travel(&mut self, direction: NavigationDirection) -> Option<&P> {
        let (from, to) = match direction {
            NavigationDirection::Back => (&mut self.behind, &mut self.ahead),
            NavigationDirection::Forward => (&mut self.ahead, &mut self.behind),
        };
        to.push(std::mem::replace(&mut self.current, from.pop()?));
        to.last()
    }

    /// Visits every kept page (`behind`, `current`, and `ahead`).
    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = &mut P> {
        self.behind
            .iter_mut()
            .chain(std::iter::once(&mut self.current))
            .chain(self.ahead.iter_mut())
    }

    /// Keeps only pages in `behind` and `ahead` for which `keep` returns true.
    pub(crate) fn retain_other(&mut self, keep: impl Fn(&P) -> bool) {
        self.behind.retain(&keep);
        self.ahead.retain(&keep);
    }

    /// The page that [`Self::prune`] would leave current without mutating
    /// history, or `None` if `prune` would fall back.
    pub(crate) fn first_surviving(&self, keep: impl Fn(&P) -> bool) -> Option<&P> {
        if keep(&self.current) {
            return Some(&self.current);
        }
        self.behind.iter().rev().find(|page| keep(page))
    }

    /// Keeps only pages for which `keep` returns true across `behind`, `ahead`,
    /// and `current`. If `current` is dropped, replaces it with the nearest
    /// kept page in `behind` or `fallback()` (without pushing it onto `ahead`)
    /// and returns `true`.
    pub(crate) fn prune(
        &mut self,
        keep: impl Fn(&P) -> bool,
        fallback: impl FnOnce() -> P,
    ) -> bool {
        self.retain_other(&keep);
        if keep(&self.current) {
            return false;
        }
        let next = self.behind.pop().unwrap_or_else(fallback);
        self.current = next;
        true
    }
}

/// Changes while hidden or waiting for a read share one follow-up.
/// A whole-page change takes precedence over plays alone.
#[derive(Debug, Default)]
pub(crate) struct Freshness {
    behind: bool,
    /// What changed while waiting: `Some(true)` for plays alone.
    missed: Option<bool>,
}

impl Freshness {
    /// A change heard, of plays alone or not: what to read now, if anything.
    pub(crate) fn heard(&mut self, plays_only: bool) -> Option<bool> {
        if !self.behind {
            return Some(plays_only);
        }
        self.defer(plays_only);
        None
    }

    pub(crate) fn defer(&mut self, plays_only: bool) {
        self.missed = Some(self.missed.unwrap_or(true) && plays_only);
    }

    pub(crate) fn pending(&mut self) -> Option<bool> {
        if self.behind {
            None
        } else {
            self.missed.take()
        }
    }

    /// The page shown again, or put behind another: what to read now.
    pub(crate) fn shown(&mut self, shown: bool) -> Option<bool> {
        self.behind = !shown;
        self.pending()
    }

    /// Whether the page is currently shown.
    pub(crate) fn is_shown(&self) -> bool {
        !self.behind
    }

    /// Clears a pending missed change when a background load covers it.
    pub(crate) fn clear_missed(&mut self) {
        self.missed = None;
    }

    /// Whether the page is hidden with an unread change waiting for `shown(true)`.
    pub(crate) fn is_stale(&self) -> bool {
        self.behind && self.missed.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use NavigationDirection::{Back, Forward};

    #[derive(Debug, Clone, PartialEq)]
    enum Test {
        Tab(Tab),
        Album(u32),
    }

    impl Place for Test {
        fn tab(&self) -> Tab {
            match self {
                Self::Tab(tab) => *tab,
                Self::Album(_) => Tab::Library,
            }
        }
        fn same(&self, other: &Self) -> bool {
            self == other
        }
    }

    #[test]
    fn going_deeper_and_back_returns_through_the_pages_in_order() {
        let mut history = History::new(Test::Tab(Tab::Library));
        assert!(!history.can_move(Back));
        assert!(history.go(Test::Album(1)));
        assert!(history.go(Test::Album(2)));
        assert_eq!(history.current().tab(), Tab::Library);
        assert_eq!(history.travel(Back), Some(&Test::Album(2)));
        assert_eq!(history.current(), &Test::Album(1));
        assert_eq!(history.travel(Back), Some(&Test::Album(1)));
        assert_eq!(history.current(), &Test::Tab(Tab::Library));
        assert_eq!(history.travel(Back), None);
        assert!(history.travel(Forward).is_some());
        assert_eq!(history.current(), &Test::Album(1));
        assert!(!history.go(Test::Album(1)));
        assert!(history.can_move(Forward));
        assert!(history.go(Test::Album(3)));
        assert_eq!(history.travel(Forward), None);
        assert_eq!(history.previous(), Some(&Test::Album(1)));
    }

    #[test]
    fn the_page_already_open_opens_nothing() {
        let mut history = History::new(Test::Tab(Tab::Library));
        assert!(!history.go(Test::Tab(Tab::Library)));
        assert!(history.go(Test::Tab(Tab::History)));
        assert!(!history.go(Test::Tab(Tab::History)));
        assert_eq!(history.previous(), Some(&Test::Tab(Tab::Library)));
    }

    #[test]
    fn a_page_behind_reads_once_when_it_is_shown_again() {
        let mut page = Freshness::default();
        assert_eq!(page.heard(true), Some(true));
        assert_eq!(page.shown(false), None);
        assert_eq!(page.heard(true), None);
        assert_eq!(page.heard(true), None);
        assert_eq!(page.shown(true), Some(true));
        assert_eq!(page.shown(true), None);
        assert_eq!(page.shown(false), None);
        assert_eq!(page.heard(true), None);
        assert_eq!(page.heard(false), None);
        assert_eq!(page.heard(true), None);
        assert_eq!(page.shown(true), Some(false));
        assert_eq!(page.heard(false), Some(false));
    }

    #[test]
    fn only_the_last_hundred_pages_are_kept() {
        let mut history = History::new(Test::Album(0));
        for page in 1..=150 {
            history.go(Test::Album(page));
        }
        let mut steps = 0;
        while history.travel(Back).is_some() {
            steps += 1;
        }
        assert_eq!(steps, DEPTH);
        assert_eq!(history.current(), &Test::Album(50));
    }

    #[test]
    fn prune_drops_unkept_pages_and_steps_back_without_leaving_current_ahead() {
        let mut history = History::new(Test::Tab(Tab::Library));
        history.go(Test::Album(1));
        history.go(Test::Album(2));
        history.go(Test::Album(3));
        assert!(history.travel(Back).is_some());
        assert_eq!(history.current(), &Test::Album(2));

        // Dropping current + Album(1) skips straight back to Library while
        // keeping Forward on Album(3) and never leaving Album(2) ahead.
        assert!(history.prune(
            |p| !matches!(p, Test::Album(1) | Test::Album(2)),
            || Test::Tab(Tab::Library),
        ));
        assert_eq!(history.current(), &Test::Tab(Tab::Library));
        assert!(!history.can_move(Back));
        assert!(history.travel(Forward).is_some());
        assert_eq!(history.current(), &Test::Album(3));

        // Pruning past the beginning falls back to the supplied page.
        let mut sole = History::new(Test::Album(9));
        assert!(sole.prune(|p| !matches!(p, Test::Album(9)), || Test::Tab(Tab::Library)));
        assert_eq!(sole.current(), &Test::Tab(Tab::Library));
        assert!(!sole.can_move(Back));
        assert!(!sole.can_move(Forward));

        // Keeping current prunes only behind/ahead and returns false.
        let mut kept = History::new(Test::Tab(Tab::Library));
        kept.go(Test::Album(1));
        kept.go(Test::Album(2));
        kept.go(Test::Album(3));
        assert!(kept.travel(Back).is_some());
        assert!(!kept.prune(
            |p| !matches!(p, Test::Album(1) | Test::Album(3)),
            || Test::Tab(Tab::Library),
        ));
        assert_eq!(kept.current(), &Test::Album(2));
        assert_eq!(kept.previous(), Some(&Test::Tab(Tab::Library)));
        assert!(!kept.can_move(Forward));
    }
}
