//! When clients are told to read `providers.list` and `library.coverage` again. See
//! "When it is told" in docs/internals/contract.md.
//!
//! The first change is told at once, and what changes within [`HOLD`] of that is told
//! together once it is over. An event carries nothing, so any number of them are one.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ritornel_contract::Event;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::dispatch::{Core, lock, stopped};

/// How long it is at least from one event to the next.
const HOLD: Duration = Duration::from_secs(5);

/// What there is to tell, and when.
#[derive(Debug, Default)]
pub(crate) struct ProviderHints {
    state: Mutex<State>,
    /// Wakes the task that sends what waits.
    wake: Notify,
}

#[derive(Debug, Default)]
struct State {
    sent_at: Option<Instant>,
    /// Whether anything has changed since.
    is_owed: bool,
    /// When providers may be asked again that are left alone now.
    rests: BTreeSet<Instant>,
}

impl ProviderHints {
    /// Has it told, soon, that something changed.
    pub(crate) fn changed(&self) {
        lock(&self.state).is_owed = true;
        self.wake.notify_one();
    }

    /// Has it told when a provider's rest is over, whatever is left to ask it.
    #[cfg(any(test, feature = "musicbrainz", feature = "itunes"))]
    pub(crate) fn rests_until(&self, until: Instant) {
        lock(&self.state).rests.insert(until);
        self.wake.notify_one();
    }

    /// Whether an event is due now, which it then counts as sent, or else when the next is.
    fn take_due(&self, now: Instant) -> Result<(), Option<Instant>> {
        let mut state = lock(&self.state);
        let over = state.rests.extract_if(..=now, |_| true).count();
        state.is_owed |= over > 0;
        let opens = state.sent_at.map_or(now, |at| at + HOLD);
        if state.is_owed && opens <= now {
            state.sent_at = Some(now);
            state.is_owed = false;
            return Ok(());
        }
        let owed = state.is_owed.then_some(opens);
        Err(owed.into_iter().chain(state.rests.first().copied()).min())
    }
}

/// Sends what waits, until the server stops.
pub(crate) async fn run(core: Arc<Core>) {
    let mut stop = core.shutdown_signal();
    let hints = core.provider_hints();
    while !*stop.borrow() {
        let next = match hints.take_due(Instant::now()) {
            Ok(()) => {
                core.publish(&Event::Providers);
                continue;
            }
            Err(next) => next,
        };
        tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            () = hints.wake.notified() => {}
            () = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)),
                if next.is_some() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use ritornel_contract::{Frame, Topic};

    use super::*;
    use crate::session::{Session, SessionGrant};

    impl ProviderHints {
        /// Whether a change is yet to be told, of which this forgets.
        #[cfg(feature = "musicbrainz")]
        pub(crate) fn take_owed(&self) -> bool {
            std::mem::take(&mut lock(&self.state).is_owed)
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
        session.subscribe(&[Topic::Providers]);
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
    async fn burst_is_told_at_once_and_once_more() {
        let (core, _scratch, session) = listening();
        pass(MOMENT).await;
        assert_eq!(told(&session), 0);
        core.provider_hints().changed();
        pass(MOMENT).await;
        assert_eq!(told(&session), 1);
        for _ in 0..4 {
            core.provider_hints().changed();
            pass(Duration::from_secs(1)).await;
        }
        assert_eq!(told(&session), 0);
        pass(Duration::from_secs(1)).await;
        assert_eq!(told(&session), 1);
        pass(HOLD * 10).await;
        assert_eq!(told(&session), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn end_of_each_rest_is_told() {
        let (core, _scratch, session) = listening();
        let now = Instant::now();
        for rest in [30, 10] {
            core.provider_hints()
                .rests_until(now + Duration::from_secs(rest));
        }
        for (time, events) in [(9, 0), (1, 1), (10, 0), (10, 1), (600, 0)] {
            pass(Duration::from_secs(time)).await;
            assert_eq!(told(&session), events, "after {time} s more");
        }
        assert_eq!(core.provider_hints().rests(), 0);
    }

    /// As where a rest ends while a burst is held.
    #[tokio::test(start_paused = true)]
    async fn rest_that_ends_within_the_hold_waits_for_it() {
        let (core, _scratch, session) = listening();
        let rest = Instant::now() + Duration::from_secs(2);
        core.provider_hints().rests_until(rest);
        core.provider_hints().changed();
        for (time, events) in [(0, 1), (3, 0), (2, 1), (60, 0)] {
            pass(Duration::from_secs(time)).await;
            assert_eq!(told(&session), events, "after {time} s more");
        }
    }
}
