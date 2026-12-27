//! How far each source is with an album, as a client is told it: one function
//! of what is stored of the album and of what each service may be asked. See
//! "Reading them" in docs/internals/album-credits.md.

use ritornel_contract::CreditState;

/// Whether a service may be asked about an album.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reach {
    /// Online lookups are off, or the switch of this service.
    Off,
    /// It answers nobody without a token, and there is none.
    NoToken,
    /// Waiting for an operator to resume it.
    Paused,
    /// It refused the token.
    Refused,
    /// It failed about the album, or is left alone, and is asked later.
    Later,
    /// It may be asked.
    Now,
}

/// What a service has said about an album, by what is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Word {
    /// Nothing that lasts.
    None,
    /// Something that counts in the credits.
    Counts,
    /// That it has nothing there.
    Absent,
    /// Nothing that could be read.
    Unreadable,
}

/// One service and one album.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Side {
    pub(super) word: Word,
    /// Whether the reader that there is now has yet to ask it all.
    pub(super) is_left: bool,
    pub(super) reach: Reach,
}

impl Side {
    fn state(self) -> CreditState {
        match (self.word, self.reach) {
            // It counts for as long as nothing takes its place.
            (Word::Counts, _) => CreditState::Fetched,
            (Word::Absent, _) if !self.is_left => CreditState::Absent,
            (Word::Unreadable, _) if !self.is_left => CreditState::Unreadable,
            (_, Reach::Off) => CreditState::LookupsOff,
            (_, Reach::NoToken) => CreditState::NoToken,
            (_, Reach::Refused) => CreditState::TokenRefused,
            // It is not asked about releases of another service.
            (Word::None, _) if !self.is_left => CreditState::Absent,
            (_, Reach::Later) => CreditState::Failed,
            (_, Reach::Now | Reach::Paused) => CreditState::Waiting,
        }
    }
}

/// How far the sources are with an album that is matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AlbumProgress {
    /// The one that is asked about the release that it is matched to.
    pub(super) releases: Side,
    /// Those of editions, which are found by what that release links to.
    pub(super) editions: Vec<Side>,
}

impl AlbumProgress {
    /// Whether the release that names the editions is as it is going to be, and
    /// can be read.
    fn names_editions(&self) -> bool {
        !self.releases.is_left && self.releases.word == Word::Counts
    }

    /// What a client is told of each, in this order.
    pub(crate) fn states(&self) -> Vec<CreditState> {
        let releases = self.releases;
        let is_to_come = releases.is_left && releases.reach == Reach::Now;
        let of_editions = self.editions.iter().map(|side| match side.state() {
            // They cannot be asked for before the release is there.
            CreditState::Waiting | CreditState::Failed if !is_to_come && !self.names_editions() => {
                CreditState::Blocked
            }
            state => state,
        });
        [releases.state()].into_iter().chain(of_editions).collect()
    }

    /// Whether each is still to be asked about the album, in the same order. No
    /// edition can be asked for where no release names any, nor is to.
    pub(super) fn outstanding(&self) -> impl Iterator<Item = bool> {
        let releases = self.releases;
        let may_name = releases.word == Word::Counts || releases.is_left;
        let of_editions = self
            .editions
            .iter()
            .map(move |side| side.is_left && may_name);
        [releases.is_left].into_iter().chain(of_editions)
    }

    /// Whether anything more about the album can be asked right now.
    pub(crate) fn is_due(&self) -> bool {
        let is_due = |side: &Side| side.is_left && side.reach == Reach::Now;
        is_due(&self.releases) || self.names_editions() && self.editions.iter().any(is_due)
    }
}

#[cfg(test)]
mod tests {
    use CreditState::{
        Absent, Blocked, Failed, Fetched, LookupsOff, NoToken, TokenRefused, Unreadable, Waiting,
    };

    use super::*;

    fn side(word: Word, is_left: bool, reach: Reach) -> Side {
        Side {
            word,
            is_left,
            reach,
        }
    }

