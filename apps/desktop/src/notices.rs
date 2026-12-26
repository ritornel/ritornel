//! The window's notices: a few words over the player bar for a moment
//! (`bar::toast`), such as a song added to Up next or a call that failed.
//! Created once at the app level alongside `Player`, drawn by the main window,
//! and shared by whatever has something to say.

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{Context, SharedString, Task};

use crate::marks::Mark;

/// How long a notice stays, in milliseconds.
pub(crate) const SHOWN_MS: u64 = 2600;

pub(crate) type Undo = Rc<dyn Fn(&mut gpui::App)>;

/// What is being said.
#[derive(Clone)]
pub(crate) struct Notice {
    pub text: SharedString,
    /// The mark of what waits on you or went wrong. Anything else has none.
    pub mark: Option<Mark>,
    /// True for a satellite's "hub away" notice, which the shell hides while
    /// the Library body itself is already showing the unreachable-hub view.
    pub hub_away: bool,
    pub since: Instant,
    pub undo: Option<Undo>,
}

/// What the window says for a moment, one thing at a time.
#[derive(Default)]
pub(crate) struct Notices {
    shown: Option<Notice>,
    ends: Option<Task<()>>,
}

impl Notices {
    /// What is being said now.
    pub(crate) fn shown(&self) -> Option<&Notice> {
        self.shown.as_ref()
    }

    /// Says `text` for a moment, in place of whatever was being said.
    pub(crate) fn say(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.show(None, text.into(), false, None, cx);
    }

    /// The same, of what waits on you or went wrong, after its mark: a
    /// status for a thing that is here, or a [`Mark`] for one that is not.
    pub(crate) fn say_status(
        &mut self,
        status: impl Into<Mark>,
        text: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.show(Some(status.into()), text.into(), false, None, cx);
    }

    /// A satellite's "hub away" notice; tagged so the shell can suppress it at
    /// presentation time when the Library body already shows the away screen.
    pub(crate) fn say_hub_away(
        &mut self,
        status: impl Into<Mark>,
        text: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.show(Some(status.into()), text.into(), true, None, cx);
    }

    pub(crate) fn with_undo(&mut self, text: String, undo: Undo, cx: &mut Context<Self>) {
        self.show(None, text.into(), false, Some(undo), cx);
    }

    pub(crate) fn clear_undo(&mut self, cx: &mut Context<Self>) {
        if self.shown.as_ref().is_some_and(|n| n.undo.is_some()) {
            self.shown = None;
            self.ends = None;
            cx.notify();
        }
    }

    fn show(
        &mut self,
        mark: Option<Mark>,
        text: SharedString,
        hub_away: bool,
        undo: Option<Undo>,
        cx: &mut Context<Self>,
    ) {
        let duration = if undo.is_some() { 6000 } else { SHOWN_MS };
        self.shown = Some(Notice {
            undo,
            text,
            mark,
            hub_away,
            since: Instant::now(),
        });
        self.ends = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(duration))
                .await;
            this.update(cx, |notices, cx| {
                notices.shown = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, Entity, TestAppContext};

    use super::*;
    use crate::theme::Status;

    fn said(notices: &Entity<Notices>, cx: &mut TestAppContext) -> Option<(String, Option<Mark>)> {
        notices.read_with(cx, |notices, _| {
            notices
                .shown()
                .map(|notice| (notice.text.to_string(), notice.mark))
        })
    }

    #[gpui::test]
    fn a_notice_carries_its_status_and_the_next_takes_its_place(cx: &mut TestAppContext) {
        let notices = cx.new(|_| Notices::default());
        assert_eq!(said(&notices, cx), None);

        notices.update(cx, |notices, cx| notices.say("Invented plays next", cx));
        assert_eq!(
            said(&notices, cx),
            Some(("Invented plays next".to_owned(), None))
        );

        notices.update(cx, |notices, cx| {
            notices.say_status(Status::Fail, "That did not work", cx);
        });
        assert_eq!(
            said(&notices, cx),
            Some((
                "That did not work".to_owned(),
                Some(Mark::here(Status::Fail))
            ))
        );

        // A thing that is not here keeps its ring.
        notices.update(cx, |notices, cx| {
            notices.say_status(Mark::away(Status::Need), "Can’t reach Studio Mac.", cx);
        });
        assert_eq!(
            said(&notices, cx).and_then(|(_, mark)| mark),
            Some(Mark::away(Status::Need))
        );
    }

    #[gpui::test]
    fn a_notice_goes_after_a_moment_and_a_later_one_has_a_moment_of_its_own(
        cx: &mut TestAppContext,
    ) {
        let notices = cx.new(|_| Notices::default());
        let most = Duration::from_millis(SHOWN_MS - 100);
        notices.update(cx, |notices, cx| notices.say("First", cx));
        cx.executor().advance_clock(most);
        notices.update(cx, |notices, cx| notices.say("Second", cx));
        // The first one's end does not end the second.
        cx.executor().advance_clock(most);
        cx.run_until_parked();
        assert_eq!(said(&notices, cx), Some(("Second".to_owned(), None)));
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!(said(&notices, cx), None);
    }
}
