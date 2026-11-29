//! A page that could not be read says what, since when and why, and tries
//! again when asked ("Notice box" under "Controls" in
//! docs/internals/desktop.md).

use gpui::{App, ClickEvent, Div, SharedString, Window};

use crate::button::{Button, Role};
use crate::settings::words::{Clock, when};
use crate::theme::Status;

/// Why a page could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Problem {
    /// When the first read in a row that failed did, in Unix milliseconds.
    since: i64,
    /// What went wrong with the last, in the server's words.
    detail: String,
    /// Whether it is being read again.
    pub retrying: bool,
}

impl Problem {
    /// The problem after a read failed at `now`, given the one before it.
    pub(crate) fn after(before: Option<&Self>, detail: String, now: i64) -> Self {
        Self {
            since: before.map_or(now, |before| before.since),
            detail,
            retrying: false,
        }
    }

    /// Since when it has failed, and why.
    fn then(&self, clock: &Clock) -> String {
        let since = when(self.since, clock);
        match self.detail.trim().trim_end_matches('.') {
            "" => format!("Failing since {since}."),
            detail => format!("Failing since {since}: {detail}."),
        }
    }

    /// The notice on the page, whose Try again shows it is working while
    /// the page is read again. `what` says which page it is.
    pub(crate) fn notice(
        &self,
        what: impl Into<SharedString>,
        try_again: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Div {
        crate::controls::notice(
            Status::Fail,
            what,
            self.then(&crate::away::clock()),
            Some(
                Button::new("try-again", "Try again", Role::Secondary)
                    .busy(self.retrying)
                    .on_click(try_again),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::words::Style;

    #[test]
    fn a_problem_says_since_when_it_first_failed_and_why_it_last_did() {
        // 15 November 2026, 21:00 UTC, and the hour after.
        let since = 1_794_776_400_000;
        let clock = Clock {
            now: since + 3_600_000,
            zone: jiff::tz::TimeZone::UTC,
            style: Style::BRITISH,
        };
        let mut first = Problem::after(None, "the database is busy".to_owned(), since);
        assert_eq!(
            first.then(&clock),
            "Failing since today at 21:00: the database is busy."
        );
        // Tried again, it fails otherwise.
        first.retrying = true;
        let again = Problem::after(Some(&first), "it hung up.".to_owned(), since + 60_000);
        assert!(!again.retrying);
        assert_eq!(
            again.then(&clock),
            "Failing since today at 21:00: it hung up."
        );
        // With nothing more to say, no colon hangs at the end.
        let bare = Problem::after(None, " ".to_owned(), since);
        assert_eq!(bare.then(&clock), "Failing since today at 21:00.");
    }
}