    /// One service by itself.
    #[test]
    fn state_is_what_was_said_or_what_is_in_the_way() {
        let all = [
            Reach::Off,
            Reach::NoToken,
            Reach::Refused,
            Reach::Later,
            Reach::Now,
        ];
        let in_the_way = [LookupsOff, NoToken, TokenRefused, Failed, Waiting];
        for (reach, why) in all.into_iter().zip(in_the_way) {
            for (word, is_left, state) in [
                // What counts stays, and so does the last word of this reader.
                (Word::Counts, false, Fetched),
                (Word::Counts, true, Fetched),
                (Word::Absent, false, Absent),
                (Word::Unreadable, false, Unreadable),
                // That of another is to be asked for again.
                (Word::Absent, true, why.clone()),
                (Word::Unreadable, true, why.clone()),
                (Word::None, true, why),
            ] {
                let side = side(word, is_left, reach);
                assert_eq!(side.state(), state, "{side:?}");
            }
        }
        // A release of a service that is not this one is never asked about.
        assert_eq!(side(Word::None, false, Reach::Now).state(), Absent);
    }

    /// Both, where the release decides on the editions.
    #[test]
    fn editions_wait_for_a_release_that_comes_and_for_no_other() {
        let is_in = side(Word::Counts, false, Reach::Now);
        let is_old = side(Word::Counts, true, Reach::Now);
        let is_to_come = side(Word::None, true, Reach::Now);
        let has_failed = side(Word::None, true, Reach::Later);
        let is_old_and_failed = side(Word::Counts, true, Reach::Later);
        let is_absent = side(Word::Absent, false, Reach::Now);
        let is_unreadable = side(Word::Unreadable, false, Reach::Now);
        let open = side(Word::None, true, Reach::Now);
        let tried = side(Word::None, true, Reach::Later);
        let table = [
            // The release, the editions, what is told of them, and whether
            // anything can be asked now.
            (is_in, open, [Fetched, Waiting], true),
            (is_in, tried, [Fetched, Failed], false),
            (is_in, is_in, [Fetched, Fetched], false),
            (is_in, is_old, [Fetched, Fetched], true),
            (is_in, is_absent, [Fetched, Absent], false),
            (is_in, is_unreadable, [Fetched, Unreadable], false),
            (is_to_come, open, [Waiting, Waiting], true),
            (is_to_come, tried, [Waiting, Failed], true),
            (is_old, open, [Fetched, Waiting], true),
            (is_old, is_old, [Fetched, Fetched], true),
            (has_failed, open, [Failed, Blocked], false),
            (has_failed, tried, [Failed, Blocked], false),
            (is_old_and_failed, open, [Fetched, Blocked], false),
            (is_old_and_failed, is_old, [Fetched, Fetched], false),
            (is_absent, open, [Absent, Blocked], false),
            (is_unreadable, open, [Unreadable, Blocked], false),
        ];
        for (releases, editions, states, is_due) in table {
            let editions = vec![editions];
            let progress = AlbumProgress { releases, editions };
            assert_eq!(progress.states(), states, "{progress:?}");
            assert_eq!(progress.is_due(), is_due, "{progress:?}");
        }
        // What only the listener can change is said whatever the release is.
        for (reach, state) in [(Reach::NoToken, NoToken), (Reach::Refused, TokenRefused)] {
            for releases in [is_in, is_to_come, has_failed, is_unreadable] {
                let editions = side(Word::None, reach == Reach::Refused, reach);
                let editions = vec![editions];
                let progress = AlbumProgress { releases, editions };
                assert_eq!(progress.states()[1], state, "{progress:?}");
            }
        }
        let off = side(Word::None, false, Reach::Off);
        let progress = AlbumProgress {
            releases: off,
            editions: vec![off],
        };
        assert_eq!(progress.states(), [LookupsOff, LookupsOff]);
        assert!(!progress.is_due());
    }
}
