//! When clients are told to read `lookups.status` again. See "When it is told"
//! in docs/internals/contract.md.
//!
//! A stage or a service that does something else is told at once. Counts, which
//! change with each album, are told at most every [`COUNTS_EVERY`], and the last
//! of them always is. An event carries nothing, so any number of them are one.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::dispatch::{Core, lock, stopped};

/// How long it is at least from one event to the next that is only about counts.
const COUNTS_EVERY: Duration = Duration::from_secs(5);

/// What there is to tell, and when.
#[derive(Debug, Default)]
pub(crate) struct LookupHints {
    state: Mutex<State>,
    /// Wakes the task that sends what waits.
    wake: Notify,
}

#[derive(Debug, Default)]
struct State {
    sent_at: Option<Instant>,
    /// Whether counts have changed since.
    is_owed: bool,
    /// When services are asked again that are left alone now.
    rests: BTreeSet<Instant>,
}

impl LookupHints {
    /// Notes that an event goes out, which tells the counts as well.
    pub(crate) fn sent(&self) {
        let mut state = lock(&self.state);
        state.sent_at = Some(Instant::now());
        state.is_owed = false;
    }

    /// Has it told, soon, that counts have changed.
    pub(crate) fn counted(&self) {
        lock(&self.state).is_owed = true;
        self.wake.notify_one();
    }

    /// Has it told when a service's rest is over, whatever is left to ask it.
    #[cfg(any(test, feature = "musicbrainz", feature = "itunes"))]
    pub(crate) fn rests_until(&self, until: Instant) {
        lock(&self.state).rests.insert(until);
        self.wake.notify_one();
    }

    /// When the next event that waits is due.
    fn due(&self, now: Instant) -> Option<Instant> {
        let state = lock(&self.state);
        let counts = state.sent_at.map_or(now, |at| at + COUNTS_EVERY);
        let counts = state.is_owed.then_some(counts);
        counts.into_iter().chain(state.rests.first().copied()).min()
    }

    /// Forgets the rests that are over.
    fn forget_rested(&self, now: Instant) {
        lock(&self.state).rests.retain(|until| *until > now);
    }
}

/// Sends what waits, until the server stops.
pub(crate) async fn run(core: Arc<Core>) {
    let mut stop = core.shutdown_signal();
    let hints = core.lookup_hints();
    while !*stop.borrow() {
        let now = Instant::now();
        let due = hints.due(now);
        if due.is_some_and(|at| at <= now) {
            hints.forget_rested(now);
            core.lookups_changed();
            continue;
        }
        // What is sent meanwhile may take its place, so it is worked out again.
        tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            () = hints.wake.notified() => {}
            () = tokio::time::sleep_until(due.unwrap_or(now)), if due.is_some() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use ritornel_contract::{Frame, Topic};

    use super::*;
    use crate::session::{Session, SessionGrant};

    impl LookupHints {
        pub(crate) fn is_owed(&self) -> bool {
            lock(&self.state).is_owed
        }

        pub(crate) fn rests(&self) -> usize {
            lock(&self.state).rests.len()
        }
    }

    /// How many events were sent since this was last asked.
    fn told(session: &Session) -> usize {
        let is_event = |frame: &Frame| matches!(frame, Frame::Notification(_));
        session
            .drain()
            .iter()
            .filter(|frame| is_event(frame))
            .count()
    }

    fn listening() -> (Arc<Core>, crate::testing::Scratch, Arc<Session>) {
        let (core, scratch) = crate::testing::core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        session.subscribe(&[Topic::Lookups]);
        tokio::spawn(run(Arc::clone(&core)));
        (core, scratch, session)
    }

    /// Lets this much of the paused clock pass, and the task do what is due.
    async fn pass(time: Duration) {
        // sleep: on the paused clock, which passes once the task waits.
        tokio::time::sleep(time + Duration::from_millis(1)).await;
    }

    const MOMENT: Duration = Duration::ZERO;

    #[tokio::test(start_paused = true)]
    async fn burst_of_counts_is_told_at_once_and_once_more() {
        let (core, _scratch, session) = listening();
        pass(MOMENT).await;
        assert_eq!(told(&session), 0);
        core.lookup_hints().counted();
        pass(MOMENT).await;
        assert_eq!(told(&session), 1);
        for _ in 0..4 {
            core.lookup_hints().counted();
            pass(Duration::from_secs(1)).await;
        }
        assert_eq!(told(&session), 0);
        pass(Duration::from_secs(1)).await;
        assert_eq!(told(&session), 1);
        pass(COUNTS_EVERY * 10).await;
        assert_eq!(told(&session), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn what_is_told_at_once_tells_the_counts_too() {
        let (core, _scratch, session) = listening();
        core.lookups_changed();
        assert_eq!(told(&session), 1);
        core.lookup_hints().counted();
        pass(Duration::from_secs(1)).await;
        assert_eq!(told(&session), 0);
        assert!(core.lookup_hints().is_owed());
        core.lookups_changed();
        assert!(!core.lookup_hints().is_owed());
        assert_eq!(told(&session), 1);
        pass(COUNTS_EVERY * 10).await;
        assert_eq!(told(&session), 0);
        // The next is counted from the last that went out.
        core.lookup_hints().counted();
        pass(MOMENT).await;
        assert_eq!(told(&session), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn end_of_each_rest_is_told() {
        let (core, _scratch, session) = listening();
        let now = Instant::now();
        for rest in [30, 10] {
            core.lookup_hints()
                .rests_until(now + Duration::from_secs(rest));
        }
        for (time, events) in [(9, 0), (1, 1), (10, 0), (10, 1), (600, 0)] {
            pass(Duration::from_secs(time)).await;
            assert_eq!(told(&session), events, "after {time} s more");
        }
        assert_eq!(core.lookup_hints().rests(), 0);
    }
}
